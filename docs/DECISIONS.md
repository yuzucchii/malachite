# Decisions log

The owner was away while these were made. Each entry gives the decision and the reason for it.

1. **Anthropic goes through the official `claude` CLI running headless**, not Claude subscription OAuth.
   Anthropic's consumer terms allow Pro/Max OAuth tokens only in Claude Code and claude.ai.
   Third-party harnesses that reuse them have been blocked. Running `claude -p` keeps the subscription
   legitimate, and Malachite still controls permissions (`--permission-prompt-tool`) and collaboration
   (an MCP bridge to channels, the index and the VCS). (Amended by 203: the CLI stays the default for the
   subscription, but an API key and OpenRouter may now run Claude too.)
2. **OpenAI uses ChatGPT-subscription OAuth (Codex sign-in flow).** The endpoints and client id
   are kept in one constants table so they can be updated when OpenAI changes them. Check
   OpenAI's current terms for third-party use.
3. **xAI: no public subscription-OAuth flow for third parties was confirmed.** It is implemented through
   the generic OAuth/OpenAI-compatible path with an API-key fallback (`XAI_API_KEY`). This is the only
   exception to the subscription-only rule. Remove it if you want strict subscription-only.
4. **Own VCS with git at the edge.** A Mercurial-style changeset/manifest model is combined with
   Erlang-style branch actors, BLAKE3 content addressing, per-writer append-only packs and an op log.
   Git is used only to import a project and to export to a `malachite/<branch>` git branch, so your
   checked-out branch is never touched.
5. **Daemon + thin clients.** All state lives in `mlcd`. The CLI, the GPUI app and the Claude Code MCP
   bridge are clients of one Unix-socket protocol. This keeps the layers independent, lets several UIs
   attach at once, and means agents keep running when the window closes.
6. **Length-prefixed JSON on the wire.** It is easy to debug and fast enough for local IPC. It can be
   switched to MessagePack behind `mlc-protocol::wire` without touching callers.
7. **SQLite (WAL) for chat/metadata.** Code objects live in the VCS store, not in SQLite.
8. **`rm` is hard-locked; deletion goes through the VCS `delete_file` tool**, so every deletion can be
   undone. Unknown commands ask once, and "Allow always" is keyed on a normalized command signature per
   agent, category or global scope, so the same thing is never asked twice.
9. **TCC prompts are avoided by design.** Agents work in clones under Application Support (not
   TCC-protected). Only the daemon touches your project dir, and `script/sign-dev.sh` gives the daemon
   a stable code signature so one approval survives rebuilds. OAuth tokens go in 0600 files by default
   (Keychain is optional) because unsigned dev builds trigger a Keychain prompt on every rebuild.
10. **No gpui-component dependency.** gpui-component 1.0 targets a different gpui fork/feature set
    than the local `gpui/` checkout. The widget kit is built in-house on plain GPUI, which also keeps
    the layers composable.
11. **Runtime-compiled Metal shaders** (`gpui_platform/runtime_shaders`), because the Metal Toolchain is
    not installed. To build with precompiled shaders instead, run
    `xcodebuild -downloadComponent MetalToolchain` and remove the feature in the root `Cargo.toml`.
12. **The MVP favours function over polish** (per your instruction). The UI is functional and dense; the visual polish is
    deliberately minimal.
13. The DeepSeek Harness screenshot was deleted when you cancelled screenshots. The UI follows the general
    shape of that app instead: a session sidebar with a prominent "New" button, Chat/Trajectory tabs,
    a composer card with a permission-mode chip, and inline "context injected" / "turn failed" markers.
14. **Claude Code agents are confined as well**, after the security review. `claude` runs under its own
    Seatbelt profile that allows writes only to the workdir, temp dirs and claude's session state. It
    gets `--setting-sources user`, `--strict-mcp-config`, hooks disabled and bypass mode disabled, and
    it reaches Malachite only through a per-agent proxy socket that forwards that agent's tool calls.
    What's left (see README "Current limitations"): your own `~/.claude/settings.json` allow-rules still apply,
    and claude's own credentials stay readable inside its sandbox because it needs them to log in.
15. **Network stays on by default** for sandboxed commands, so package managers work. Turn it off per
    daemon config if you want agents to be fully offline.
16. Added to the protocol during integration: `Request::SetApiKey`, `Response::Exported { sha, git_ref }`.

### sub-zero, resource discipline, VCS GC (owner interview, 2026-12-17)
17. **sub-zero is an init system for Malachite's own processes only.** It supervises everything Malachite spawns and
    their descendants, including detached ones. It never watches the user's other processes.
18. **It is started by launchd** (LaunchAgent `dev.malachite.subzero`, KeepAlive), so it survives UI and mlcd crashes.
    **Malachite refuses to run without it.** Installing it is an explicit user command. Tests use an in-process mode
    that is only honoured when `MLC_HOME` is set.
19. **Daemons are bash scripts** that the user enables explicitly and can read and edit. mlcd is one of them.
    Nothing else may run forever.
20. **Budget:** all CPU cores, RAM = total − 4 GiB, GPU memory assumed 12 GiB (unified memory).
    Enforcement is graduated: background QoS → SIGTERM → SIGKILL.
21. **Every process gets a timeout:**
    * The deadline is estimated from argv (editable rules plus learned p95 history).
    * After 2× the estimate it is flagged in the GUI, not killed.
    * Processes with no estimate are shown in the GUI and never auto-closed, but resource caps always apply.
22. **Attribution by env tag** (`MLC_SZ`) plus kqueue and ancestry. This needs zero coupling: core crates only set
    env vars from `mlc_protocol::subzero::tag_env`.
23. **Hot UI in two tiers:**
    * KDL widgets are interpreted and apply live.
    * Rust UI builds are hot-swapped by sub-zero after a human click, with auto-rollback on a crash within 30 s.
    * UI customization is agentized through the system category's `#ui` channel.
24. ~~**Agents are task-scoped** (`finish_task`) for now. 24/7 agents are deferred.~~ Reversed by 45 and 80:
    agents are persistent, and `finish_task` ends a task, not the agent.
25. **Reasoning is streamed and never kept** (not persisted, not re-sent).
26. **CLI follow and REPL modes end after 10 minutes of silence** (`--for` overrides). The owner asked for
    "predictable, simple".
27. **Each task gets its own cargo target dir**, deleted when the task finishes (`finish_task`) or the agent goes
    offline (since 416: packed, not deleted). sccache is used if installed
    (it isn't yet: `brew install sccache` is recommended).
28. **`delegate` tool:** sub-tasks go to whichever subscription CLIs are installed (claude now), never for code search.
29. **VCS GC** (`docs/VCS_GC_PLAN.md`): 30 days + last 50 entries per branch, chat is not a root, cruft TTL 24 h with
    `--recover`, and M5 (incremental mark) is built now.
30. **Implementation runs in one shared checkout, with disjoint file ownership per agent, instead of git worktrees.**
    Each worktree would need its own gpui build (a path dependency, so it is recompiled per worktree path) and
    several GB of target dir. On a 16 GB machine that breaks the very budget this feature introduces. The contract
    pass (protocol, client, crate skeletons with fixed module signatures) landed first, so parallel agents never
    edit the same file.
31. **Spawners report what they start** (`mlc_protocol::subzero::report_spawn` → mlcd → `SzRequest::Register`).
    On macOS 27, `KERN_PROCARGS2` hides the environment of Apple platform binaries (`/bin/bash`, `/bin/sleep`,
    `sandbox-exec`, zsh) from every other process, so the `MLC_SZ` tag alone cannot attribute them. The tag stays
    for ad-hoc-signed binaries. Registration plus ancestry is the primary attribution path; kqueue `NOTE_FORK`
    triggers `track_descendants` immediately.
32. **Leases are renewed for every live agent, idle included.** An idle `claude -p` stays up until the actor's
    10-minute idle stop, so a lease that lapses while mlcd is alive would only produce false "needs attention"
    notices. A lease now lapses only when mlcd is gone or wedged.
33. **No catch-all timeout rule ships.** The `match = "*" timeout = "30m"` line in `rules.toml` is commented out, so
    an unknown command with no spawner deadline shows up as unbounded (GUI, never auto-killed) until history learns
    it. This matches decision 21. Uncomment it to restore a blanket default.
34. **The system category is created only for the default data dir** (or with `MLC_SYSTEM_CATEGORY=1`), so embedded
    test daemons don't get it. If the user already has a category named "Malachite", it is named "Malachite UI".
35. **`malachite` is a thin launcher.** It asks sub-zero to `LaunchUi`. The real GUI binary is `malachite-ui`.
    `malachite --mock` runs the GUI in-process for development. The KDL watcher starts only in the real binary
    (`mlc_ui_app::start_watchers`), because GPUI's deterministic test scheduler rejects the FSEvents thread.
36. **mlcd has its own 4 GiB budget.** The shipped `mlcd.bash` declares `# mlc: mem=4G`. A core owner whose
    header share exceeds the 1.5 GiB / 1-core core reserve leaves the shared core pool and is checked only against
    its own limit, so the UI and CLI can't push mlcd into enforcement and mlcd can't widen the pool for them.
    Daemons are still not exempt from TERM/KILL: an mlcd above 4 GiB is treated as a leak and restarted
    (`restart=always`). Existing `mlcd.bash` files are never overwritten; add the header by hand.
37. **Delegates only answer; they don't edit.** `claude -p` runs with no permission-prompt tool, so anything not
    pre-allowed is denied. `codex exec` runs with `--sandbox read-only` and `gemini -p` without auto-approval.
    codex and gemini are not wrapped in Malachite's Seatbelt profile, because nesting `sandbox-exec` breaks codex's
    own sandbox. Only their environment is scrubbed. The `delegate` tool is offered only when a CLI is detected,
    gated like a network command, and its signature is `delegate <cli>`.
38. **Reasoning is blanked in place.** The protocol has no "remove part" delta, so the agent writer replaces
    reasoning parts with empty text before `MessageFinished`, and the daemon strips them from what it stores. Part
    indices stay stable, and the chat widget shifts expanded parts only when parts were actually removed (mock
    source).
39. **Hidden dock tabs keep only `save_state`.** Scroll position, an unsent composer draft and the like survive a
    tab switch only if the widget puts them in `save_state`.
40. **Finishing a task releases the working copy only if it can be snapshotted.** If the commit fails or the
    workspace can't be opened, the files stay on disk. The target dir and the sandbox tmp are always removed.

### VCS GC is porcelain-only (owner, 2026-12-17, after poison-ivy's plan update)
41. **poison-ivy's §0 constraints replace decision 29's `--recover`.** Users touch only porcelain: no request,
    command or setting addresses storage internals, and plumbing words never reach CLI help or output, UI strings or
    human-facing errors (`vcs_err` is the one mapping; an `mlc-cli` test enforces the word list over help and
    request names). `VcsGc`, `VcsGcRecover`, `VcsFsck` and `Event::GcFinished` were removed from the protocol. This
    is a deliberate exception to "additive only": they shipped the same day and had no other users.
42. **Recovery by intent:** `VcsUndo`, `DeletedBranches` and `RecoverBranch` (`mlc vcs undo|deleted|recover`),
    within the op-log window (30 days + last 50 entries per branch). Cruft (24 h) stays an internal safety net,
    reachable only from `mlc-vcs-dev`.
43. **GC never blocks porcelain:** it waits while a commit, merge or checkout is in flight, holds the finalize gate
    for at most `GATE_BUDGET` before abandoning the cycle, and backs off exponentially after errors.

### Roadmap after GC (owner, 2026-12-17; see docs/ROADMAP.md)
44. **Fingerprints, depot and conflict engine** (`docs/VCS_FINGERPRINT_PLAN.md`):
    - the depot is a separate process under sub-zero;
    - merges premerge line edits and leave the rest as a pick between versions;
    - the agent proposes and the human sees (who, why), with code shown only on request;
    - working copies are the whole tree, cloned from a shared fingerprint cache.
45. **Agents become persistent** (`docs/specs/agentic-ui.md`), replacing the task-scoped rule in 24 and step 2. An
    online-idle agent still releases its process after 10 idle minutes and resumes with `--resume`. One
    `@chordinator` per project.
46. **Memory is fuzzy-first,** with no embeddings and no pre-scan. It is per project, plus a global tier.
47. **Subscription usage is reported in tokens.** Its cost shows as "subscription".

### Memory store and retrieval (taken without the owner, 2026-12-17; docs/specs/memory-retrieval.md)
48. **`mlc-memory → mlc-index` is a layering exception,** like `providers → auth`. The spec says to reuse the existing
    fuzzy search, not replace it. So the nucleo query parsing moved into `mlc_index::fuzzy` (`FuzzyMatcher`), and
    memory and code search share it. `mlc-memory` also depends on `mlc-protocol`, and on nothing else in the core:
    the store and the VCS reach it through the `MemorySource` and `PinResolver` traits that mlcd implements.
49. **Pins say "version", not "fingerprint".** A version is the file's content hash on the reader's branch (the
    agent's own branch for its own project, `main` otherwise; superseded by 53: always `main`). It is looked up only for the hits returned, with one
    tree read per project per call. Once fingerprints land this becomes a resolver swap; the records stay as they are.
50. **The unindexed tier is a tier of the same table.** It holds id-only records that search never matches. Agents
    may write to it freely, with no review flag and a 100k-char body (superseded by 54: message references). Room messages stay the transcripts.
    Searchable agent writes must be committed on the agent's branch to pin a path. They carry the branch head as
    their change and are flagged `needs_review`. People's writes use `main` and are not flagged. Global records
    cannot pin files.
51. **Session dedupe lists repeats instead of dropping them.** Records already sent in full come back as ids in
    `already_seen` and don't take cap slots, so a repeat search still makes room for new hits. A record an agent
    wrote counts as sent. When the agent passes no `current` record, the last record it fetched or wrote is used.
    The state lives in mlcd, keyed by the agent's runtime, so a stop, finish or restart starts a fresh session.
52. **Lexical scoring rewards compact matches.** A query word's nucleo score is scaled by `sqrt(len / span)`.
    Without that, word initials scattered across a sentence ("**ca**refully avoid **c**omputing **h**ashes
    **e**verywhere" for "cache") scored like real matches, because nucleo rewards word starts.

### Memory wiring (taken without the owner, 2026-12-17; docs/specs/memory-retrieval.md)
53. **Staleness is measured against `main` for every reader**, replacing the "reader's branch" half of 49. The
    UI's `MemorySearch` and an agent's `memory_search` must give the same answer, and `main` is what everyone
    shares. Agent writes still pin the versions on the agent's branch, which is what the agent looked at. So a
    record about unmerged work reads as stale until the change lands on `main`, then turns fresh. If the
    branch never lands, the record stays stale, which is true. (Superseded by 59: a record on a change not yet on
    `main` is not stale.)
54. **The unindexed tier holds references, not text**, replacing the 100k-char body of 50. An unindexed record is
    a title, an optional short note (the same 2000-char limit as everywhere) and the ids of existing room messages.
    - The messages must be in the writer's project.
    - `memory_get` shows them inline to agents.
    - To make ids reachable, `read_channel` takes `ids: true` and `post_message` names the id it posted.
55. **A person's search is a one-call session.** Within one batch, a record already listed by an earlier query
    comes back as its id, as it does for an agent. That way request and tool match for any batch on a fresh
    agent session, not only for single queries.
56. **Review is a queue: accept, or reject (delete).** `MemoryReview { category, accept, reject }` lists the
    unaccepted agent-written searchable records of a project plus the global tier.
    - Rejecting deletes the record; it is never kept as hidden data.
    - Only queued records can be rejected, so `review` cannot remove a person's or an accepted record.
    - All ids are checked before anything changes.
57. **CLI memory commands take the project first** (`mlc memory search <project> <query…>`). The word `global`
    means the global tier when no project has that name; a project named `global` wins over the word. `show` stays
    as an alias of `get`.
58. **`memory_messages` lives in the existing migration 2**, not a new migration 3. The memory schema has not
    shipped: only this branch and its test data dirs have ever run it.

### Memory review fixes (taken without the owner, 2026-12-17; docs/specs/memory-retrieval.md)
59. **A record written on a change not yet on `main` is not stale**, replacing the last two sentences of 53. The
    spec defines stale as "the pinned version is older than the current one". A pin on an agent's unmerged change
    is newer than `main`, not older. So staleness is checked only when the record's change is in `main`'s history
    (`PinResolver::includes`, a history walk once per change per call). An agent's fresh record is no longer
    flagged the moment it is written. A record about work that never lands is never flagged; the review queue is
    where it gets rejected.
60. **Another project's unreviewed global records are hidden.** A global record an agent writes is shown to its own
    project, to the global-only view people use, and in the review queue. Every other project's search and
    `memory_get` skip it until a person accepts it. Otherwise one project's agent could put unreviewed text in front
    of every other project's agents. The origin is the project of the record's session room. Global records link
    only to global records, for agents as for people, so they carry no project ids. Agents cannot write unindexed
    global records: their messages would be unreadable everywhere else.
61. **A repeat that went stale is sent again.** The session remembers which pinned paths were flagged when a record
    was sent. If a record now reads stale for a path it was not flagged for, it is returned in full with the flag
    and takes a cap slot, instead of being listed as a bare id. Records an agent wrote or fetched count as sent
    unflagged. `already_seen` is capped at the group's hit limit, and `already_seen_omitted` counts the rest
    (an additive protocol field).
62. **An agent's session is held for the whole search.** Parallel `memory_search` calls by one agent (Claude Code
    makes parallel tool calls) take turns on a per-agent async lock. Before this, each call started from a copy of
    the session, and both sent every record in full.
63. **Graph signals are capped at half the lexical weight.** The defaults are proximity 0.2, ancestry 0.15, recency
    0.1 and fan 0.05 (they were 0.5, 0.3, 0.15 and 0.15, which added up to more than the lexical weight). A direct
    ancestor that matches every query word still beats a stronger match elsewhere by a bounded margin, as the spec's
    ranking test asks. A weak match (letters spread out, body only) no longer does.
64. **Queries are matched lowercase, without edge punctuation.** The matcher's smart case made one capital letter
    case-sensitive, and `mode?` needed a `?`. Memory queries are cleaned first (code search keeps smart case).
    Words of one character don't count toward the 3-character minimum, so `a b o t` gets the "too short" hint.
65. **Unindexed records take part in the graph.** mlcd loads every tier of the scope. Only searchable records are
    matched, but an unindexed `current` record keeps distance, ancestry and fan, and links through unindexed
    records still connect.

### Fingerprints F0–F3, as built (agents, owner absent; details in `docs/VCS_FINGERPRINT_PLAN.md` §2.1, §4.1, §5.1–§6.1)
66. **A file version stores a change key, not the changeset id.** The changeset id hashes the tree, which names
    the versions, so the key is BLAKE3 over the changeset's parents, author, branch, message and time.
    `file_version_change` walks history to find the changeset. Trees keep the contents' fingerprint inline next
    to the version. Old trees read as parentless versions; nothing is rewritten.
67. **Merges follow Mercurial:** rules 1–4 per file, else the file waits. Moves are followed only when version
    ancestry links them, and not when ambiguous. Binary files never line-merge. Files last written before
    versions existed merge against the project base.
68. **Merging the same branch again replaces the waiting merge** and keeps the decisions and questions on files
    whose versions are unchanged. Finishing after the target moved merges again; after an undo/reset it redoes
    the merge from `theirs`.
69. **An agent's commit that races a conflicting branch move waits.** If a person abandons that merge, the working
    copy steps back to the commit's parent and the changes are uncommitted edits again (nothing on disk moves); the
    agent is told.
70. **Who merges:** agents involved in a merge propose and ask; they finish only merges into their own branch. A
    person finishes merges into other branches and can change any pick. An agent's why is required (one line,
    300 chars); a person's may be empty. (Who merges: replaced by 432 and 433.)
71. **Contents only on request.** `ShowVersion` (`mlc vcs show`, "Show code") is the only request returning file
    contents for a merge (UTF-8 up to 1 MiB; binary → none).
72. **The shared cache is not fsynced;** an entry this process didn't write is re-hashed on first use. Re-linked
    files get the current mtime. A removed working copy's state file claims no cache entries (it stays a history
    root). `GcReport::checkout_bytes_freed` now also counts released cache entries (name kept: additive rule).
73. **Measured cost of F0/F3:** a version per changed file roughly doubles object count; a 1M-file full mark went
    from ~70 ms to ~370 ms (~190 ms with the edge cache). A working copy of an already-cached change is slower
    (~128 ms vs ~31 ms for 3,000 files, per-file clones) and uses far less disk across many working copies.

### Agentic UI contracts (C0, taken without the owner, 2026-12-17; docs/specs/agentic-ui.md)
74. **Online/offline is derived from `AgentState`, not stored apart.** `Idle` is online-idle; thinking, running a
    tool or awaiting permission is busy; `Failed` is error; `Stopped` (and the legacy `Finished`) is offline. No
    `AgentState` variant or `AgentInfo` field was added, so every reader keeps compiling. Current task, last
    activity and whether the process is resident are reported by `AgentStatus` only.
75. **Attachments are a message part** (`Part::Attachment`), not a new `Message` field: agents and people use the
    same part and rendering path, and no `Message` literal changes. Content is stored once per BLAKE3 hash under
    `attachments/`. HTML is recognized by mime type *or* extension, and either makes it download-only. Pasted
    content (screenshots) is sent as bytes.
76. **Mentions keep the sentence readable.** The leading address block (`@a, @b: …`) and a trailing one are
    removed; a mention inside the sentence keeps the bare name (`ask @bob to review` → `ask bob to review`).
    Names are matched by handle (lowercase, spaces → `-`), so today's free-form agent names stay mentionable.
    Code spans, code blocks, emails and URLs never mention.
77. **Fired schedules reach mlcd as sub-zero events, with an acknowledged outbox.** sub-zero can't depend on mlcd,
    and mlcd already subscribes to sub-zero. Delivery is at least once (`ScheduleUndelivered` after reconnecting).
    Schedule ids are small numbers that are never reused, so people can type them. Cron is evaluated in local
    time. When both day fields are restricted, a day matching either fires (Vixie cron). `@daily`-style shortcuts
    are rejected. The cron parser lives in `mlc-protocol`, because the composer, the CLI and sub-zero all need it.
78. **Only `/agent` and `/schedule` lines are commands.** Any other line starting with `/` is sent as a message
    (pasted paths). From text, `/agent off @x --confirm` stops a busy agent; the UI asks with a dialog instead.
79. **`PostMessage` is a new request; `SendMessage` stays.** Posting answers the per-mention outcomes and the
    routing result. Old clients keep `SendMessage` (answers the message; same routing).

### Persistent agents (C1 lifecycle, taken without the owner, 2026-12-17; docs/specs/agentic-ui.md Part 1)
80. **`finish_task` ends a task, not the agent.** It posts "Task finished." with the summary and releases the
    task's cargo target dir and sandbox `$TMPDIR`; the agent stays online-idle with its working copy, branch and
    session, and the next message is a new task. `StopAgent` is now `AgentOff` with `confirm_busy`. A legacy
    `Finished` agent counts as offline; `/agent on` re-creates its working copy from its branch.
81. **An agent in error keeps its record but takes no turns.** Messages to it (and to an offline agent) are kept and
    answered with a notice naming `/agent on @x`. It is not restored after a restart; `/agent on` retries. A provider
    that is gone sends `/agent on` to error with "not available" instead of offline. Exception: `@chordinator`
    after a failed turn (its actor still runs) keeps taking messages, and the next turn is the retry, so one
    rate limit or HTTP error doesn't silently take the always-present coordinator out of routing.
82. **The online cap (`agents.max_online`, default 8, at least 1) is all-or-nothing and never touches a busy
    agent.** Coming online (spawn or `/agent on`) turns off the least recently active idle agents, each with a
    notice in its room; if busy agents alone fill the cap, it is refused and nothing changes. Lowering the setting
    applies at once to idle agents only. The built-in `@chordinator` (matched by handle) is not counted, cannot be
    turned off, and always comes back. Spawn, on and off are serialized by one lock; a turn that starts between the
    busy check and the stop is cancelled like a confirmed off (a small window, logged as an open issue). Every
    running actor counts, one in error included (it may still run what was queued). An agent with a message
    waiting in its mailbox counts as busy and is not evicted. Spawn evicts only after its room and working copy
    exist.
83. **Last activity is a store column** (`agents.last_active_ms`, migration 3), written when a turn starts and when
    an agent comes online. After an mlcd restart, the agents that were online (idle or busy) come back
    most recently active first, up to the cap; the rest are stored offline. Chat agents' actors start again; Claude
    Code processes start lazily on the first message (`--resume`).
84. **"Resident" means the backend process is held.** A chat agent is resident while its actor runs; a Claude Code
    agent while its `claude -p` process runs. After 10 idle minutes (`IDLE_RELEASE_MS`) that process stops, mlcd
    asks sub-zero to end whatever it left (`ReleaseOwner`), and the agent stays online-idle; status shows it as
    "online · process released".

### Mentions, routing and the Chordinator (C2, taken without the owner, 2026-12-17; docs/specs/agentic-ui.md Parts 2–3)
85. **A message reaches each agent at most once, whatever the path.** Mentions, the routing rule, "Bring online"
    (`AgentOn { deliver }`) and the Chordinator's `assign_task` all go through one in-memory ledger of
    (message, agent), covering the last 4096 messages. A message that names agents goes only to them; the room's
    own agents and the rule are skipped. When `@chordinator` is named together with at least one other existing
    agent, it gets the `Coordinator` role ("they already have this message: coordinate only"). Every target is
    claimed before anything is sent, and workers are sent theirs first. If it then calls `assign_task` for one of
    them, the call is refused ("already has this message"), so the worker does the work exactly once.
    Amended after review: the ledger records a message that reached an inbox, not one that was only queued. An
    entry is released when the actor is gone at send time, and for inputs an actor drops when it stops (off,
    eviction) before a turn took them; "Bring online" then delivers them. `Coordinator` is given only when a
    named worker actually got the message (else `@chordinator` is addressed and sees them as "also mentioned").
    `assign_task` claims the message for the worker before it posts the hand-off, so parallel calls hand it over
    once. `@words` that name no agent at all (`@types/node`, `@here`, typos) don't address the message: they
    get their inline error and the rule routes the text as written, so the room's own agent still gets it. A
    message in alice's room that names `@bob` still goes to bob only.
86. **Rule order for a message that names no agent:** (1) `routing.toml`'s `[[default_agent]]` for the channel,
    (2) the agents living in the room (an agent's own channel gets everything, as before), (3) a request (the pure
    `looks_like_request` heuristic) → the project's `@chordinator`, (4) otherwise chat. `routing.toml` is read on
    every post, so edits apply without a restart. If it doesn't parse, steps 1 and 3 are skipped and the outcome
    is `Unavailable` with the parse error. An offline, failed or ambiguous target is `Unavailable` too, with the
    reason (`/agent on @x`); the message is always kept. `PostMessage` answers only the outcomes. `SendMessage`
    (old clients) routes the same way and also posts system notices for what reached nobody.
87. **One `@chordinator` per project, provisioned by mlcd.** It is created on start in every category and when a
    category is created, in its own `#chordinator` channel. It runs in ReadOnly mode and gets no repo map. It is
    offered only the coordinator tools (`agent_status`, `agent_on`, `assign_task`, `schedule_add|list|remove`)
    plus rooms and memory; worker tools are refused if a model names them. Its system prompt is
    `$MLC_HOME/agents/chordinator.md` (read every turn) plus a generated "where you are / your tools" section.
    The file and `routing.toml` are written if missing and kept current across releases (an unedited file is replaced, edits are merged, a conflict leaves `<file>.new` beside it). A user agent can't be named
    `chordinator`. Provider: the setting `agents.default_provider`, else the first signed-in provider, else Claude
    Code if `claude` is installed, else `custom:mock`. A Chordinator on the mock fallback, or on a provider that
    has gone, moves to the new default on the next start (always, when the setting names one).
    Amended after review: the agent mlcd created is recorded in the setting `agents.chordinator_of.<category>`.
    Another agent called `chordinator` (a user agent from before the name was reserved, or one created by this
    branch before the record existed) is renamed aside to `chordinator-2` with a notice, not taken over. The
    Chordinator's channel can't be deleted. A Claude Code Chordinator is started with `--disallowedTools` for
    Claude's own file, shell, web and sub-agent tools, and the permission bridge denies them too.
88. **`assign_task` is the only hand-off, and it needs a memory search first.** The Chordinator must have called
    `memory_search` in the same turn (tracked per agent by a turn counter on `AgentHandle`). The memory ids it
    passes must be readable by it. The target must be online (else "agent_on first") and within the forwarding
    rate limit. The hand-off is posted in the worker's room as a message from `@chordinator` (task + "Memory:
    mem_…"). The worker gets it as a `Delegated { by }` delivery carrying those ids, and its turn header tells it
    to `memory_get` them before starting. Schedules go through the sub-zero proxy (C3 owns the store and loop).
    Schedule targets are `#channel` / `@agent` names in the project, resolved by mlcd.
89. **Agents answer in their own room.** A delivery from another room (a mention in `#general`, a routed request)
    starts a turn in the agent's own room. The turn text has a one-line header: who, where (`#general`), why
    (mentioned / routed / coordinate only / handed over), also-mentioned agents and memory ids. It also says to
    answer briefly in the source room with `post_message` when that is expected. A message written in the agent's
    own room reads as plain text, as before. Messages posted by agents do not route mentions (no agent ping-pong);
    the existing agent-to-agent forwarding is unchanged. The Chordinator's prompt says so: `@name` in its posts is
    for people, `assign_task` is how work is handed over.
### Schedules (C3, taken without the owner, 2026-12-17; docs/specs/agentic-ui.md Part 4)
90. **"The system channel" is `#schedules`.** Output of a schedule without a target goes to a `#schedules` channel
    in the system category, created on first use. When the system category is off (any data dir but the default,
    or `MLC_SYSTEM_CATEGORY=0`), it goes to `#schedules` in the oldest project. With no project at all, the run
    is only logged (it is still on the event bus). If a channel target was deleted, or an agent target removed,
    the output goes to `#schedules` with a note. It is never dropped.
91. **How a command runs.** The command runs as `/bin/bash -c <command>` in the user's home folder, with stdin closed
    and `MLC_HOME` set. It may run for 30 minutes, or for a matching user `rules.toml` rule's timeout × the grace
    factor (built-in rules don't apply; they describe agent tools). At the deadline its process group gets
    SIGTERM, and SIGKILL 5 s later. When bash exits, anything still in its group is stopped, so a backgrounded
    child never outlives the run. If the previous run of the same schedule is still going, that time is
    skipped. sub-zero applies no command policy: schedules come from the user (CLI, composer, file). The C2
    agent tool must check `mlc-policy` before it sends `ScheduleAdd`.
92. **Catch-up = one run, marked.** A schedule that is more than a minute late runs once, marked `catch_up`,
    however many times it missed, then continues from the next time. This covers both sub-zero being down
    and the Mac sleeping. Paused schedules don't catch up, and resuming one doesn't run the times missed
    while it was paused. An entry added by hand catches up from its `last_run_ms` (else `created_ms`), so
    a hand-added entry without either waits for its first time. *Daylight saving (review fix):* as in Vixie
    cron. When clocks go forward, a fixed-time job (neither minute nor hour starts with `*`) due in the skipped
    hour runs once at the change, and a wildcard job skips those times. When clocks go back, a fixed-time job
    runs once (at the first occurrence) and a wildcard job runs in both. Shifts up to 3 h are handled exactly.
    Cron syntax follows Vixie too: a day field starting with `*` (`*/2`) counts as unrestricted for the
    day-of-month/day-of-week OR rule. Duplicates are found by the times an expression fires, not its text.
93. **schedules.toml is the store, run state included.** Each `[[schedule]]` keeps `last_run_ms`, `last_status`
    and `next_run_ms` next to the cron, so `cat` answers "did it run?". The outbox and the id/run counters live
    apart in `subzero/schedule-state.json`. A broken file keeps the previous schedules running. Listing and
    changes then answer "the schedules file needs fixing: …", and sub-zero never writes over the file until it
    is fixed. *Review fixes:* the file is re-read whenever it changed (mtime, size, inode) before sub-zero reads
    or writes the schedules, so a write never covers an unseen edit. Writes update the file in place
    (`toml_edit`), so comments, key order and unknown keys survive. An entry without an `id` gets the next
    number, which is written back at once so it stays. The run state fields are sub-zero's: after a broken
    spell the state recorded in memory wins over the stale values in the fixed file (no spurious catch-up).
    Hand-written duplicates are allowed (the file stays valid) and logged.
94. **Agent targets: stored by id, handed over as a System message** (prefixed with a note that the output is
    data from a command, not instructions, since the agent sees System messages as notices). Adding through mlcd checks the target: the
    channel must exist and be a text channel; `@name` in a project is resolved to the agent's id, so renames
    don't break it. A fired run is posted in the agent's room and given to a live agent as a System-authored
    message on the existing user-message path. It does not use C1's `Delivery` mailbox, which this line does
    not have. An offline agent is not brought online: the post says so. Delivery is at least once. Within one
    connection a run is posted once (deduplicated by `seq`).
### Agentic UI composer and attachment store (C4, taken without the owner, 2026-12-17; docs/specs/agentic-ui.md)
95. **Attachments are stored as `attachments/<2 hex>/<id>` plus a `<id>.json` sidecar** holding the upload's
    name, mime, kind and language (one id per name and content since 99d), so `PostMessage` can turn ids into `Part::Attachment` without a store table
    (`attachments::resolve`). Content is written once per hash (temp file + rename). Kind: a strong content
    signature wins over the name, the name over a weak "looks like text" sniff (`attachment::describe`, shared
    with the mock). Files in secret dirs are refused like agent reads; folders are refused; the size limit is
    checked before reading.
96. **The composer posts with `PostMessage`.** While mlcd answers "not available yet" (C1 not merged) and nothing
    is attached, it falls back to `SendMessage`. Slash-command answers and errors are shown inline above the
    composer, not as the global error. A command that failed goes back into the composer; a malformed one is
    not sent at all.
97. **"Unknown mention → inline error, message kept" means the message stays posted** in the room; the notice
    names the unknown handle and the composer is not refilled. "Bring online" sends `AgentOn { id, deliver: that
    message }` and the notice goes away when it worked.
98. **`@` order:** online agents (busy before idle) before offline ones; inside each group by match quality
    (prefix, word start, substring, subsequence), and among equally good matches `@chordinator` first. It is
    offered even before the store knows a Chordinator (i.e. before C2), so with nothing typed it is first, but an
    online agent whose name starts with the typed text is listed above it (corrected from "Chordinator first"). Enter and Tab accept; Enter on a command or name typed in full sends instead of
    completing. In `/agent on @…` the `@` list wins over the `/` help.
99. **Attachments upload when added, not on send.** Chips show progress; sending waits until none is uploading
    or failed. Files over `attachments.max_bytes` are refused before uploading (mlcd checks again). Pastes over
    8 MiB go to mlcd as a temp file (`Path`, in a staging folder of its own under the paste's name, removed after
    the answer) because requests are JSON frames (64 MiB) and bytes inflate about 3.5×. A pasted image is named `pasted.<ext>`; pasted file references attach the files.

99a. **(C5) PDFs are download links.** GPUI has no PDF renderer, and opening the stored file with the system
    viewer would need a named copy outside the data dir; "Save…" then opening it is the preview. HTML is never
    read to render, and neither are PDFs or other download-only kinds: only images and text fetch the file.
99b. **(C5) The kind is checked again when rendering.** The carried kind must agree with `attachment::detect`
    on the mime type and name; HTML by any signal stays download-only, and a disagreement is offered as a
    download. Text previews read at most 256 KiB / 5000 lines, strip ANSI sequences, control and bidi
    characters, expand tabs for display (Copy keeps them) and collapse past 40 lines. Image previews sit in a
    box shaped from the image header (PNG, GIF, JPEG, WebP, BMP), so the row height doesn't change when the
    image loads; unknown sizes get a fixed 360×240 box.
99c. **(C5) "Copy message" copies the message's text parts joined by a newline, exactly** (no markdown
    rendering, attachments not included); the button appears on hover over any text row of the message. Code
    blocks copy the code between the fences without the final newline. Highlighting is a small lexical
    highlighter in `mlc-ui-kit` (no new dependency), also used for markdown fenced blocks with a language.

99d. **(review) An attachment id hashes the name and the content.** `PostMessage` carries ids only, so with a
    content-only id the same bytes uploaded again under another name changed what earlier ids resolved to
    (`report.html`, download only, came back as `notes.txt`, shown inline). Now one id is one name and one
    content (BLAKE3 derive-key of both); the same bytes under two names are stored twice, the same name and bytes
    once. The stored file is compared in full on upload (replaced if different) and hashed again on every read
    and resolve (refused as damaged if it changed). The spec's "content-addressed" still holds: the address is
    derived from the content (and its name).
99e. **(review) The chat decodes attachment images itself.** GPUI's `img(path)` falls back to SVG for bytes it
    can't decode and then reads the files the SVG references (absolute or `..` paths, up to 64 files / 128 MiB),
    and its asset cache keeps every image decoded for the life of the app. The widget reads the stored file
    (at most 64 MiB), decodes rasters with GPUI's decoder (128 MiB still / 32 MiB per animation frame) or the
    bytes as an SVG with no file access (`parse_svg` semantics), and owns the result; leaving the room or
    dropping the widget releases it, atlas tiles included. Image boxes are shaped from the decoded image (99b's
    header reader is gone).
99f. **(review) Mention handles are what the parser reads.** `mention::handle` maps every run of characters a
    mention can't contain to `-` and trims `-` / `.` at the ends (`Ivy's helper` → `ivy-s-helper`); names of
    letters, digits, `_`, `.` and single `-`s are unchanged. Otherwise autocomplete inserted `@ivy's-helper`, which mentions `ivy`.
99g. **(review) HTML sniffing looks past comments and prologs**, and counts the WHATWG list of opening tags
    (`<body`, `<iframe`, `<div`, `<p`, …) plus document-level ones as HTML. A file that opens with such a tag is
    download-only whatever its name, which includes Markdown files that start with raw HTML (safety over
    preview). HTML later in a file doesn't count: rendering it as highlighted text runs nothing.
99h. **(review) Bounded text previews and per-room composer state.** Text previews also collapse past 6 KiB and
    cut lines over 2000 bytes for display (Copy and Save keep them whole). Markdown code blocks are highlighted
    when the message is parsed, not on every draw. Showing another room drops the composer's notices, command
    answer and suggestion state; chips stay only within the project they were attached in. A message of
    attachments only gets "Copy message" on its first attachment, copying the names (99c covers messages with
    text).

### Integration of C (orchestrator, after the three lines merged)
100. **Schedule output for an agent uses the mention delivery path** (`Core::deliver`, role `Routed`, at most once per
     message). An online agent whose idle process was released gets it, and its process resumes. Offline or failed
     agents get it posted in their room with a note.
101. **The Chordinator's `schedule_add` always asks the person.** The command runs as the user, outside the sandbox,
     on a timer (91), so: hard-locked by `mlc-policy` → refused; anything else → a permission request keyed on the
     exact command (`schedule_add <command>`), even in full-auto mode. Schedules people add (composer, CLI, file)
     are not asked about.
102. **`PostMessage` attaches stored files as `Part::Attachment`s** after re-checking their hash. A message may be
     attachments only. Agents receive the list (name, type, size) with the delivery; they can't read the file contents
     yet (the attachment store is outside their working copy).

### GUI port of the Desktop Preview (taken without the owner, 2026-12-17; orchestrator + per-area agents)
The archived "malachite-gui" Windows preview (a mock-only fork of the first commit) is merged into the real app.
103. **Merged per crate, not copied.** The preview forked from 01b2ce0, so each UI crate is a three-way merge with
     its own baseline: theme and kit, nav and the app's `src/app/*` views take the preview's code; state and
     workspace keep HEAD's model and take the preview's hunks and rendering; chat keeps HEAD's semantics (slash
     commands, mentions, attachments, `PostMessage`) under the preview's structure and look. HEAD-only crates
     (kdl, system) stay. Every HEAD test and example is kept: the preview deleted them because it was a
     standalone demo, not on purpose.
104. **No mock backdoor.** The preview reached its `MockSource` through a gpui global. UI crates now do everything
     through `AppStore` → `DataSource::call`, so each feature works against the mock and mlcd alike, or is gated.
105. **New requests are additive** (`mlc-protocol::{manage, files}`): `RenameThread`, `DeleteThread`,
     `DeleteMessage`, `ClearRoom`, `UpdateAgent { patch }` (a `null` effort means "provider default", a missing
     one means "unchanged"), `RemoveAgent`, `ForkRoom`, `ListFiles`, `ReadFile`, `Outline`, with the events
     `ThreadDeleted`, `MessageDeleted` and `RoomCleared`. Copies without history are composed on the client from
     `Create*`/`SpawnAgent`; contents search reuses `Grep`; ordering, pins, favourites and sort of the project tree
     are client-side widget state saved with the layout.
106. **Preview-only features are mock-only.** Plans and subscriptions per provider, Local/Remote environments,
     5 h / 7 d quota windows, dollar estimates at demo rates, a "fast" mode and the simulated subscription login
     have no daemon counterpart, so they show only when `store.source_name() == "mock"`. Against mlcd, accounts are
     one per provider from `AuthStatus`, token counts come from `AgentInfo`, and Claude Code's cost reads
     "subscription".
107. **The terminal drawer is real in daemon mode.** The mock keeps the preview's simulated shell over the mock
     files. Against mlcd each line runs as `$SHELL -lc <line>` (default `/bin/zsh`) from the project root, in its
     own process group, tagged with `tag_env_here` and registered with sub-zero (Bounded, 30 minutes); Stop sends
     SIGINT, then SIGTERM, then SIGKILL to the group, and closing the session or quitting kills everything and
     releases the owner. It is the person's terminal, not an agent's, so agent policy does not apply. (No PTY then; replaced
     by 457.)
108. **Windows code is dropped; macOS gets native chrome.** No `build.rs`/`brand.rc`/`windows-sys`/shader blobs.
     The window keeps the native traffic lights over a transparent titlebar (the app owns the drag), uses a
     blurred background unless "reduce transparency" or high contrast is on, and reads status-bar telemetry with
     libc. The preview's Ctrl shortcuts become Cmd; HEAD's bindings stay; a text field's own Ctrl keys win.
109. **The theme crate owns the fonts and brand assets.** Geist 400/500/600, Geist Mono and Phosphor 2.1.2 (with
     their OFL/MIT licenses) and the brand marks are embedded with `include_bytes!` in `mlc-ui-theme`, because
     sub-zero stages only the `malachite-ui` binary. `mlc_ui_theme::init` registers them once per App (failures are
     logged), so the app, examples and tests all get them. Memory fonts are not in Core Text's cascade, so every
     render root sets `Theme::ui_font()` (UI font plus a Phosphor fallback). About 1 MB per UI binary.
110. **Frost is shade-only by default.** The preview's blur under popups reads back the previous frame, which gpui
     only exposes with `test-support`. It compiles behind the default-off `frost-blur` feature; `ReduceEffects`
     turns it off and darkens the shade. The theme builds at `opt-level = 2` in dev so the blur stays fast.
111. **Zoom and contrast keep the appearance.** `Theme::desktop_for(appearance, zoom, contrast)` replaces the
     always-dark `Theme::desktop` for runtime changes; light mode gains a high-contrast variant (text faint ≥ 7:1,
     borders ≥ 3:1). Shortcut labels are derived from the binding's keystroke spec (`keys::label`, ⌃⌥⌘⇧ order).
112. **One icon set.** `mlc_ui_kit::icons` re-exports the theme's Phosphor glyphs (workspace depends only on the
     theme); every former kit name, including the attachment icons, still exists.
113. **Numbered code keeps its highlighting.** Markdown fences of 4–200 lines get a line-number gutter and render
     row by row; `CodeBlock` clips the spans highlighted at parse time to each row instead of highlighting again
     (99c/99h hold). Diff fences stay coloured by diff kind. Copy and the code menu copy the code as written.
114. **Scroll rails notify their view, never refresh the window**, so `AnyView::cached` views stay cached during
     drags. The redesign's fixed 640×512 modal (clamped, compact under 560×480, Tab trapped, secondary+Enter
     confirms) is used for every dialog.
115. **The dock takes the preview's chrome on HEAD's dormant-tab model.** Only each pane's active tab is live, every
     structural change ends in `commit`, identity is `TabId` (entity ids change on every rebuild). On top: the
     preview's tab strip, compact switcher, insertion markers, edge drops, the view launcher (Cmd+T) and per-kind
     minimum sizes. Kinds declare their facts in the registry (`KindTraits`: minimum size, tool, frameless,
     launcher visibility, keywords, icon); the dock names no kinds. A split that would not fit opens as a tab, and a
     window smaller than the tree's minimum scrolls. A secondary click on a tab emits `DockEvent::TabMenu` and the
     app owns the menu; non-view launcher rows (Terminal, Commands) are app-registered `LauncherCommands`.
116. **Store lookups use slot indexes with a verifying fallback**, and removing a project drops its rooms in one
     pass. Clearing a room leaves an empty loaded page (unread and preview gone, last activity kept) and drops pages
     that were in flight, so a late page can't bring deleted messages back. A deletion that arrives while the first
     page loads is buffered and replayed. When an event batch removes the selected room the store emits
     `SelectionChanged(None)`.
117. **Capabilities are probed on connect and learned from answers.** `can(ManageAction)` starts true. On every
     (re)connection the store forgets what it learned and sends one read-only probe (`ListFiles` for the nil project
     id); only mlcd's own decode failure ("unsupported request (…); this mlcd … is older than the client") turns
     all ten actions off at once, since they came together (105). Until it answers everything stays available, and
     an answer from an older connection is ignored. Later, an action that fails with "not available yet" or
     "unsupported request" is disabled on its own until the next connection. Plain errors disable nothing. File requests report errors to the caller (shown in
     the explorer) instead of the global toast.
118. **UI preferences live in the store.** `StoreState.prefs` (preferred provider, model accounts, per-agent
     accounts, fast flags, favourite models) changes only through setters that notify on change. The preferred
     provider (`ui.spawn.default_provider`) and favourite models (`ui.models.favorites`) persist as settings; the
     rest is session-only. Favourites start empty (the preview's were demo names).
119. **Mock workers are lazy.** The mock no longer keeps a thread per agent: a worker starts with an agent's first
     turn and retires when its queue is empty, carrying a generation number so a stale thread never removes a newer
     one. A queued turn whose prompt was deleted, or whose room was cleared, is skipped. Deleting a streaming reply
     cancels it (as the protocol says) and `StopAgent` ends the reply as Cancelled at once.
120. **The delivery queue is client-side and follows replies through events.** Session-only, in `mlc-ui-state`,
     sending each step with the composer's `PostMessage`, so it needs no protocol. A step's reply is the target's
     first message in its room after dispatch; an idle agent without a seen reply, or a reconnect, triggers a
     history check, never a timer. Parallel, Route and ByAgent steps put `@handle` in front and defuse other
     mentions, so the daemon's routing can only hand the step to its target; a route hand-off carries only the
     visible text of the previous reply. Explicit targets that are offline are brought online with the message;
     a Serial job pauses instead. A cancelled, failed or deleted reply ends its job and nothing after it starts;
     clearing a room or removing an agent drops its jobs.
121. **Copies.** With history a copy is `ForkRoom` per room; without history it is composed from
     `CreateChannel`/`CreateThread`/`SpawnAgent` with `<name>-copy` names (retry on `Conflict`). The Chordinator is
     left to the daemon. A project copy asks for its root, because the daemon never copies files and two projects on
     one root would export to it. Nothing is rolled back when a copy fails halfway; the error says what exists.
122. **Clearing a conversation is a hard reset.** `ClearRoom` deletes the room's messages (a channel's threads keep
     theirs), denies its agents' pending permissions, stops their actors, resets their backend sessions and starts
     again those that ran, so the next turn starts empty for chat-loop agents and Claude Code alike. Memory records
     stay.
123. **Deleting a message cancels it first**; it is removed once its turn has finished, so no late write brings it
     back. Agents keep their backend context until the room is cleared or they restart.
124. **Editing an agent restarts it.** `UpdateAgent` is refused while the agent is busy; names stay unique per
     project by handle; the Chordinator can't be renamed and nobody takes its name; an empty model means the
     provider default. A running agent restarts on the new spec in the same room, branch and working copy (a new
     provider also starts a new backend session), and a notice says what changed.
125. **Removing an agent keeps its work.** `RemoveAgent` (and deleting a post with agents) denies its permissions,
     stops it, commits what its working copy holds to its branch, then deletes the working copy and the record.
     The branch stays; for `RemoveAgent` the room and messages stay too. The Chordinator can't be removed.
126. **Project files come from the VCS, not the root.** `ListFiles`/`ReadFile` serve `main` (or a named branch's
     head), so clients see what agents see, ignored files never appear and mlcd never reads the project root for
     the explorer. Credential locations are hidden and refused like agent reads. Sizes come from blob headers;
     `max_bytes: Some(0)` means the default cap. `Outline` answers from the code index, like `Grep`.
127. **A fork copies the conversation, the agents and the branch point.** `ForkRoom` copies messages up to
     `through` into an empty room or a new sibling (`<name>-fork`, `<title> (fork)`), respawns each resident agent
     but the Chordinator (name kept if free, else `-copy`, `-copy-2`), branching where the original stood at the
     fork point (from `main` across projects). New ids, remapped authors; reasoning and pending cards dropped,
     streaming becomes complete, commit cards kept only within a project. One transaction; a failure removes
     everything again. Chat-loop copies read the copied history like any chat agent; Claude Code copies get a
     one-time `<malachite-context>` block (newest 24 KiB, pointer to `read_channel`) with their first input,
     kept in the setting `fork.context.<agent>` until handed over.
128. **Mock seeds: Demo, Showcase, Empty.** `MockSource::new()`/`with_options` keep the small Demo seed every test
     depends on. `MockSource::showcase()` (used by `malachite --mock`) adds the preview's data: `#code-review`, 224
     library projects, the symbol catalog, extra models and favourite models (226 projects, 679 channels, 732
     posts, 284 agents, 1805 messages). `MockSource::empty()` (`--mock --empty`) has nothing. The seed is a
     separate constructor (`with_seed`), not a `MockOptions` field, so existing struct literals keep compiling.
129. **The showcase respects the online cap.** Only `agents.max_online` seeded agents are online (with their
     backend leases); the rest start offline and no thread starts until a turn runs. A big demo must not look like,
     or cost, 284 running agents.
130. **Mock project files live in the mock.** Each mock project serves a fixture chosen by its root folder name (a
     Rust workspace or a Next.js app) with its commits' diffs replayed on top, so agent branches show their
     changes. `ListFiles`, `ReadFile`, `Outline` and `Grep` follow mlcd's rules (normalized paths, credential
     refusal, binary detection, byte cap, regex grep over indexed files), so the explorer and the mock terminal use
     the same calls on both sources. The app holds no fake data.
131. **Nav widgets re-render on metadata only.** Sidebar, forum, agents and palette observe the store through
     `meta_revision`; a streamed token, a commit or a sub-zero update neither rebuilds the tree nor re-ranks the
     palette. Forum cards read `room_preview` and palette recency `room_last_activity`, so nav never loads history.
132. **Nav management goes through the store.** Rename and Confirm dialogs call `AppStore::rename`, `remove`,
     `clear_room` and `stop_agent`, wait for the answer and show the source's error in place; `can_rename`/
     `can_remove` turn a dialog into an explanation up front (the Chordinator, an older mlcd).
133. **Docked widgets keep their view state.** Sidebar search, filter, pins and order; forum search, view and sort;
     agents scope, search, filter and sort come back when the dock rebuilds a hidden tab. Switching forums resets
     the search and view but keeps the sort.
134. **The palette offers only panels someone can open** (registered kinds, or kinds the app lists in
     `ExternalPanels`, like the terminal; opening one emits `OpenPanel`). Panel commands show the live binding of
     the app's `PanelShortcuts` action in platform notation, or nothing when unbound.
135. **macOS keys in nav.** Find is ⌘F (Ctrl+F keeps moving the caret in text fields); ⌥1–4 / ⌥S view keys work
     because gpui reports the unmodified key; ctrl-click is a right click, so every menu opens on it.
136. **Project attention means pending approvals**, and account sign-in and the connection status leave the
     sidebar for Settings → Providers and the status bar. A live agent's Stop button sits in its expanded row.
137. **The chat's empty state teaches the first step** ("Add your first project", with the platform's ⌘⇧N) only
     when mlcd is connected and there are no projects; while disconnected an empty store means "not loaded".
138. **A pinned chat unpins when its room is deleted, not when it is missing.** It remembers having seen the room;
     a pin restored before the store lists the room stays pinned.
139. **"Jump to latest" is derived from layout** (read after prepaint, notify only on change), because gpui's
     `is_scrolled_to_end` is `None` while rows are unmeasured. The chat's tab-strip toolbar compares a small key
     (room, tab, compact, steps, busy, agent, topic) and re-renders only when it changes.
140. **Diff lines are highlighted per row, lazily** (once, when first drawn, by file extension), not with a kit
     `CodeBlock` per row, because diffs are virtualized lists of thousands of lines. Pinning a file in the symbol
     inspector lists its `Outline` (falling back to search hits). An empty symbol query sends nothing; typed
     queries fetch up to 1024 hits. `Surface::Code(text, diff)`, `Symbol(name, "path:line")` and `Change(id)` keep
     the preview's menu meanings.
141. **System widgets declare their glyphs and traits**, so hidden tabs show the right icon; KDL kinds take the
     file's `icon=` (unicode or Phosphor code point, else the layout glyph) and a deleted file's kind stays
     registered but leaves the launcher. The Apply-UI card stays 12 px above the status bar and has no frost
     behind it. The processes table drops columns (lifetime, state, memory, CPU) when narrow.
142. **The composer has four suggestion kinds, first match wins**: an `@name` lists agents (98's order); a
     line-start `/` lists commands; a `#` token lists the project's channels and loaded posts (inserted as plain
     `#name` / `#forum › title`); a `/` token lists saved prompts, next steps, then the 16 templates. Tokens inside
     paths, addresses or words never trigger.
143. **Unsent text is kept per room.** Switching rooms stashes and restores drafts (undo never brings back another
     room's text; chips follow 99h). A send that fails after the user moved on goes back into its own room's draft.
     Drafts of other rooms are saved with the widget (`"drafts"`), so they survive the dock dropping it.
144. **The delivery queue engages only when asked**: the room's route is not Serial, or its queue is paused or
     already holds messages. Slash commands, messages naming an agent and unready chips always go at once. A plain
     message to a busy agent is posted at once too: mlcd queues deliveries durably, while the client queue is
     session-only and would lose the text on quit.
145. **Composer shortcuts on macOS**: ⌘⇧M model picker (⌘M is Minimize), ⌘/ prompt library (⌃Space switches input
     sources), ⌘⇧D delivery panel, ⌘1–⌘9 favourite models; Ctrl elsewhere; never while an input method composes.
146. **The model picker writes through the store.** Favourites are `ui.models.favorites`; accounts and "Fast" are UI
     preferences; a model or effort change is `UpdateAgent` (refused changes leave preferences untouched, and once
     unsupported the rows are disabled). Effort levels follow the backend (Claude Code: low…max; other mlcd
     providers: low/medium/high; the mock: all seven); a switch keeps the effort when accepted, else medium.
     Multi-account badges, Fast and "subscriptions" wording are mock-only (106).
147. **Saved prompts are app-wide settings** (`ui.saved_prompts`, `ui.show_next_steps`). The library never writes
     before it has read: edits made earlier are kept and replayed onto the stored values, a failed read is retried
     (next widget, reconnect, next edit) and a failed write is shown in the composer; "Return to editor" restores a queued message's exact text, route and chips (and
     says how many chips could not be restored when it was queued from another tab).
148. **Finished agents are not delivery targets**, like stopped ones: their process and working copy are released.
     Composer and toolbar controls expose their element ids as debug selectors in test builds only.
149. **Delivery routes persist with the chat widget** (`"routes"`, non-Serial only, per room, like drafts), pruned
     only once every project's channel list is loaded.
150. **Composer thumbnails are decoded locally** from the picked or dropped file or the pasted bytes, off the main
     thread, with the transcript's image bounds (99e), owned by the widget and released with `cx.drop_image` when the
     chip goes. The suggestion list gets a pane-local shade instead of `frost`: it must draw in the composer's own
     pass (a deferred element can't be drawn by the test harness), so the shade is clipped to the pane.
151. **The topic and the room agent's branch are always visible** (a faint caption in the chat's toolbar with
     "{topic} · {agent} on branch {branch}" in its tooltip; the topic also under an empty transcript), since the
     preview removed HEAD's chat header. A pin restored from saved state to a room the loaded store doesn't list
     shows "This conversation was deleted" with the composer disabled until the user follows the selection; pins
     made in-session keep "seen, then gone".
152. **Tab and Shift+F10 are root fallbacks, not key bindings.** GPUI matches bindings before key-down listeners, so
     global bindings would take Tab from the composer's completion, forms and modals, and Shift+F10 from inputs and
     lists. The root handles them last in the bubble phase, only when nothing took the key and nothing modal is
     open: Tab / Shift+Tab move focus, Shift+F10 opens the active room's menu, else the workspace menu.
153. **Context menus are one popup in the root, gated by the store.** Every `Surface` menu is built in
     `app/chrome.rs` and acts through `AppStore` or nav dialogs. A row is offered only when the source can do it
     (`can_rename`, `can_remove`, `can_replicate`, `can_clone_project`, `can(ManageAction)`). Tab right-clicks
     arrive as `DockEvent::TabMenu` (Duplicate, Open beside, Close, Close group). Lower crates raise menus through
     the `ContextMenu` / `ControlMenu` globals. `Surface::Change` carries a changeset id, so its menu copies the
     revision.
154. **Cloning a project asks for its folder and copies no files.** "Clone project…" and "Fork project with
     history…" open a dialog prefilled with the source root that warns that channels, posts and agents are copied
     but files are not, and that two projects on one folder both export to it.
155. **Appearance is per user** (`ui.appearance`: zoom −1..4, contrast, reduce transparency), applied with
     `Theme::desktop_for`, `ReduceEffects` and an opaque window background when contrast or reduce transparency is
     on (blurred otherwise). The traffic lights are re-centred in the caption on every change. A change made before
     the saved value loads wins.
156. **The titlebar is its own cached entity with native traffic lights on macOS.** It notifies only when its
     breadcrumb changes. The app owns the titlebar drag (`start_window_move`, double-click zoom); no drawn window
     buttons; 84 px left inset (12 px in full screen).
157. **Saved layouts survive unknown kinds.** Only widgets whose kind this build doesn't register are removed (and
     panes emptied by that); the default is used only when nothing usable remains. The default layout is
     `Sidebar | Chat | Tabs[Agents, Diff, Symbols, Files, Orchestration]`. Every app kind (`files`, `orchestration`,
     `approvals`, `outbox`) builds its real view; there are no placeholder widgets.
158. **`malachite-ui --mock` shows the showcase seed, `--mock --empty` starts with no projects**
     (`mlc_ui_app::mock_source(empty)` is the single choice point; tests keep `MockSource::new()`).
159. **Model accounts are an app-wide book** (`app::accounts`, one global entity) and the source of
     `prefs.model_accounts`, which the chat picker and the agents inspector read. On the mock it holds the preview's
     demo subscriptions (environments, quota windows, editable, pinnable). On mlcd it is one account per signed-in
     or external provider, derived from `AuthStatus` and rebuilt only when that list changes.
160. **Settings is the only sign-in surface.** On mlcd, OpenAI signs in through `AppStore::login` and the browser;
     providers without a browser sign-in (xAI, custom) get a masked API key field (`SetApiKey`; the key is never
     logged or shown again). Claude Code stays external and Malachite never touches its login. Only OpenAI is
     treated as browser sign-in because it is the only OAuth provider in `mlc-auth`; an additive capability field
     would remove that assumption.
161. **Settings follows 106 (G6).** Plans, environments, quota windows and countdowns, pinning to the status bar,
     dollar estimates and the simulated sign-in appear only on the mock, labelled "Local preview". mlcd shows real
     data only: sign-in state, the default provider, favourite models (`ui.models.favorites`, with their ⌘1…⌘9
     picker shortcuts) and token counts from `AgentInfo`. "Set as default" writes `ui.spawn.default_provider`. The
     dialog re-renders on `meta_revision` and the account book, not on streamed tokens; "Refresh status" also
     re-samples the status bar telemetry.
162. **The terminal drawer is a project terminal.** On the mock it is always the simulated shell, so demos never
     touch the machine. On mlcd it runs `$SHELL -lc` per line in the project root, with no PTY (stdin `/dev/null`,
     `TERM=dumb`, pagers off; editors and password prompts are not supported), one foreground command at a time
     (background jobs allowed), and a bare `cd` going to the project root. Each command is tagged, gets its own
     process group, and is registered with sub-zero as Bounded with a 30-minute deadline under one owner per
     session (`other:terminal:<project>:<app pid>-<n>`). Registration failures are only logged. End session,
     removing the project, closing the window and quit kill the session's groups and release the owner. The UI does
     not kill at the deadline: sub-zero flags overdue Bounded processes and the user decides. (How a command runs:
     replaced by 457; the mock is as said here.)
163. **The human terminal is not an agent** (G9), so `mlc-policy` does not apply and commands run in the user's real
     project root as children of the GUI; writes reach Malachite as human changes when mlcd imports them. This is
     the one place the GUI touches the project root directly. Owner: review whether you want it there, or in a
     working copy of its own.
164. **Status telemetry is its own entity** (memory, disk, process tree, clock; a macOS sampler every 5 s off the
     main thread) and notifies only when the rounded values it shows change, so ticks never re-render the root.
     Other platforms show "Unavailable", not zeros. Errors and a disconnect take the place of the right-hand
     indicators instead of squeezing between them. The approvals count opens the longest-waiting request.
165. **Orchestration delegates only through the client delivery queue** (one recipient `ByAgent`, several
     `Parallel` or a `Route`, always in the task chat's queue), so it shares ordering, pausing and replies with the
     composer and the Delivery queue panel. Offline agents may be chosen (the queue brings them online). Drafts are
     per project, in memory only.
166. **Approvals and the Delivery queue are cross-project inboxes** over `AppStore`: approvals answer with "Allow
     once" or "Deny" ("Always allow" stays in the chat and the agents panel); the outbox pauses, reorders and
     removes jobs ("take back into the composer" stays in the chat). Both re-render only on `meta_revision` (and
     `queue_revision`).
167. **Prose line height stays 1.6**, as in the preview's code; its README's 1.75 was not what it rendered.
168. **The sidebar's first fold is for fresh sidebars only.** A new sidebar collapses every project but the first,
     once, when projects first load. A saved sidebar that already has a `collapsed` set keeps it: builds from before
     the fold always saved `collapsed` and never `folds_initialized`, so that combination counts as already folded.
169. **Keyboard menus open at the focus, not the pointer.** Shift+F10 and the Menu key open a context menu under the
     selected row, inside the panel when nothing is selected, and, when no widget takes the key, inside the focused
     pane or the terminal drawer. A right-click still opens at the pointer. (The dock doesn't report pane bounds
     yet; the app derives the active pane's rectangle from the split sizes.)
170. **Rows follow the daemon.** The project menu offers "Browse files" only when mlcd can list files; the View
     menu, the shortcut, the palette and the launcher still open the Files view, which says in one line what this
     mlcd lacks instead of a raw error. A stale Fork row in an already open menu does nothing when clicked.
171. **Usage counts current agents only.** mlcd has no request for historical token totals, so the Usage page and the
     status bar tooltip add up the agents that exist now and say so; the mock keeps its "Total". The providers
     that sign in through the browser are listed in one place (`browser_sign_in`), mirroring mlc-auth.
172. **The tab strip has no split or close-pane buttons** (the preview's strip). Splits come from dragging a tab to
     an edge or "Open beside" in the tab menu; "Close group" closes a pane; the keyboard actions and bindings stay.
173. **A forked Claude Code copy gets its `<malachite-context>` block after the request** (still with its first
     input, 127), so the request stays the first line: the copy's current task, its auto-commit summary and what
     the repo map is ranked against.
174. **Removal waits for the actor.** `RemoveAgent`, `UpdateAgent`, `ClearRoom` and a fork rollback wait up to four
     times `DaemonConfig::stop_timeout` (15 s) for the agent's actor to exit. A removal goes on after that, and a late
     state change never brings the agent back (publish only updates existing records and drops the event).
     `UpdateAgent` changes nothing if the actor didn't stop; `ClearRoom` doesn't restart it next to the old actor and
     says so in the room. `DeleteMessage` keeps the message's delivery record, so a running turn can't hand the
     same work out twice.
175. **Work that can't be saved is kept, not deleted.** If committing a removed agent's working copy fails (for
     example, it waits on a merge decision), the copy moves to `kept/<name>-<id>-<ms>` in the project's data folder
     and a system notice gives the error and the path (the agent's room for `RemoveAgent`, `#general` or the first
     text channel for a deleted post; a fork rollback only logs it).
176. **The Chordinator is never copied** ("Clone agent" and "Fork with conversation" aren't offered for it). The mock
     forks and edits agents like mlcd: names kept when free in the destination, commit cards only within a
     project, a "Forked from …" notice, mentionable names only, an empty model means the provider default, and a
     notice for every visible change. The rename dialog refuses an unmentionable agent name before sending.
177. **The terminal never moves a command to another folder.** A command whose folder is gone or blocked by macOS
     privacy is refused with a message and the line stays in the input; a bare `cd` is always the project root.
     The GUI touches the root only when the user runs a command or `cd`s, never while following the selection.
     A command's process group is watched until it is empty and its id is never signalled after that; jobs are
     keyed by their own id. Removing the last project ends its session too. (Since 457 the shell itself decides where
     its commands run; the terminal decides only where a shell starts.)
178. **SIGTERM and SIGHUP quit the app like Quit** (a second signal ends it at once), so a sub-zero UI restart and
     logout still save the layout and end terminal sessions; sub-zero reaps the UI itself during a restart, and a
     SIGTERM from anyone else is a user quit. On connecting, the terminal releases the sessions of terminal owners
     whose app process is gone (no panic hook: GPUI catches some panics). "Open in terminal" on a folder only
     Malachite's copy has keeps the current folder with a note, and is "main only" on a branch. "Copy contents"
     copies up to 8 MiB and says when it copied part of a file or nothing.
179. **Nav's shortcuts never open under an app dialog.** While Settings or the clone dialog is open, ⌘K, ⌘N, ⌘⇧N and
     the app's Commands action do nothing; an open context menu closes first and the action goes on (extends 152).
180. **⌥ keys that type one ASCII symbol go to the search field** (Spanish ⌥2 "@", ⌥3 "#"); with the list focused,
     ⌥1–4, ⌥S and ⌥D stay view keys on every layout (amends 135). Posts a manual forum order doesn't know yet lead
     it, newest first; posts with unread messages are never behind "Show N more"; saved order for things that are
     gone is dropped once their list has loaded. Keyboard menus in the forum, agents, Changes and Symbols panels
     open under the selected row; the ⌘⇧M picker hangs from the model button.
181. **A chat's unsent text remembers its room** (`"draft_room"`): rebuilt on another room or restored before a
     selection, it waits in its own room's draft; text saved without a room stays and the first room's draft is
     added after it. A restored Trajectory view applies to the first room selected. Sent attachment previews are
     released even if the chat closes before mlcd answers.
182. **A text channel can take another icon than `#`, and a color for it; forums keep theirs.** The choice is two
     optional names on `Channel` (`icon`, `icon_color`), never glyphs or RGB values: `mlc_protocol::appearance`
     lists the 39 Phosphor icons and 9 colors, `None` is the default (`#`, no color), and `check_icon` / `check_color`
     check and normalize one name. Names are what travel and persist so each client draws them its own way: the GUI
     maps an icon name to a Phosphor glyph (`icons::CHANNEL_ICONS`) and a color name to a shade of the active theme (soft accents on
     dark, darker shades on light, each at 3:1 against every surface and overlay). The catalogs may only grow; a name
     this build doesn't know is drawn as the default and never stored by it. `SetChannelIcon { id, icon, color }` is a
     patch, like `AgentPatch`: a part left out is kept, `null` is its default, a name sets it. Clients send only what
     the person changed (the dialog compares with what it opened with, `mlc ch icon` sends only the flags given), so
     a change made elsewhere to the other part isn't undone and an icon a newer build chose survives a color change
     from an older one. mlcd answers `NotFound`, then `BadRequest` for a forum, then `BadRequest` for a bad sent
     name (the request changes nothing then), merges the patch with the stored look in the store's write transaction
     and publishes `ChannelUpserted`.
     **Store schema version 4** adds the two columns; as with every migration, an mlcd built before it refuses the
     database (`SchemaTooNew`), so going back needs a backup of `malachite.db`.
     In the GUI "Change icon…" (text channels only, hidden when mlcd can't) opens a dialog like the one in the
     request: a large preview, ten icons to a row with the default `#` first, and "no color" plus nine swatches. Both
     are radio groups with one Tab stop and arrow-key movement; Save sends one request with the parts that changed,
     and an unchanged choice sends none. The icon shows in the sidebar, the palette, the titlebar breadcrumb and the
     composer's `#` suggestions. A chosen color replaces the selected row's accent, but "needs approval" still turns
     the icon to the warning color.
     `SetChannelIcon` is a `ManageAction` but came after the first ten, so an mlcd with those can still refuse it,
     which turns only that action off. Not done, on purpose: copies (Clone channel, Fork conversation) start with the
     default look, the create dialog doesn't offer icons, and forum posts and agents are unchanged.

### Updates: integration fixes (taken without the owner, 2026-12-18)
183. **Adversarial-review findings fixed during integration.** `mlc-release`: a FIFO planted in place of `meta.json` or a
     managed file no longer hangs `open(2)` (`O_NONBLOCK`); `mlc-release manifest --reuse` refuses a re-issue whose files
     differ from the previous manifest (only the dates may change; the tool writes nothing); the updater judges freshness
     against `max(clock, last_check_ms)` so a clock set back cannot revive an expired manifest, and `state.json` keeps the
     `published_ms` of the highest version seen (`highest_published_ms`) so a validly signed *earlier* publication of that
     version is a `Rollback`; an `https` feed base or redirect that names loopback, a private, link-local or unique-local
     address, `localhost`, `*.local` or `*.internal` is refused (the `MLC_UPDATE_ALLOW_LOCALHOST_HTTP` switch still lets a
     developer reach loopback), and a signed artifact `url` may not be an IP address of any spelling or an internal name
     (`https://127.0.0.1/x` used to be accepted: its test moved to the refused list); `Managed::sync_file` conflicts instead
     of merging when an input exceeds 256 KiB or 8000 lines (the line diff is unbounded) or when a clean merge of a `.toml`
     file no longer parses; small-order and non-canonical Ed25519 public keys are not usable keys; a signed release must
     carry a signature file in the `release.json.sig` format and `meta.json` records the SHA-256 of `release.json` and its
     signature, which `reverify` compares (a manifest rewritten after install loses the label; an attacker who rewrites
     `meta.json` as well is not caught without re-verifying against the key set). `mlc update` accepts `file:///dir` in
     `updates.url` like mlcd (`feed::file_url_path` is shared).
184. **Open, needs the owner: a stolen day-to-day key can still take over key rotation for good.** With threshold 1 any
     key of the set may sign a rotation, so a statement with serial `u64::MAX` replaces the set on every client that sees
     it and nothing the standby key signs afterwards can win (`docs/RELEASING.md` 8.7 documents the manual repair). Every
     rule that lets the standby key override it (the previous set, the embedded set, an issue date) lets a key that was
     revoked undo its own revocation in the same way, so it needs a product choice: roles (a rotation needs the offline
     key), a threshold above 1 for rotations, or a delay. `crates/mlc-release/tests/review_1.rs` stays red until then.

### Updates: what was built and why (written after the code, 2026-12-18)
The spec is `docs/specs/updates.md`; these entries record the choices behind it and where the code departs from the
first design. Numbers 200 and up are reserved for the providers work.

185. **Every binary knows what it is, and clients read capabilities instead of probing.** `mlc_protocol::build`:
     `BuildInfo { product, component, version, commit, channel, api, min_peer_api, store_schema, caps, wants }`.
     `Hello` carries one each way (both `#[serde(default)]`). A daemon that sent a `BuildInfo` is believed: the GUI
     gates `ManageAction`s on `caps` (`manage.v1`, `channel-icons`, `updates.v1`, `quiesce`, `build-info`); only a
     daemon that sent none is probed and learned from refusals, as in 170. The reason is the failure this started
     from: an older mlcd answered the new UI's probe with "unsupported request", the UI took that as "no management
     features" and said nothing, for a day. `compat(me, peer)` gives `Ok | Degraded | PeerTooOld | SelfTooOld |
     PeerUnknown` and the GUI shows a banner (a state, not a toast) with the button that fixes it; `mlc` prints one
     line on stderr and never refuses. A client is never refused by mlcd for its build. `API_LEVEL` and
     `MIN_PEER_API` are both 1 and change only for a breaking change; an additive feature adds a capability string.
     A binary's identity is also embedded (`embed_build_info!`, its own Mach-O section) so sub-zero, the updater and
     `mlc-release` read it from the file without running it; every binary answers `--build-info` and `--version`.
186. **The commit comes only from `MLC_GIT_COMMIT`; there is no build script.** `option_env!` at compile time, `dev`
     without it (the channel likewise from `MLC_CHANNEL`). A `build.rs` that asked git for the hash would rebuild
     `mlc-protocol` and everything above it after every commit, which makes iterating on the daemon and the UI
     unbearable. `script/release.sh` sets both variables, so a release says which commit it is and a dev build
     honestly says `dev` (its release id is `<version>+dev`). The cost is that a dev build cannot tell two commits
     apart. The health check compares the version always and the commit for a signed release; a local import is
     compared by version and `api` (its commit may be a digest).
187. **Authenticity is an Ed25519 signature over a SHA-256 manifest, with keys pinned in the binaries; GPG is a
     companion.** `release.json` lists size and SHA-256 of every file; `release.json.sig` is an Ed25519 signature
     over its exact bytes (verified before it is parsed, no canonicalisation). `release/trusted-keys.json` is compiled
     into every binary; a rotation statement (`keys.json`) is accepted only if the current set signed it and its
     serial is higher. Anti-rollback (`highest_seen`) and an expiry (45 days by default) bound what a replayed or
     frozen feed can do. `ring` was already in the tree through rustls, so there is no new dependency. GPG would
     need an OpenPGP implementation or the user's keyring inside the app, and an app that shells out to `gpg` for
     its trust decision is only as trustworthy as that machine's `gpg`. So `script/release.sh` also writes
     `release.json.asc` and `SHA256SUMS(.asc)` for humans and packagers, and `mlc update verify --gpg
     <fingerprint-file>` runs `gpg --verify` as a second check that can only add a refusal. mlcd and the GUI never run
     it; "GPG verification inside the app" is not built. The repository ships `release/trusted-keys.json` with no
     key: until the maintainer runs `mlc-release keygen` and commits the public half, `NoTrustedKeys` and remote
     updates cannot work. The private key is never in the repository.
188. **Nothing depends on Apple notarization; the trust story on macOS is our signature plus a stable code-signing
     identity.** Files the updater fetches itself carry no `com.apple.quarantine`, so Gatekeeper does not assess
     them; after verification `Staging::commit` removes the attribute if present, never before and never from
     anything unverified. arm64 needs at least an ad-hoc code signature, so `script/release.sh` signs the binaries
     before it hashes them and the updater never re-signs (that would change the digest). A stable identity
     (`Malachite Release`, else ad hoc) keeps TCC and Keychain approvals across updates. `codesign --verify` runs in
     `mlc update verify` as a diagnostic, never as proof of authenticity. A first install by browser is quarantined:
     the maintainer publishes the key fingerprints out of band (README, release notes) and the user compares them
     with `mlc update keys`.
189. **A release is files, not an archive.** A manifest entry is one file with a size, a hash and a mode. There is no
     tar or zip extractor to harden (no path traversal, symlink, hard-link or bomb cases), every byte is counted
     against the declared size while it streams, and an artifact identical to one in an installed release is
     hard-linked (or copied) from it instead of downloaded. The price is more requests per release; the gain is a
     small trust base and a diff of "what restarts" for free (`changes` in the status). Paths are validated like
     untrusted input (relative, normalised, `[A-Za-z0-9._+/-]`, unique after case folding because APFS folds case,
     never a file's own directory, never a bookkeeping file).
190. **Installed mode and dev mode, and a local import that is never signed.** Installed mode is "`releases/current`
     links to a release with a `bin/`": sub-zero exports `MLC_BIN_DIR=releases/current/bin`, re-resolved at every
     daemon start. Without it (today's `target/release` workflow) nothing changes and remote updates do not apply:
     every update request answers `Unavailable` and says why. `mlc update install-local <bin-dir>` imports a build
     from this machine as a release with `source: local`, id `<version>+dev<12 hex of a digest>`, shown as "local dev
     build" everywhere; it can never come from the network and the updater can never produce one. Remote updates are
     off until three things hold: `updates.url` is set (there is no default in the binary), the install is an
     installed one, and a trusted key exists.
191. **Fetch, verify and stage happen in mlcd and the CLI; activation happens in sub-zero.** mlcd and `mlc` cannot
     safely replace their own binary or restart themselves, and sub-zero can stop and start processes. So
     `mlc-release` has a `fetch` feature (network, updater) used by `mlc-daemon` and `mlc-cli`, and `mlc-subzero` uses
     the crate without it: no network code runs in the supervisor, which is the process with the power to switch
     what runs. The CLI does check and download itself so it works when mlcd is down or too old to know the
     requests. `ActivateRelease` re-verifies every file, refuses a downgrade of the database schema, quiesces mlcd,
     switches `current`, restarts mlcd, health-checks it (answers `Hello` with this release's version and commit, and
     stays up 10 s), applies the UI policy and watches a 120 s probation, rolling back on failure. Two additions to
     the first design: the request answers after at most 5 s (the drain can last ten minutes) and the rest runs on a
     background thread that survives its caller, and `releases/activation.json` lets a restarted sub-zero take an
     unfinished activation over (`reconcile`), so an unverified release is never left current with nobody watching.
     A release that failed its health check or probation is `Bad` (there is no `RolledBack` status) and is never
     activated again, while one a person rolled back from is not condemned; the event for a status change is
     `ReleaseChanged` (there is no `ReleaseActivated`).
192. **The database is snapshotted before any migration, and restored only when the migration belongs to the
     activation being undone.** `Store::open` takes a `VACUUM INTO` snapshot before the first step, keeps the newest
     three, and writes `backups/last-migration.json` before that step (marked `pending`), so a migration that dies
     half-way leaves a snapshot the rollback can find; a migration that keeps failing reuses its snapshot instead of
     filling the disk. sub-zero restores it only while the release being left is still `Active` and this sub-zero runs
     its probation: mlcd is stopped and kept down, the snapshot is copied next to the database and moved in with one
     `rename`, and the migrated file is kept as `malachite.db.migrated-<ms>`. After probation the database holds
     newer data than any snapshot, so a manual rollback refuses when the previous release cannot open it and says
     what to do. This is the answer to 182's "going back needs a backup of `malachite.db`".
193. **A custom UI falls back to the default; it is never replaced and never deleted.** Compatible custom builds
     (api numbers of the identity read from the file, never by executing it) are kept, and the GUI says when one is
     based on an older version. An incompatible or unreadable one makes the release's shipped UI `current` and
     becomes `previous` with status `Stale`, with a `UiFellBack` notice; a person who applies it anyway is respected
     until the next release change. A build with no identity is trusted only while the release it was staged under
     is still the active one. The banner's "Relaunch" is `RestartUi`, which re-runs the policy and records no
     acceptance, unlike `ApplyUiBuild`. Merging a new default into a customised *Rust* UI (the first design's 10.4)
     is not built; only the hooks (`built_against`, `behind_release`, `kind: source`) exist.
194. **Managed defaults: a 3-way merge for plain files, the VCS for the system category.** The last shipped version
     of each file is kept in `defaults-base/`. A file that is missing is written, one the user never edited is
     replaced, an edited one is merged with `diffy` when that is clean, and otherwise the user's file is left alone and
     the new default is written beside it as `<file>.new`. Never an overwrite, never a silent loss. Wired to
     `routing.toml` and `agents/chordinator.md` (this amends the "written once" of 87-88); `daemons/mlcd.bash` and
     `subzero/rules.toml` are not (sub-zero owns them, and 36 still holds: an existing `mlcd.bash` is never
     overwritten). KDL widgets go through the system category's own VCS:
     release assets under `assets/defaults` are the `upstream` branch (its own root, only shipped files), and
     `main` fast-forwards or `merge(upstream -> main)` runs with the VCS's per-file rules; a file that cannot merge
     waits as a pending merge, `main` does not move, the widgets keep running, and `Malachite/#ui` gets one line
     ("Default widgets updated to 0.3.0: 2 merged, 1 needs a decision"). `defaults.synced_release` makes it idempotent.
195. **mlcd stages on its own, and a person (or an opt-in setting) applies.** With a feed, an installed release and a
     trusted key, mlcd checks 10 s after start and about every 6 h, downloads and verifies what it finds, and tells the
     GUI (`UpdateChanged`, the "Update ready" chip). Applying restarts mlcd and interrupts agents, so the default is
     `updates.apply = ask`; `when-idle` waits until no agent is busy, looked at once a minute. Settings are read when
     used, so changing one needs no restart, and an unusable value falls back and is named in `last_error`. mlcd
     accepts an `https://` or `file:///` feed and never plain `http`. Quiesce refuses new human sends, agent turns
     and hand-offs while mlcd waits for turns to end (up to `drain_minutes`, never more than 30); an agent's
     message is posted but its forwarding to other agents is held until `Resume`; a fired schedule run stays in
     sub-zero's outbox for the next mlcd.
196. **Where the spec and the code differ, the spec now says so.** Corrected in `docs/specs/updates.md`: the
     commit source (186); no `RolledBack` status and no `ReleaseActivated` event (191); local release ids are
     `<version>+dev<digest>` (190); the activation request answers within 5 s (191); the migration marker is written
     before the first step (192); the `upstream` branch has its own root (194); the CLI does not show a stale daemon
     (`DaemonInfo::stale` reaches the GUI only); `mlc daemon --restart` already existed; a feed can be a directory
     (`file:///`, `MLC_UPDATE_FEED_DIR`).
197. **The maintainer's tool never publishes, and a manifest expires.** `mlc-release` (feature `sign`:
     `keygen | manifest | sign | verify | rotate | fingerprint`) and `script/release.sh` write a feed tree and print
     what they did; copying it to a server is a separate act. Manifests expire after 45 days by default so a feed
     nobody re-signs stops delivering rather than delivering something stale for ever; `release.sh --reissue` and
     `mlc-release manifest --reuse` re-sign with fresh dates and refuse (183) if a file changed. The secret key is
     read from a 0600 file named on the command line, created exclusively and never printed or logged. Key custody,
     the re-sign cadence and what to do after a loss are in `docs/RELEASING.md`.
198. **Not built, on purpose.** Replacing `subzero` itself: a release carries one and `ReleaseInfo::subzero_differs`
     says when it differs, but `mlc subzero install` (run from inside a release, which writes the stable
     `releases/current/bin/subzero` into the LaunchAgent) is a user action, since agents cannot run `launchctl`. The
     merge of a new default into a custom Rust UI (193). GPG inside the app (187). Managed `mlcd.bash` and
     `rules.toml` (194). A default feed URL (190). Windows and Linux, delta updates, hardware keys. The open item
     that needs the owner is 184.
200. **Providers: a gateway and direct providers side by side, and no automatic fallback between them.**
     `ProviderId::OpenRouter` reaches every model OpenRouter lists with one key. `ProviderId::Hosted(slug)` reaches one
     provider's own API with that provider's key; the slug is the catalog's (`mlc_protocol::providers`: 135 OpenRouter
     providers plus the gateway, Brave Search and Firecrawl). Of the 135, 86 have a documented first-party API
     (`direct`: base URL, auth style, model list path, reasoning dialect, key variable names, each from the
     provider's own documentation); the other 49 are reached through OpenRouter only. A model picked under one provider
     stays on it. The reasons for no fallback: model ids differ between the two paths (`z-ai/glm-5.2` against
     `glm-5.2`), so a silent retry would run a different model; the two paths bill different accounts and follow
     different data policies, and an agent that quietly moves from the user's own account to a gateway (or back) spends
     money the user did not choose to spend there. A provider whose key is missing simply has no backend, and the error
     says what to add. xAI and OpenRouter keep their own backends: a catalog row can never shadow them. `hosted:xai`
     parses to the built-in xAI.
201. **Several named key slots per provider, one active, resolved in a fixed order.** People have a work and a private
     key for the same provider, and an agent should be able to use one of them without touching the other. A provider
     has slots (`default` first, then named ones); one is active, an agent may pin one (`AgentTuning::key`). A request
     uses the pinned slot, else the active slot, else the first stored slot, else the provider's environment variable,
     else a key detected in the shell files. A pinned slot that does not exist is an error, not a silent fall back to
     another account's key. The legacy single key `<provider>.json` is slot `default`, so existing users change
     nothing. Environment and shell keys are slots too (`env`, `shell`), usable and pinnable but not Malachite's to
     delete. Values are never in logs, errors, events, responses or `Debug` output: `SetKey` is the only way in, and
     the UI and CLI show the last four characters. Files are mode 0600 under the auth directory (the provider's
     directory name escapes every byte but `a-z0-9-`, so `hosted:groq` and `custom:groq` cannot collide); a slot exists
     when its file exists, so a crash never loses a key and a removal never brings one back.
202. **Keys are read from literal export lines in the user's shell files, and no shell is run.** `mlcd` starts from a
     LaunchAgent and does not see what `~/.zshrc` exports, yet that is where people keep their keys. Malachite reads
     `~/.zshenv`, `~/.zprofile`, `~/.zshrc`, `~/.bash_profile`, `~/.bashrc` and `~/.profile` as text, for the variable
     names of the catalog only, and accepts a line only when it is a plain literal assignment (`export`, `readonly`,
     `typeset -x`, `declare -x` or none; unquoted, single or double quoted). Anything else on the line (`$`, a backtick,
     `~`, a pipe, a second command, an unterminated quote) drops the whole line, so a key is never read in part. Running
     the user's shell would execute their startup code, which is exactly what a key reader must not do. Found keys
     are shown as "detected in ~/.zshrc", usable at once, and "Save to Malachite" copies them into slots. A daemon whose
     data directory is not the real one (tests, sandboxes) does not read the shell files unless `MLC_SHELL_HOME` is set
     on purpose: without that rule a test run used the developer's real OpenRouter, DeepSeek and Firecrawl keys.
203. **Anthropic: the owner now allows API keys and OpenRouter for Claude; the `claude` CLI stays the default.** This
     amends decision 1 and the CLAUDE.md non-negotiable that said Anthropic models are used only through the CLI. The
     CLI (subscription, effort low to max) is still how a Claude agent runs unless another provider is chosen. Claude
     models are also reachable through OpenRouter (the daemon's model list hides none of them) and through a direct
     Anthropic API key (`hosted:anthropic`, the Messages API, `AnthropicChat`). What does not change: Malachite never
     reads, copies or reuses Claude subscription OAuth tokens (an API key the user typed is a different thing), and
     never passes `--dangerously-skip-permissions`. Decision 1's reason still holds for the subscription: Anthropic's
     terms allow those tokens only in Claude Code and claude.ai, which is why the subscription path stays the CLI. The
     change itself is the owner's call (December 2026): someone with an Anthropic API key or an OpenRouter account can
     run Claude on it. `anthropic` as a provider name still means the CLI; the API is `hosted:anthropic`.
204. **Effort levels come from model data, as one string with `"none"` and `"on"`.** Models do not share a scale:
     Claude through the CLI has low to max, a GLM model may have three levels, a DeepSeek model has max, high, low and
     off, some models are a bare on/off switch and some cannot be switched off at all. A hard-coded list in the UI would
     be wrong for most of them, so levels come from data: OpenRouter's per-model `reasoning` object, the Codex model
     table for ChatGPT, a curated row for the CLI's models. One string carries the choice everywhere
     (`AgentSpec::reasoning_effort`, `ChatRequest::reasoning_effort`): unset is the model's default, `"none"` is
     thinking off, `"on"` is on at the default effort, anything else is a level. `ReasoningCaps::resolve` maps whatever
     was asked for onto what the model accepts (nearest level, ties to the cheaper; off is refused for a model that
     cannot be switched off), and every backend that sends a reasoning field goes through it, so an agent moved to
     another model never causes an API error. Each backend spells it in the provider's own way (OpenRouter's
     `reasoning` object, `reasoning_effort`, a `thinking` object, `enable_thinking`, the Messages API fields, the CLI's
     `--effort` and `MAX_THINKING_TOKENS=0`). The daemon also normalizes the stored effort when a model is chosen.
205. **Three guardrail presets, chosen from the model's intelligence.** Capable models do worse when over-managed and
     small models break things when left free, so one harness cannot suit both. Basic is free (lean prompt, every tool,
     nothing refused); Moderate is guarded (terse rules, a curated tool set, argument repair, read before edit, loop
     and size limits, 32 steps, small tool results, tiny context); High is Moderate plus the harness guide for
     building widgets and the GUI. All keep the core capabilities (version control, merges, `finish_task`, spawning,
     rooms, memory) and the policy engine's hard locks. The default, in order: the agent's own choice, the setting
     `agents.guardrails.default`, High for agents in the Malachite system category (they build harness features), then
     the Artificial Analysis Intelligence Index of the model: 27 and up Basic, else Moderate. A model of unknown
     intelligence is guarded: free has to be earned. The table (38 models, snapshot 2026-12-18) covers few models, so
     the rest are guessed from name, size, price and openness, combined with `min` so that one sign of "small" keeps a
     model under 27. The threshold 27 is the owner's. Claude Code agents count as 60 and are Basic. The guard does not
     run for Claude Code agents: the CLI runs its own tool loop, so only the preset's prompt and the compaction threshold
     reach it.
206. **Fast mode is a capability of the model, and never the reason a request fails.** Some models have a faster tier
     (OpenRouter's `provider.sort = "throughput"`, ChatGPT's `service_tier: "priority"`, the Anthropic API's `speed:
     "fast"`, the CLI's `fastMode` for Opus), most do not. The switch is shown only as enabled where `ModelCaps::fast`
     says so, with the reason where it is not; asking for it elsewhere resolves to Standard, a refused fast request is
     retried at standard speed, and nothing errors. The CLI's `fastMode` is written to the session's settings every time
     (`false` included): the user's own `~/.claude/settings.json` may have it on, and an agent that did not ask for
     fast mode must not bill the fast rate because of that file.
207. **A stable prefix and lazy loading, to make every request smaller and faster.** The static part of an agent's
     system prompt (identity, preset prompt, role text) is built once and reused byte for byte; what changes (the
     repository map) comes after it, so providers' prefix caches keep hitting (`ChatExtras::cache` adds the explicit
     markers OpenRouter needs for Anthropic and Google models; the Anthropic API gets breakpoints; ChatGPT gets
     `prompt_cache_key` = the agent id). Nothing is loaded that is not needed: Moderate gets no repository map up front
     (it has `repo_map` and `outline`), High a capped one (2,000 tokens), Basic one budgeted from the window (a 32nd,
     500 to 4,000 tokens); Moderate loads at most 24 raw messages of history, and an agent with a stored summary starts
     from the summary plus the turns after it instead of replaying up to 200 messages. Measured: the prompt is built
     in about 0.1 to 0.3 microseconds per step instead of 1; the real gain is the byte-stable prefix, not the CPU.
208. **Compaction never deletes the conversation, and the summary is durable.** Only what the model sees shrinks: the
     exact conversation stays in the store and on screen, with a `ContextInjected` notice where a summary was made. When the
     estimated prompt passes the threshold (Moderate 50% of the window, Basic and High 70%; the settings
     `agents.compaction.*` and a per-agent override, 10 to 95) the older exchanges are summarized and replaced by the
     summary, never cutting a tool call from its results; tool outputs older than a few exchanges become one-line
     stubs without a model call. The rolling summary is stored (`agent.<id>.summary`, at most 64 KiB) and restored
     after a restart, so a restarted agent does not replay the room. If summarizing fails the older turns are replaced
     by a one-line note and nothing is persisted. The summary is written by the agent's own model: the setting
     `agents.compaction.model` exists but is not used yet, because the chat loop can reach only its own backend. The
     `claude` CLI compacts itself; Malachite only sets its threshold (`CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`).
209. **The request to summarize is `SummarizeAgent`, because of the porcelain rule.** `docs/VCS_PORCELAIN_RULE.md` keeps
     storage-upkeep words out of requests and commands, and `mlc-cli/tests/porcelain_terms.rs` fails on a request or
     command named `compact`, `gc`, `prune` and the like, even though this "compaction" is about the model's context and
     not about the store. So the request, the CLI command (`mlc agent summarize`) and the UI store action say
     "summarize". The composer's `/compact` is a UI-only command (the protocol's slash table is frozen and `mlc` help
     does not list it) that sends `SummarizeAgent`; it is what people type for this in other tools. The request sets a
     one-shot flag that the next turn's `effective()` turns into a zero threshold; it is refused for Claude Code agents
     (the CLI compacts itself) and for offline agents.
210. **Agents may spawn agents, with limits, and the child's rights never exceed the parent's.** `spawn_agent`,
     `list_children` and `fire_child` are core capabilities in every preset (and over MCP for Claude Code). Limits are
     settings with defaults: depth 2 (people's agents are depth 0), 6 live children per agent, 24 live spawned agents
     per project (`agents.spawn.*`), plus a per-agent switch. They are checked and the child recorded as one step, so
     two spawns at once cannot pass the same count. The child is a post in a forum named `spawned` (created on first
     use) on a branch from the parent's, gets the task from the parent, and its `finish_task` summary is posted to
     the parent's room mentioning it, so the parent ends its turn and is woken instead of polling. It inherits the
     parent's provider, model, effort and permission mode; key slot and routing pin stay only on the same provider,
     fast mode only on the same model; the preset is chosen for the child's own model. Spawning counts toward
     `agents.max_online` and is refused when making room would turn the parent off. The tools stay in the list of an
     agent that is forbidden or at the depth limit; the call is refused with a sentence that says to do the work
     itself.
211. **Firing: an underperforming agent can be let go, and nothing is lost.** `FireAgent`, `RehireAgent`, `mlc agent
     fire|rehire` and `fire_child` stop the agent (its turn is cancelled, pending permission requests denied, process
     and per-task directories released) and mark it fired with a reason; its room, history, working copy and branch
     stay, and nothing starts it again until it is rehired (the check is at the one place that starts agents). The
     agents it spawned are let go with it and come back with it. The Chordinator cannot be fired. `AgentStats` (turns,
     failed turns, tool calls and errors, loops stopped, compactions, saved tokens, average turn time) is kept per
     agent so the GUI can say when one is underperforming (at least 5 turns with half failed, or at least 20 tool calls
     with half errors) and the person decides: the harness never fires on its own.
212. **Web tools: Brave Search and Firecrawl, and a guarded plain fetch.** `web_search` uses Brave, else Firecrawl
     (setting `search.provider`); `web_fetch` uses Firecrawl, else a plain HTTPS GET. A page is untrusted input to a
     model, so it is wrapped in `<untrusted_web_content>` (the tag escaped inside the page) with a warning, and a model
     sees one fixed sentence per kind of failure, never a provider's error body. The plain fetch is the boundary between
     a model (or a page that talks to it) and the user's own network: https only, port 443 or 8443, no credentials in
     the URL, every resolved address must be public (no loopback, private, link-local, CGNAT, multicast, the metadata
     address, and the IPv6 forms of those; of IPv6 only 2000::/3), the connection is pinned to the addresses that were
     checked (no second resolution, no proxy), redirects are followed by hand (4 at most) and each hop is checked
     again, 2 MiB and 20 s, text content types only. Calls cost the user's credits, so they are never retried against the
     same backend; the one exception is a Quota or Unauthorized answer, which moves the call once to the other configured
     backend (and an explicitly named backend never falls back). 20 calls a minute per agent and 120 an hour per project.
     Requests that carry a key in a custom header (Brave, Firecrawl, the Anthropic API, direct providers) follow no
     redirect.
213. **Provider marks: a Phosphor glyph, then a vendored SVG, then a monogram.** One function (`provider_mark`) draws
     every provider; no screen keeps its own `match`. A Phosphor logo glyph is used when Phosphor has one (OpenAI, Google,
     Meta, Amazon, and xAI's `x-logo`; the claude CLI keeps the quill, OpenRouter a fork). Otherwise an SVG vendored
     from `artificialanalysis.ai/img/logos/<name>.svg`, fetched by a maintainer script, sanitized (no scripts, no
     external references, 40 KB cap) and embedded, so the app never downloads a logo at run time (56 are vendored).
     Otherwise a monogram (the first letter on a hue from the slug). xAI is never drawn as a lightning bolt.
214. **Providers integration (the integrator's calls).**
     (a) *Shell files are only read for the real data directory* (see 202). `AuthManager::shell_home()` is the one place
     that says where, and the daemon's own scans use it.
     (b) *A `write_file` to a path that is not on disk is a new file* and is not refused once (the guard learns the
     workspace from the chat loop); an existing, never-read file is still refused once. The scripted tests that edit
     without reading pin `guardrails: Basic`: an unknown model (a scripted or custom one) runs Moderate.
     (c) *`SummarizeAgent`* sets the compaction threshold of that turn to zero (`tuning::effective` takes the one-shot
     flag), so the next model call compacts whatever the policy says.
     (d) *The agents panel hosts the fire dialog it opens itself; the context menu uses the overlay's* (`DialogRequest::
     FireAgent`), so "Let go..." works with no agents panel open. "Model and tuning..." opens `AgentEditDialog`.
     (e) *Vendored logos that are a tile with the mark cut out* (z-ai, xiaomi) lose the tile, and a pure wordmark
     (thinking machines) is dropped: as a one-colour mask the tile is a solid block and the wordmark is unreadable at
     28 px. Those providers get the monogram or the bare mark.
     (f) *`mlc-vcs` attaches a new workspace handle only to a live actor.* A stopped and restarted agent (every
     `UpdateAgent`) used to get the closed actor back while an old handle still existed, so the first turn after an
     update could not auto-commit ("this working copy is closed").
     (g) *The catalog in use is `mlc_providers::catalog::current()`*, not the embedded snapshot: the OpenRouter backend,
     the direct backends and the provider model counts read it, so a refresh reaches them. A base-URL override from the
     settings table (`providers.openrouter.base_url`) is applied to OpenRouter through `OpenRouterChat::with_base`, by
     the same rule as the catalog rows (https, or http to this machine only). The model lists the daemon caches for
     effort clamping are dropped when the backends are rebuilt and when the catalog is refreshed.
     (h) *Removing an agent deletes its settings*: `agent.<id>.meta`, `.summary` and the pending summary request.
     `chat.rs` copies the compaction's saved tokens into `AgentStats`.
     (i) *`mlc-search` has `http_client_no_redirect`*, which `TestKey` uses for Brave and Firecrawl; the unused `futures`
     dependency was dropped.
215. **The model catalog is a snapshot, refreshed from OpenRouter's public list.** The binary ships the provider list
     (generated by `script/gen-catalog.py`, never refreshed at run time) and a snapshot of OpenRouter's models (477).
     The daemon keeps a fresher copy of the model list under its data directory: refreshed 30 s after start when the one
     in use is older than 20 h, then about daily, and on `RefreshCatalog`, with an anonymous request that carries only
     `User-Agent: malachite/<version>` (setting `catalog.refresh = "off"` disables it). An answer is validated like
     untrusted input (size caps, schema, at least 50 usable rows) and written atomically; a failed refresh keeps what
     was there and says why. A model list from a direct provider is its own `/models`, cached 5 minutes, with each
     model matched to a catalog row to learn its capabilities.

### Round 2 (taken without the owner, 2026-12-18)

216. **A turn waits and asks again when the provider rate limits it.** Up to 5 times, as long as the provider asked
     (else 2, 4, 8 … seconds), at most 30 s each, cancellable; only when nothing had arrived yet. Free models answer
     429 often; before this a single 429 failed the whole turn.
217. **A refusal names who refused.** OpenRouter's "Provider returned error" now carries the provider behind it and
     its raw reason (`error.metadata`), clipped to 300 characters and dropped if it looks like a key.
218. **Detected keys are opt-in, humans can commit, souls have no default, prompts teach phases (waves) with one
     targeted task per agent, corners (G2 default / G1 / square), window blur and widget opacity, the terminal is a
     dock widget, arrangement modes.** Details: the module docs of `vcs_human.rs`, `corner.rs`, `frost.rs`,
     `docs/perf.md`. Not built: OAuth sign-in engine, workflow engine, the iOS Simulator widget (specs in
     `docs/specs/`), palette entries for the arrangement modes, the owner decision on key-rotation takeover (184).

### Dock drag fix (taken without the owner, 2026-12-18)

219. **Dragging a widget: four drop sides, the whole header is the handle, the ghost is the whole widget.** A drag
     over a pane has exactly four targets (the nearest edge: left, right, above, below; no merge-as-tab target, which
     stays reachable only through the tab-strip gaps of a real multi-tab strip and through the API). One translucent
     accent preview with a label ("Left of Chat") covers that half; the ghost shows the same label. The ghost is a
     card of the widget's size (capped to 60 % of the window, 0.8 opacity, header with grip, icon and title, frosted
     body) and not the live widget: rendering a live entity a second time would duplicate focus handles and could
     reset a terminal. The original pane is dimmed to 0.35. Escape, or a release outside the dock, ends the drag and
     changes nothing; a release over a divider drops where the preview was. The direction arrows are always visible
     24 px buttons (hidden in panes narrower than 300 px). No Reduce Motion setting exists in the repo, so the preview
     is not animated at all.

### Placement styles and item views (taken without the owner, 2026-12-18)

220. **Where a new widget lands is a setting; Grid/List/Cards belong inside widgets. The whole-dock arrangement modes
     are gone.** Settings > Layout > "New widgets open as" (`ui.placement`) picks a placement style: Split (default,
     what each opener did before: a tab, or a split beside), Fibonacci (half of the focused widget, alternating right and
     down), Master and stack (first widget 60 % on the left, the rest stacked on the right), Columns, Rows, Carousel,
     Tabbed. `Layout::place` (pure, `layout/place.rs`) adds one widget and never moves one that exists; the dock falls
     back to a tab when the kind minimums leave no room. Every path that opens a NEW widget goes through it
     (`open_kind`, launcher, palette, pinned room, New terminal); the sidebar's left-edge placement and drops stay explicit.
     Tabbed shows every tab side by side in the strip along the top. **Carousel is simplified:** a row of columns where the
     focused column takes 60 % and the others share the rest, re-centred when the focus moves (click, focus arrows); no
     swipe, no peek chrome, no snapping animation. The Tiles/Grid/List/Cards switcher, its menu, `cmd-alt-1..4`, the
     header button and the flat-mode drag/arrow code were removed; saved layouts with an `arrangement` field load (the
     widgets are kept, the field is ignored and no longer written). Per-widget **item views** (`mlc-ui-kit::items`:
     `ItemView`, `ItemViewSwitch`, `ItemCollection`, keyboard `step`) change how the items INSIDE a widget are laid out and
     are saved in that widget's state (`"view"`, absent = list). Only the Agents widget has the switch; the sidebar tree,
     forum, processes, explorer and the other widgets were not cheap to adapt and keep their layout. Grid and Cards wrap
     in a scroll container and are not virtualised (the list still is).

### Agents getting work done (taken without the owner, 2026-12-19)

230. **Compaction has a fixed ceiling and trims tool outputs inside a running tool loop.** The threshold was only a share
     of the window: kitsune (DeepSeek v4.1 flash, 1M window, 70 %) averaged 140 to 190k prompt tokens per step, 17 minutes
     per turn and never compacted. Now the limit is min(share of the window, 128k). At the limit, every tool output but
     the most recent few (2 × `keep_recent_turns`, 4 to 16) becomes the usual one-line stub, also in the exchange that is
     running; only if the prompt is then still above 75 % of the limit does the model write a summary. Trimming happens
     only at the limit, so the provider's prompt cache is invalidated once per trim and not on every step. The end-of-turn
     masking is unchanged (it still never touches the running exchange). The ceiling is a constant, not a setting.
231. **A schedule whose channel or agent is gone pauses itself.** Its run is posted once to the system channel with a
     note saying how to resume or remove it. Before, schedule #28 (`* * * * *`, made by a Chordinator whose channel was
     later deleted) posted to #schedules every minute for six hours. The owner's paused #28 is left paused, not deleted.
232. **Agents (the Chordinator's `schedule_add`) cannot schedule more often than every 5 minutes**, measured over the
     next week and a day of the pattern (so `*/2 9 * * *` counts as every 2 minutes). The tool says a schedule is for a
     recurring job and never for running something once. The owner's own schedules (CLI, composer) are not limited.
233. **`~/.zshrc`, `~/.zshenv`, `~/.zprofile` and `~/.zlogin` are credential locations.** The owner exports API keys
     there, and agents were seen grepping them out (akuma for 20 minutes, kitsune reading `GEMINI_API_KEY`). Agents
     can no longer read or write them, even with approval (writing `~/.zshrc` was an Ask in FullAuto before). The bash
     startup files stay readable because the harness runs `bash -lc`; the login PATH is computed outside the sandbox.
     Claude Code agents' Seatbelt still lets the `claude` process read the zsh files, because its Bash tool sources them
     for its shell snapshot and the daemon's PATH is launchd's bare one. Their commands that name those files are
     refused by the policy like any other agent's.
234. **Tool refusals say what to do.** `spawn_agent` with an unknown provider or model now hints "pick a provider:model
     from the list" instead of "You may not spawn agents here" (the Chordinator took that hint and gave up). The
     `submit_plan` schema states the 300-character limit for the goal and the steps, and the refusal gives the length sent.
235. **A skill folder of a git repository is fetched alone.** With `subdir`, the daemon's clone is a sparse partial clone
     (`--filter=blob:none --no-checkout`, `sparse-checkout set --cone`, then a checkout with network): the
     nb3-live2d-studio skill is 896 KiB, while its repository (artwork, docs) was refused as past the 50 MiB cap. A
     GitHub page URL (`…/blob/<rev>/<dir>/SKILL.md`, `…/tree/<rev>/<dir>`) is read as repository, revision and folder;
     before, it was cloned as a repository and "not found". The cap and the hardened flags are unchanged.
236. **Every agent is told how to work, not only Moderate's.** The owner asked for the sharpest agents a model allows
     ("even a 9 billion parameter model"). The rules come from reading every turn of the owner's projects: of sixteen
     long worker turns four ended with a report, six at the step cap with nothing said, six cancelled by the owner;
     agents kept to their own plan after the owner named an action ("spawn seedling again", "the endpoint is
     aiplatform"), narrated in Chinese, sleep-polled settings the owner controls, grepped `~/.zshrc` for keys, read the
     harness's logs and database, claimed what no check showed, drew images as ASCII art, committed a downloaded
     repository (28,516 files) and posted one report three times. Every prompt now starts with the working method of
     `prompts/method.md`: the owner's newest message first (its action first; "stop" ends the turn), understand the
     goal, look first, plan and small checked steps, debug from evidence, fetch what is missing (only what needs the
     owner is a blocker), claim only what a check in this turn showed, report and stop (ask "could I report now?" every
     ten steps or so); habits for each failure above (downloads go to the sandbox's `$TMPDIR`); one report of about six
     lines in the owner's language. This reverses "Basic gives no process": a capable model loses nothing by being told
     to verify, and DeepSeek v4.1 flash runs as Basic. Claude Code agents get a short variant. Moderate's nine rules
     cover only what the guard enforces or the harness needs. Budgets before the tool list: Basic 2,300 tokens,
     Moderate 2,600 (they were about 1,200; the prefix is cached). **The harness also makes the last step the report**:
     the tool results four steps before the cap say so, the ones before the last step say its tool calls will not run,
     and they do not; its words end the turn. The Chordinator gets "How you think" (the owner's newest message first,
     goals, live facts, done means reported with evidence, a failed task is handed over again with what was learned),
     quotes the owner's requirements in a task and checks it against the newest message, never spawns with a
     placeholder task or a guessed model, never tells an agent to find keys. The compaction summary keeps the owner's
     requirements in their own words, what was verified and what failed. A refused spawn lists the models closest to
     the one asked for (same vendor, shared name parts), not the first of the alphabet.
237. **UI tests keep GPUI's debug selectors.** Turning debug assertions off for every dependency (the dev profile, to
     make frames cheaper) also removed gpui's debug selectors, which exist only with them, and about sixty UI tests
     that find an element by selector failed whatever the code did. `cargo test` now builds gpui with debug assertions
     (`[profile.test.package.gpui]`); `gpui-macros` keeps them in every profile, because a proc macro does not follow
     the test profile and the two must agree (compile time only). The app's dev builds stay as fast. Two UI tests that
     failed only when run beside others now hold no process-wide state: the review panel's card height is per thread,
     and the perf tests that read the global render counters run one at a time.

### Browsers in the sandbox (taken without the owner, 2026-12-19)

226. **Agents get Playwright's headless shell, not a browser app.** Under the command profile, Chrome for Testing and
     Brave abort at start (SIGABRT in HIServices `_RegisterApplication`): they check in with LaunchServices, and the
     profile denies `com.apple.coreservices.launchservicesd`. Allowing that one service makes them start. Playwright's
     WebKit aborts the same way. LaunchServices stays denied, because through it a command could launch any app outside
     the sandbox. So WebKit is not available to agents. `chrome-headless-shell` does not register with LaunchServices
     and starts. It needs `--no-sandbox`: without it, Chromium's own Seatbelt fails inside ours ("sandbox initialization
     failed"), the GPU process dies and the browser exits. Our profile still confines it. WebGL works on the GPU
     (`--use-angle=metal`, "ANGLE Metal Renderer: Apple M5") or on SwiftShader.
227. **A private Playwright registry, seeded by symlinks, not APFS clones.** `PLAYWRIGHT_BROWSERS_PATH` is
     `<data dir>/sandbox/cache/ms-playwright`. Before, `npx playwright install` locked the owner's read-only
     `~/Library/Caches/ms-playwright` and retried for 10 minutes before failing: that was kitsune's "long download".
     Now an install goes into the private registry (the headless shell and ffmpeg took 7 s here). Before each command
     the daemon links each complete `chromium_headless_shell-<rev>` and `ffmpeg-<rev>` of the owner into it, and
     removes a link whose browser is gone. The full `chromium-<rev>` is not linked: it cannot start. Symlinks rather
     than clones, because a clone turns into a real 200 to 400 MB copy as soon as the owner's Playwright deletes that
     revision. Pruning a link is an unlink, never a recursive delete by the daemon in agent-writable space. Safety is
     the same either way: Seatbelt checks writes on the resolved path, so the owner's browsers stay read-only (tested).
     Puppeteer gets a private cache and skips its download, since the Chrome it fetches cannot start.
228. **One launcher for the shell, `CHROME_PATH` and Puppeteer.** The daemon writes `sandbox/browsers/chrome-headless-shell`
     (read-only inside the sandbox). It runs the newest headless shell of the private registry as
     `--no-sandbox --use-angle=metal --enable-unsafe-swiftshader <caller's flags>`. Chromium takes the last value of a
     repeated switch, so a script that asks for SwiftShader still gets it. With no shell yet, the launcher looks again
     when it runs, so an install in the same command works; otherwise it prints the install command and exits 127.
     The launcher's dir goes first on `PATH`, and the policy classes `chrome-headless-shell` as a dev tool (like `node`
     running Playwright). `"$CHROME_PATH" …` typed in the shell is still a strict ask (dynamic command name), so the
     prompt names the plain command. The pattern taught is server and capture in one command
     (`npx vite preview & sleep 2; chrome-headless-shell --screenshot=…`). A background job whose output is not
     redirected is reaped with the command; one whose output goes to a file lives on until the task ends.
229. **Text-only models are told they cannot see an image.** `read_file` of a PNG/JPEG/GIF/WebP used to answer
     "(binary file, N bytes)". It now names the format and the PNG size, says that it cannot be seen, and points at
     `delegate` (claude reads images; kitsune already used it that way), a pixel check by script, or `send_media` and
     the owner. No vision helper was built. The browser line goes into the native agents' workspace note only: a
     Claude Code agent's Bash runs under its own profile without these variables (open: it cannot run a browser app
     either).

### Google provider (taken without the owner, 2026-12-19)

221. **Google is called through its own API, not an OpenAI-compatible one.** New `ApiStyle::GeminiGenerateContent` and
     `ReasoningDialect::GeminiThinking` (additive) and one backend, `mlc_providers::gemini::GeminiChat`, for
     `google-vertex` (Vertex AI Express: `aiplatform.googleapis.com/v1/publishers/google`) and `google-ai-studio`
     (switched from its OpenAI-compatible endpoint to `generativelanguage.googleapis.com/v1beta`). Only the native API
     returns images, thought signatures and `includeThoughts`; the compat layer drops or garbles them, and agents had
     to run scripts to reach Nano Banana. The OpenRouter route (`google/gemini-*-image`) stays, but it is blocked for
     this owner, so the tool description and prompts now name `google-vertex:gemini-3.1-flash-image`. AI Studio was
     not checked live: the owner's project has its API switched off.
222. **A Google key goes to the provider its shape names.** `AQ.` is a Vertex AI Express key, anything else (`AIza…`)
     an AI Studio key (`mlc_protocol::keys::key_fits`). Both rows read `GEMINI_API_KEY` and `GOOGLE_API_KEY` and both
     are in `AUTO_SHELL_KEYS`, so the owner's `export GEMINI_API_KEY=AQ.…` in `~/.zshrc` shows up and works on
     `google-vertex` with no click, and never appears on AI Studio, where every call would have failed. `SetKey` of
     the wrong shape is refused with the right provider's name, and mlcd moves a stored key that is on the wrong row
     at start (`rehome_misplaced_keys`; no duplicate, the active key there is kept). Not done: a per-key "this is a
     Vertex key" override, since no other key shape is known.
223. **Vertex AI Express has a curated model list, and any id may still be used.** Vertex refuses an API key on its
     model list (401 "API keys are not supported by this API"), and Google's own table of Express models did not match
     what the key reaches: `gemini-2.5-flash`, `gemini-3-flash` and every `-preview` id answered 404, while
     `gemini-3.5-flash`, `gemini-3.8-flash`, `gemini-3.1-flash-image` and `gemini-2.5-flash-image` answered. The list
     is those four (`VERTEX_EXPRESS_MODELS`). `spawn_agent` and agents accept another id on a provider without a model
     list, and Google's 404 is turned into "model X is not available to this key" plus the list. The key test is a
     free `countTokens` of the first listed model; a bad key comes back as 400 `API_KEY_INVALID`. Vertex's quota
     returned 429 "Resource exhausted" on a second call within two seconds twice in a row; that is retried like any
     rate limit (DECISIONS 216).
224. **A media child's answer is its report, and its files go into the parent's working copy.** An image model has no
     tools (Gemini image models get none, nor a thinking config), so it can never call `finish_task` and nothing was
     relayed. Now, for a spawned child whose model makes images, audio or video and has no tools (or, unlisted, whose
     id says `-image`, `nano-banana`, `imagen`, `gpt-image`, `dall-e`), every answer that finishes or fails is relayed:
     the daemon writes its attachments to `generated/<child>/<name>` in the parent's working copy (new files only,
     `-2`, `-3`; plain folders inside the working copy only; `O_NOFOLLOW`; nothing for a read-only parent), posts the
     child's words, the relative paths, types and sizes, attaches the files, and wakes the parent. The parent then
     works with real files (npm, a page, a commit); only names and paths ever reach a model, never bytes. The files
     are left uncommitted in the parent's copy, like anything else it has not committed yet. Thought signatures are
     kept per session in memory (bounded) and Google's placeholder is sent for a Gemini 3 step whose signature was
     lost, so a conversation survives a restart.
225. **Images are not sent TO a model yet.** `mlc_llm::Content` has no image part, and adding one changes code that
     matches it exhaustively (`mlc-agent::compaction`, owned by another workstream). So an image model only draws from
     the words of its task: "make this photo brighter" or "use this logo" cannot work yet. When `Content::Image`
     exists, `GeminiChat` sends it as `inlineData`. Not done either: full Vertex AI (project, region, OAuth or a
     service account), video output, and the Live API.

### Capabilities per model (taken without the owner, 2026-12-19; docs/specs/capabilities.md)

238. **"Native" means native on the route Malachite uses**, not "the vendor can do it somewhere". A capability is
     Native only when the model's fact says yes and Malachite's request encoder for that provider carries the input
     (`capability::carries`): a model that reads audio behind the ChatGPT sign-in is not Native for audio, because the
     Responses route never sends audio. Every capability resolves to exactly one of Native, Malachite (tool X) or
     Unavailable (with the fix when one exists), and native wins: `web_search` / `web_fetch` are not offered to a
     model that searches and reads pages itself (fewer tools, less context, no double billing). A call to a tool that
     was not offered is refused with the route to use ("Not run: `web_search` is not offered to you. Your model
     searches the web by itself (always on): use that.").
239. **Web search is two capabilities**, searching and reading pages (WebSearch, WebFetch), because they come apart:
     a key-less agent can still read pages with the guarded fetch, and Claude Code may search freely while its page
     reads are checked (245). The UI may still show them side by side under Web.
240. **Provider server-side search is not wired this round**: Anthropic's web_search, OpenAI Responses' web_search,
     Gemini's google_search and OpenRouter's web plugin cost per call and need citation plumbing. The catalog's
     `web_search_options` and the Anthropic Models API's `server_tools.web_search` are therefore not WebSearch facts;
     those models use Brave or Firecrawl through Malachite. The one exception is a model that always searches
     (Perplexity Sonar, an override row): it is Native, "always on".
241. **The vision and audio helpers default to Auto; the owner can set Off or a model.** Auto takes the cheapest
     signed-in model that reads the kind natively on its own route, answers in text and makes no media (never the
     mock or a `:free` variant), in tiers: Google Flash direct (Vertex, AI Studio), Google Flash on OpenRouter, other
     OpenRouter models, other providers, the `claude` CLI; then price, family, provider and id, so the pick is
     deterministic. Settings → Models and `mlc helpers` say what Auto picked. A helper whose own provider's list says
     it cannot do the job is refused when set ("Pic cannot see images itself: choose a model that can"). A `null` or
     unreadable setting is Auto; `"none"` is Off.
242. **PDF and document text use macOS tools: PDFKit through `osascript`, `textutil`, `sips`, `afconvert`.** No new
     dependency, nothing to install (`ffmpeg` is used only when present and afconvert cannot read a file). The
     agents' Seatbelt profile refuses `osascript`, so PDFKit runs under a narrower profile of its own (no network,
     no Apple Events, no other programs, writes only to its scratch folder); every tool runs through
     `mlc_policy::exec` with `PATH=/usr/bin:/bin:/usr/sbin:/sbin` and 30 s. Answers are cached by content, route,
     model, question and pages under `<data>/perceive/cache` (text only, 256 MB, 30 days). Extracted text is
     untrusted: the daemon cleans it and mlc-agent fences it.
243. **Structured output is shown (Native or Unavailable) but drives no tool or request field.** Malachite does not
     send `response_format` yet; the fact only tells the owner. Gemini on Vertex and AI Studio is Native by an
     override row; catalog rows say yes or no from `supported_parameters`.
244. **One capability line in the prompt, at most 200 characters, the same bytes for the same input.** It sits in
     "## The harness" and says what the agent can and cannot do, naming the tool for each Malachite route the way
     that loop calls it (`bash` in the chat loop, `mcp__malachite__<tool>` and `Bash` for Claude Code). When it
     would be too long it drops detail in a fixed order (the search provider, then the self-evident tool names,
     then every tool) rather than drop a capability. The fixed "You cannot see images" line of `method.md` became
     "Never describe an image nobody looked at.", added only when images are Unavailable. The Chordinator gets no
     line. A Claude Code session whose line changes (a helper set, a key added) restarts with `--resume` and is told
     "What you can do changed: …", so its system prompt is never stale.
245. **Claude Code's own WebSearch is allowed without a card; its WebFetch is allowed for a public https page and
     asks for anything else.** Search reads results and nothing local. A page read could reach the owner's network,
     so the address is read strictly (https, a dotted public name with a real top-level domain, or a public IP; no
     `.local`, `.internal`, `.home.arpa`, `.test`), `example.com` / `.net` / `.org` ask, and a name that passes is
     looked up for at most 2 s and asks when it points at a private or local address (`127.0.0.1.nip.io`). A lookup
     that fails leaves it allowed, since the fetch would fail the same way; DNS rebinding after the check is not
     stopped. Full auto or an earlier approval skips the card; the signature is `WebFetch`, so one approval covers
     every address. The Chordinator is still refused both.
246. **Claude Code is offered `read_file` over MCP.** It only reads, and it opens what Claude Code's own Read cannot:
     attachments by handle, audio (through the helper) and office files (as text); its MCP description says so.
     `bash`, `write_file` and `edit_file` over MCP stay refused: it has its own, under the permission bridge.
247. **The Chordinator's capabilities say only what it can do.** It is offered no web, file or browser tools, so its
     web search and page reading show as Unavailable (no fix) instead of "through Malachite". Its input rows stay
     Malachite: an attachment is described, transcribed or turned into text when it is delivered, with no tool call.
     It still makes images through a spawned worker. A Backend fact its session disallows becomes an explicit "no",
     except images, which reach it inline. The sandbox browser is off for Claude Code (its Bash runs outside the
     sandbox) and for the Chordinator.
248. **Capability data is read leniently and fixes are constants.** An unknown capability, fact source or resolution
     kind from a newer peer is skipped, never an error; empty `via` / `fix` / `label` are left off the wire. The fix
     texts live in `capability::fixes` so the UI and the CLI recognise them and add their own way to the fix (a
     Settings link, a command). Token estimates: 4 tokens of framing per turn and 1,600 per media item without a
     count. SVG is classed as text (it is XML), video as not carried.
249. **Input media are sent newest first, typed from their bytes, within one set of per-request limits**
     (`mlc_protocol::media`: 8 items, 12 MiB, 1568 px and 1.15 MP per image). Older media becomes a short note and is
     never re-sent; a file the request has no room left for goes to the helper. OpenRouter PDFs name the
     `file-parser` plugin's free `native` engine, and only when a file part is sent. Gemini takes at most 15 MB inline
     per file and no GIF. The ChatGPT route sends no audio. Claude Code gets images as stream-json image blocks (over
     8000 px on a side refused before sending) and attachment folders with `--add-dir`, with
     `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` removed so no `CLAUDE.md` is loaded from them. This amends 225:
     images are now sent to a model.
250. **Capability badges have three looks that do not rest on colour**: Native filled, Malachite an outline in the
     info colour, Unavailable dashed and struck through, each with its word, a tooltip and an accessible sentence.
     Glyphs are Phosphor names checked against the font's GSUB table; an unknown slug gets a puzzle piece. The
     picker's filter chips keep models that do all the chosen things natively. An older mlcd gets the store's own
     estimate everywhere, captioned "estimated".

### Usage, holds and caps (taken without the owner, 2026-12-19; docs/specs/usage.md)

251. **A provider's limit holds the provider account, not one agent.** Every subscription agent on that login waits
     together, since the next one would hit the same wall. The hold is kept in `usage.hold.<provider>.<account>` and
     mirrored on each agent's `AgentMeta.hold`; messages sent meanwhile are parked (at most 64) with one notice and
     handed over in order at the resume. A dollar cap holds one agent. Resuming an agent whose hold is the account's
     resumes the account.
252. **A cap is a hold with no reset time.** "Stopped at its $5.00 cap: $5.03 spent"; only raising the cap and Resume
     (or Cancel) continue it, and resuming while still over the cap is refused. Caps are per agent, per swarm (the
     spawn-tree root and its descendants) and a default, for agents that pay per token only. mlcd itself does not
     refuse a $0 cap yet; the UI and the CLI do.
253. **Pause on warning is off by default.** When on, new work for a subscription account waits for the window's reset
     once a window reaches the set percentage (when it has one) or else the provider's warning status. A pause the
     owner resumes is not placed again before that window's reset, and turning the setting off resumes the paused
     accounts. Thresholds outside 1–100 are refused.
254. **Resume at the reset plus 60 s, 2 s apart per agent, from a clock read every 30 s.** The slack covers clock skew
     and a provider that opens a little late; the stagger keeps a dozen agents from hitting it in one second; the
     monotonic clock stops while the Mac sleeps, so one long sleep until the reset would wake late. A 7-day reset
     still resumes by itself (owner decision 3 of the round 3 plan). Quiesce wins over resume. Holds are re-armed at
     mlcd start and resume at once if the reset passed.
255. **After 3 automatic re-holds the agent waits for the owner.** A re-hold is a hold placed within 30 minutes of a
     hold resuming by itself; after the third, the agent stops resuming on its own so a provider that keeps refusing
     does not loop forever.
256. **No undocumented usage endpoints** (552 makes exceptions for ChatGPT and Grok). Meters come only from what turns already return (Claude's
     `rate_limit_event`, ChatGPT's `x-codex-*` headers and `codex.rate_limits` event, OpenRouter's `usage.cost`), plus
     OpenRouter's documented `GET /key` on refresh. No `/wham/usage`, no CLI control requests, and no text parsing of
     refusals.
257. **A subscription shows windows, never dollars.** The CLI's `total_cost_usd` is a list price nobody pays on a
     subscription, so it is not shown or counted. A Claude Code session that ran on an API key (`apiKeySource` other
     than `none`) books its dollars on the account `api-key`, and that agent pays per token from then on. Open: a
     limit hit by such a session is still held on the subscription account.
258. **`UsageChanged` goes only to clients that name `usage.v1`** in their Hello caps or wants, because an older
     client would disconnect on an unknown event. Everything else is additive (`AgentMeta.hold` / `spend`, new
     requests); no `API_LEVEL` bump.
259. **When a limit becomes a hold.** A rate limit whose hint is over 120 s becomes a hold (exactly 120 s is still
     retried), and so does any refusal after this turn's meter said a window is at its limit; a `rejected` meter on
     its own ends nothing. Only Claude's top-level status means refused: a window at its limit while the top level
     allows is covered by extra usage and reads as Warning. ChatGPT sends no status, so 90 % is Warning and a served
     response is never Rejected; only the account's own `x-codex-*` family is read, since a model with its own limit
     would otherwise pause every ChatGPT agent; a reset more than 8 days ahead is not believed. OpenRouter BYOK adds
     `upstream_inference_cost` to OpenRouter's fee.
260. **Claude Code meters are rebuilt from what the CLI sends, and nothing identifying is logged.** The CLI sends
     `rate_limit_event` only when a window moves, so the latest windows are sent again before an error `result` while
     they still say "limit reached". Dollars come from `model_usage_since_last_result`, else the growth of the running
     `total_cost_usd`. Session ids, `uuid`, `credential_expires_at` and `usageScopes` ids are never kept, and the
     daemon log never names a Claude session. `spend_check` runs once per Claude Code turn, before the session starts.
261. **The usage book lives in memory; holds, caps, spend and parked messages are stored.** The latest report per
     account is rebuilt by the next turn, so it needs no table. Without any meter the estimate counts turns (an agent
     going from idle to busy) in the last 5 hours. Spend uses the provider's cost when given, else the catalog price
     × tokens (marked estimated), waiting at most 3 s for the price.

### Round 3 process (taken without the owner, 2026-12-19; docs/specs/round3-plan.md)

262. **This round's builders ran on Opus, not the plan's Sonnet.** The round 3 plan says "no Opus unless a package says
     so"; the owner asked for this round to be perfect, so every C and U package inherited the session's model.

### Image children, background removal and the Gallery (owner, 2026-12-20; providers.md §8.1, capabilities.md §12)

263. **An image child is a conversation: `ask_child`.** `ask_child {agent, text, files (≤ 8 working-copy paths),
     save_as, variants 1–4, wait, timeout_s, remove_background}` sends a live child its next request with reference
     files attached; `spawn_agent` takes the same `files`, `save_as`, `variants`, `wait` and `remove_background`. Cap
     `children.ask.v1`; additive, no `API_LEVEL` bump.
264. **A second `spawn_agent` on the same image model with no new name reuses the live, unfired image child**: it
     becomes that child's next request, not a new child.
265. **Variants are K sequential requests with one combined report; names are predictable and never overwrite.**
     Default `generated/<child>/<NNN>[-vK].<real ext>`; `save_as` gets `<stem>-2` etc. when taken, and the report
     states the real path.
266. **Waiting is the default for image children: 600 s, at most 1800.** The `ask_child` result shows up to 4 saved
     images inline to the parent (ToolRun media) plus one line per file with W×H, alpha yes/no and size.
267. **Reports that answer the parent's own request skip the forward rate cap; a waited report is posted in the
     parent's room without waking it.**
268. **Relays carry "Prompt: …" (≤ 500 characters)** so the owner sees the prompt next to the image.
269. **Tool descriptions and prompts steer image work:** spawn one image agent and send every further request with
     `ask_child`; ask image models for a plain flat light background (not green); never regenerate an image to get
     transparency; cut it out with `remove_background`.
270. **Image-output models get larger input images: 2048 px edge / 4 MP**; every other model keeps 1568 px / 1.15 MP.
271. **`remove_background {input, output (.png), subjects: all|largest|each|"1,3" (default all), crop (default false),
     region {x,y,w,h}}` is its own agent tool.** It may overwrite `output` (the VCS keeps history) but refuses
     `output == input` when the input is not a PNG. Subjects are numbered in reading order (rows, then columns). The
     reply attaches the cut PNG to the chat and gives each subject's box and offset.
272. **The daemon runs the Apple Vision JXA script through `perceive`'s `Runner::run_narrow`, never in the agent
     sandbox**: 100 MP cap, one cutout at a time per daemon, "not available on this Mac" when Vision or `osascript`
     is missing.
273. **`remove_background: true` on `ask_child` / `spawn_agent` keeps the raw as `<stem>-raw.<ext>` and writes the
     cut as `<stem>.png`.**
274. **The Gallery is a project-scoped dock widget, kind `gallery`.** A live grid newest first, tab "Gallery · N new",
     a viewer with checkerboard / black / white backdrop, a transparent / opaque badge, the prompt caption, arrows and
     A / R keys. Reject (with an optional note) goes at once to the owning agent with the image attached; approvals
     collect and go as one message with the next reject or "Send N approvals". Verdicts are session-only. Chat
     previews and the lightbox get a checkerboard behind images, and consecutive images of one message lay out as a
     wrapped grid.
275. **When the owner merges into an agent's branch, the agent's working copy follows at once and the agent gets a
     one-line notice of what arrived.** (Before, it followed only at the agent's next VCS operation.)

### Image children and the Gallery (taken without the owner, 2026-12-20)

276. **Reports to requests the parent did not wait for have their own cap: 10 wakes per child and parent in 10
     minutes.** 267 exempts them from the forward cap; without any limit a parent and child could wake each other
     forever. Past the cap the report is still posted, saying it was not passed on. Waited reports are never counted.
277. **A worker's finish answers a waited request only if it is the finish of that request**, matched by the request
     message id recorded when the summary is posted (the watcher runs after the actor cleared its input). A request
     that reaches a worker mid-turn and is answered by that turn's finish is not seen by the wait; the summary still
     wakes the parent as a message.
278. **Turning an image child off or stopping it mid-request gives up the rest of that request and the queue behind
     it, and the child stays off**; a model error fails only that version. The request ledger is in memory: a restart
     ends pending waits.
279. **Only a person's direct `Merge` makes the working copy follow at once.** A merge finished through `FinishMerge`
     still follows at the agent's next VCS step and sends no notice. An idle agent told of a merge takes a turn on it
     (there is no way to deliver without waking), as with the abandoned-commit notice.
     (433: an agent's own merges move its working copy at once.)
280. **Verdicts are sent with `QueueMode::ByAgent` to the owner `media_owner` picks**, so they start with "@agent".
     The owner is the agent of the room the image was relayed into, else the image child's parent, else the room's
     agent. Images people post (reference sheets) appear in the feed too.
281. **Background-removal output may be up to 200 MB in all and take 180 s**; past that the agent is told to crop,
     give a region, pick fewer subjects or shrink the image. A PNG with an alpha channel or `tRNS` counts as
     transparent in reports even if every pixel is opaque (the daemon has no PNG decoder); the UI measures the real
     share.

### Autonomy: goals, nudges, English schedules, blocked commands, approval timeouts (taken without the owner, 2026-12-20; docs/specs/autonomy.md §7)

282. **Times in English live in a new leaf crate, `mlc-when`** (hron, interim and jiff only), re-exported by
     mlc-protocol as `when`. Slash parsing in the protocol needs it, and the three libraries stay behind one API.
283. **`CronExpr` stays the only evaluator for repeating timetables.** hron only parses and describes, because its next
     time is in UTC. The daylight-saving-safe next-fire code moved from sub-zero to `CronExpr::next_fire_with`.
284. **Every time means the Mac's local zone.** An explicit `in <zone>` is refused, and one-shots are stored as
     instants.
285. **A raw cron string is never shown to a person.** The only exceptions are `mlc schedule ls --cron` and a tooltip.
286. **Times of day are shown in the 12-hour form ("9:30 am").**
287. **Schedules gain one-time runs** (`once_at_ms`, caps `schedule.once.v1`), which are removed after they run.
     Existing `schedules.toml` files need no migration.
288. **Watches and nudges run in mlcd, never in sub-zero.** They are stored as settings keys `watch.<id>`, with no new
     table.
289. **A goal nudge comes from a daemon template, posted as @chordinator, at once and without tokens.** The coordinator
     LLM is woken only after 3 nudges without progress, or when asked.
290. **Coordinator goal and nudge tools need no owner approval.** They only send messages and have a 5-minute floor.
291. **`finish_task` never ends a goal.** Only `goal_done{evidence}`, the owner, `until`, or a pause does.
292. **Storm limits:** a 1 min cooldown (5 min for watches the coordinator made), 20 nudges an hour per agent, the
     coordinator told after 3 nudges without progress, and a pause after 6.
293. **An agent waiting on the owner gets at most one "keep working on other parts" nudge per card**, and never a
     retry prompt.
294. **The slash table (DECISIONS 209) is unfrozen for `goal`, `goals`, `nudge` and `nudges`.** `/schedule add` takes
     English without quotes.
295. **The default blocked list moves to `mlc_protocol::locks`**, one table shared by policy and skills, each entry
     with a replacement line.
296. **Critical defaults (deleting, killing, admin, disks/boot, persistence, security) can't be unblocked**, and
     `unlock = true` on them is now ignored. Only their replacement text can change.
297. **The agent's deny line is folded into `PolicyDecision::Deny{reason}`**, with no new wire field. The delete_file
     sentence is no longer added to every deny.
298. **"Nudge" now means the autonomy feature.** The guard's after-call advice is called "tool hint" in docs; the code
     names are unchanged.
299. **The approval timeout is off by default.** The suggested value is 30 minutes and the minimum is 5. Turning it on
     measures pending prompts from that moment.
300. **The recommended option for an asked command is Allow once.** Strict, outside-the-workspace, network and
     unknown-tool prompts recommend Deny. Plans recommend Approve unless the agent sets `if_no_answer: "reject"`.
301. **Skill grants and merge prompts are never decided by timeout.**
302. **A tool call still waiting after 2 minutes returns HELD to the agent**, so it keeps working. A later allow sends
     "run it now" and a one-use ticket valid for 1 hour.
303. **Plans can be pre-approved per agent (`ask|next|always`).** Pre-approved plans are still posted as cards.
304. **Out of credit or failed agents are never nudged.** Their goals pause and resume when the hold lifts.
305. **Setting a goal turns an offline agent on.**

### Autonomy: the coordinator runs the swarm (owner, 2026-12-20; docs/specs/autonomy.md §8)

306. **More agent events: `agent_online`, `agent_offline` and `agent_finished`** (a `finish_task` post; `agent_idle
     {finished}` stays).
307. **The coordinator subscribes itself** with `watch_add{agent, on, note?}` / `watch_rm{id}` (`WatchDo::TellCoordinator`,
     the 5-minute floor and caps apply), and is subscribed automatically to `agent_finished`, `agent_failed`,
     `agent_out_of_credit` and `agent_waiting_approval{10 min}` of an agent it hands work to (`assign_task`, its own
     `spawn_agent`, `goal_set`) until that task or goal ends.
308. **Events for the coordinator within 20 s are merged into one digest message** ("Since 1:40 pm: …; …"), built from
     templates, so a busy swarm costs one turn per burst.
309. **A new @chordinator on the `claude` CLI uses `haiku` when no model is chosen**; other providers keep their default.
     Its prompt is rewritten for the digest loop, with the owner's fallback rule (a worker out of credit or failed
     twice: `goal_set` on the named fallback agent with "merge <branch> first").
310. **Every worker preset gets a short "Parallel work" block**: independent requests go out together (unwaited
     `ask_child`, several helpers), and on a rate limit it waits and retries one at a time.
311. **New setting `helpers.image_maker` = `auto` | `{provider, model}` | `off`**, checked like `helpers.vision` (must make
     images), picked in Settings → Models next to the vision helper.

### Autonomy build (taken without the owner, 2026-12-20)

312. **`AgentEnv::submit_plan_with(ctx, plan, if_no_answer)` carries a plan's `if_no_answer`** instead of a new
     `PlanInput` field, so struct literals in UI and CLI tests keep compiling.
313. **Owner-facing goal notices ("paused", "stopped", "capped", "time ran out") are System messages in the agent's
     room**; the approvals inbox shows a paused goal as a notice with "Resume goal", derived from the watch's state.
314. **Nudge messages carry no marker**; the UI recognises them by the daemon's templates.
315. **Resuming a paused one-time schedule whose time has passed runs it at once, marked catch-up.**
316. **The Wait for me memory is in-process only**: after an mlcd restart a later timeout setting change gives that
     prompt a deadline again.
317. **The agent inspector has an Autonomy block**: goal and nudge chips in English, the agent's other watches, and
     "Plans from this agent: Ask me / Approve the next one / Always approve".

### Gemini without API keys: the Google sign-in (owner, 2026-12-20; docs/specs/gemini.md Part 1)

318. **The sign-in provider is `Hosted("google-cloud")`, shown "Google Cloud (signed in)"**; no new `ProviderId`
     variant, so the wire stays compatible (G1). Its catalog row carries the new optional `credentials: "google_adc"`.
319. **Its reach is the existing `Reach::Subscription`** ("a sign-in"), so old UIs keep parsing it (G2).
320. **The ADC file is found by `AdcSource::resolve` only**: `MLC_GOOGLE_ADC`, then (not in a test sandbox)
     `GOOGLE_APPLICATION_CREDENTIALS` from the environment or the shell files, then the gcloud well-known file under
     the shell home (G3).
321. **v1 reads `authorized_user` files only**; service-account, external and impersonated files are refused with a
     sentence that says how to sign in (G4).
322. **Tokens live in memory only**; Malachite never writes or copies the ADC file and never logs or returns a secret
     from it (G5).
323. **The token URL can be overridden (`MLC_GOOGLE_TOKEN_URL`) only under `MLC_HOME`**, and only to https or
     loopback http, for tests (G6).
324. **One `GeminiChat` serves the key rows and the sign-in**; only the URL, headers and error wording differ (G7).
325. **Location defaults to `global`**, with one regional fallback (`us-central1`, setting `fallback_location`) for a
     model `global` does not serve, remembered for an hour; a region the person chose is never swapped (G8).
326. **Gemini 429s are retried up to 3 times within 45 s before the first byte**, on all three Google rows, honouring
     Google's delay; anything longer goes to the agent loop's existing rate-limit handling (G9).
327. **The model list is Vertex's `v1beta1` publisher list, filtered to `gemini-*` generateContent models**, with the
     curated `VERTEX_MODELS` when it can't be read; a signed-in provider never shows an empty list (G10).
328. **Google models prefer the signed-in provider, then the key rows, then OpenRouter**, for helpers and the image
     maker (G11).

### Gemini without API keys: ADK agents (owner, 2026-12-20; docs/specs/gemini.md Part 2)

329. **ADK v1 is Malachite's own ADK app**: one `LlmAgent` on a Gemini model of `google-cloud`, Malachite's tools only,
     no native ADK tools, no code executor, no sub-agents, no Live (G12).
330. **Transport is ADK's `/run_sse` event format over the runner's stdin/stdout**; no TCP `adk api_server` (it has no
     authentication) and no A2A (it hides tool steps) (G13).
331. **The ADK process runs in the same `sandbox-exec` profile as `claude`**, built by the daemon; the agent's ADK state
     dir is writable and the ADC file is the only readable secret (G14).
332. **The ADK child gets the ADC path and the Google project variables, never an API key variable**; `GEMINI_API_KEY`
     and `GOOGLE_API_KEY` are removed (G15).
333. **ADK is installed by the person with `mlc adk install`** into `<data>/adk/venv`, at a pinned version (2.11.0),
     with uv, as a Bounded tagged process; agents are refused (G16).
334. **Tools reach ADK through the existing `mlc mcp` bridge**, with `authorize` filtered out, so `mlc-policy` decides
     every command and write as for any agent (G17).
335. **The instruction is a callable**, so Malachite prompts with braces are not templated by ADK (G18).
336. **New caps strings `google-signin.v1` and `adk-agents.v1`**; no `API_LEVEL` bump (G19).
337. **`mlc-adk` depends only on `mlc-protocol` and `mlc-llm`**; the daemon passes it the sandbox wrapper, the ADC
     path, project, location and model list (G20).
338. **No Malachite-run Google login in v1**; the provider page shows `agents-cli login -i` with a copy button (G21).
339. **The runner's session store is SQLite in the data dir**, so an idle stop resumes the conversation (G22).
340. **The Express (`google-vertex`) and AI Studio rows stay**; nothing migrates automatically (G23).
341. **Bring-your-own ADK projects and A2A wait for an owner decision**, because their own tools would bypass
     `mlc-policy` (G24).

### Gemini build (taken without the owner, 2026-12-20)

342. **"A test sandbox" for the ADC lookup means `MLC_HOME` set to something other than the real data dir, with no
     `MLC_SHELL_HOME`** (the rule of DECISIONS 202), not "`MLC_HOME` set": the LaunchAgent sets `MLC_HOME` to the real
     data dir, and the literal rule would have signed the real mlcd out.
343. **The ADK session store is `SqliteSessionService` (aiosqlite only) at `<data>/adk/agents/<agent id>/`**, not
     `DatabaseSessionService` under the agent dir (it needs SQLAlchemy); the directory is removed when the agent is
     deleted. The system prompt reaches the runner as a file (`MLC_ADK_INSTRUCTION`), not an environment variable.
344. **`mlc adk install` keeps its own install plan and copy of the pin** (mlc-cli does not depend on mlc-adk); a test
     with mlc-adk as a dev-dependency fails if the two ever differ.
345. **`project`, `location` and `fallback_location` are written with `SetSetting`** (`providers.google-cloud.<key>`)
     and `base_url` with `SetProviderConfig`; `SetProviderConfig` was not widened. The old `google-cloud` alias of the
     `google-vertex` row was dropped so the name means the sign-in row.
346. **mlcd provides `google-signin.v1` and `adk-agents.v1`; neither the GUI nor the CLI requires them** (both read the
     rows when the daemon sends them), so an older mlcd shows no "too old" banner for them. A spawned child on
     `hosted:google-adk` is allowed when the sign-in and the runtime are both there, not by a key check.

### Gemini and autonomy open items (taken without the owner, 2026-12-20)

347. **Turning the Vertex AI API on is an owner-only RPC**, `Request::EnableProviderApi { provider }` →
     `Response::ApiEnabled(keys::ApiEnable)`, caps `google-enable-api.v1` (additive). mlcd uses the owner's own
     sign-in (Service Usage `:enable` with `x-goog-user-project`, then the operation every 3 s for up to 2 minutes)
     and answers one of done / already on / permission denied (Service Usage Admin role) / billing needed (link) / not
     signed in / still working / failed in plain words (gemini.md §17).
348. **It is not a tool, and nothing sends it on its own**: `mlc providers enable-api` asks first unless `--yes` and
     refuses (exit 2) when `MLC_AGENT_ID` is set; the UI sends it only on the "Turn it on" click. The daemon cannot
     tell an agent's connection from the owner's, so `mlc-policy` also denies `mlc providers enable-api` and
     `mlc adk install` for agents in every mode with an Instead line.
349. **The UI finds the case from the error text** (`keys::disabled_api_in` reads the console link of the "is off in
     project" sentence) instead of a new error field, so older checks and stored messages work too.
350. **`MLC_GOOGLE_SERVICE_USAGE_URL` is honoured only under `MLC_HOME`**, https or loopback http, like the token URL.
351. **Per-kind prompt timeouts in Settings → Permissions** write `approvals.timeout.{command,plan,question}`: empty =
     follow the general timeout ("default"), "never" = wait forever ("none"), else a duration. The inbox and the chat
     chips share one helper (`DeadlineChip::lead`); the inbox's own `deadline_text` is gone.
352. **`DaemonOptions::inproc_subzero`** (default: `MLC_SUBZERO=inproc` under `MLC_HOME`) decides whether the UI
     skips the sub-zero check, so the "refuses without sub-zero" test no longer depends on the environment.
353. **The ADK runner's Gemini model retries 429 and 503** with google-genai `HttpRetryOptions` (4 attempts, 2 s
     doubling to 20 s), passed as `Gemini(model=…, retry_options=…)` (ADK 2.11.0 has the field); a 429 that is left
     ends the turn with "Google is rate-limiting this project (429); it will retry on the next message", in the
     runner and again in the stream mapper for older runners.
354. **`gemini-nano-banana-3` is in the Vertex fallback model list** (checked live 2026-12-20).
355. **Tests for G-items that had none**: a `hosted:google-adk` child is judged by the sign-in and the runtime (spawn
     and capabilities, no key), and the 5-minute sign-in watcher registers, drops and announces the row (run with a
     40 ms interval and a dead-port token URL).
356. **A rate limit that outlasts the retries pauses, it does not fail** (2026-12-20). ADK: the backend keeps the
     turn and sends the runner a continue line after 1, 2, then 4 minutes (`RATE_WAITS`), an interrupt during a wait
     ends it at once. Chat agents: `rate_pause` turns the exhausted 429 into an agent hold ("Paused: X's rate limit.
     Resumes at …", 1, 2, then 4 minutes in a row, reset by a finished turn); the daemon's hold timer continues it.
357. **Agents a restart cut off mid-turn are told to continue** (`resume.rs`): the stop notes busy agents in
     `restart.cut_short`, a crash counts authors of messages left streaming; once restored each gets one system line.
358. **Provider refusals read as one plain line**: OpenRouter's privacy/ZDR 404, its closed-weight account
     restriction, and a gateway's free-tier or card-check refusal (Vercel). After OpenRouter refuses closed-weight
     models, `openrouter.closed_weight_refused` makes automatic helper picks skip its Anthropic/Google/OpenAI models.
359. **A failure-paused goal resumes however the agent comes back online** (a `failed` flag on the watch track):
     turning a failed agent back on passes Error → Offline → Idle, which the old Error → online check missed, so the
     goal stayed paused for good. A refused turn already fails the agent (chat and external loops alike).
360. **OpenAI-compatible gateways give real model facts**: Vercel's `modalities`/`tags`/`pricing` and Requesty's
     `supports_*`/flat prices fill names, context, vision, tools, reasoning, prices and image output; non-chat
     entries are dropped. An image writer is asked for one whole (non-streamed) answer with `modalities`, and its
     `message.images` become media (Requesty returns images only outside a stream). Vercel and Requesty are
     configured as `custom:vercel` and `custom:requesty` with keys from the owner's shell (`api_key_env`).
361. **A transient provider failure pauses and continues like a rate limit** (a dropped connection, a stream that
     stopped, 500/502/503/504/520-524/529): "Paused: the provider broke off (…). Resumes at …", 1, 2, then 4 minutes,
     then the turn fails as before. Refusals (401/402/403/404) and other errors still fail at once.

### Scrolling, resizing and the widget header (branch feat/scroll-resize-widgets, taken without the owner, 2026-12-21)

362. **One wheel event moves one scroll container** (docs/specs/scroll.md). GPUI moves every scroller under the pointer.
     `ScrollGuard` wraps a container without a layout node, measures whether the event moved it and stops the event
     there; a container that cannot move passes it outward. Nothing in `gpui/` is patched. Raw `overflow_*_scroll` and
     bare lists are banned by a source scan, one test per UI crate (`// scroll-lint: allow(<reason>)` for exceptions).
363. **The container that takes a gesture keeps it**, at its limit too, until 180 ms of silence (`LATCH_GAP`), a new
     touch, or a pointer that left it or moved more than 4 px (`POINTER_SLACK`) onto another one. A box that only slides
     under a resting pointer is put back. Both numbers are reasoned, not tried on a real trackpad: tune them first.
364. **A gesture has one axis for the whole window**, that of its recent travel and not of its first event: a flick down
     that starts one pixel sideways was swallowed by the dock or a code block. Lists take vertical input only, so a
     sideways swipe over one pans the dock; tab strips and shelves opt into the vertical wheel with `wheel_pans()`.
365. **`scroll_y(id)` and its siblings are methods of `Div`** and take the id: on a `Stateful<Div>` an earlier
     `track_scroll` would be dropped without a sign.
366. **Scroll arbitration is the leaf crate `mlc-ui-scroll`** (gpui only), re-exported by the kit: the dock owns the
     outermost scroller, may not depend on the kit, and must share one latch with the widgets.
367. **A `gpui::list` is put back like any other container**, through `ListState::set_offset_from_scrollbar`: the
     transcript no longer moves along with the dock or loses its hold on the end from the jitter of a sideways swipe. The
     guard does it now; the chat's `scroll_list` and the agents list's own probe came first and may shrink to
     `guard_scroll`.
368. **Layout that depends on size is built in a container query** (`mlc_ui_kit::layout::responsive`), never measured
     after layout and applied with a notify, which drew one frame of every resize with the old layout (process cells up
     to 278 px outside their row). Done in Processes, sidebar, chat, inspectors and gallery.
369. **Every pane has a vertical budget**: the main content has a floor, the other sections shrink and scroll, sections
     clip. Processes: the meter goes below 300 px, Needs you gets 32 px to 50 %, the table keeps its header and two rows
     (one below 170 px); the time column goes last. Chat: the composer never leaves the pane. Gallery: the image keeps
     120 px, or 40 % of a low pane.
370. **Popups are modal over what they dim** (dock launcher, view switcher and header editor, nav menus, the chat's
     prompt library, delivery panel and model picker): the wheel does not reach what is behind, and the click that closes
     one does nothing else, so choosing another row takes two clicks. The composer's suggestions stay passive.
371. **A divider takes presses, not the wheel**: the wheel over its 12 px grab area goes to what is under it.
372. **The widget header is one global preference**, `ui.pane_header` (order and visibility of each button, read
     leniently), edited in the dock (tab menu → "Customize header…") or in Settings > Layout with the same preview. It
     is loaded on open and on reconnect; a choice made in this run wins. Closing never depends on the close button.
373. **Fullscreen has its own button**, always drawn as the exit while a pane fills the dock; double-clicking the header
     to fill the dock is an option, off by default. No Escape binding (terminals and editors need the key).
374. **The header decides what fits in prepaint**, at its real width (`HeaderRow`, pure `plan()`). First to go: the four
     arrows together, widget tools, grip, open-view caret, fullscreen; never close or the title (56 px).
375. **A secondary click on a header opens the view's tab menu**, not the Workspace menu; Shift+F10 or the Menu key on a
     focused tab does the same.
376. **KDL widgets keep their scroll position when their data changes** (element ids come from the node's place in the
     file, not a counter), and a box with `height` and `scroll=#true` keeps its height in a long widget.
377. **Places are kept and wide content can be reached**: Daemons and Needs you hold their scroll handles in the widget, so
     fullscreen does not reset them; a wide CSV preview pans to its last column and an image at 100 % to its edges.
378. **Layout tests share helpers** (`mlc_ui_kit::sweep`, `test_scene`, feature `test-support`): they check the first frame
     after a resize as well as the settled one. Everything here was checked headless only.
379. **An image model draws the current request, not an old one** (2026-12-21). An answer that was only a file left no
     turn, so the model saw the old request as unanswered and carried it out with the new reference. Now every answer
     that made files ends with a line saying so, live and reloaded; and a model that makes images and is known to have
     no tools gets a request with its own images alone (the transcript keeps the rest; no compaction on such a turn).
     Without images of its own, earlier requests that got no answer (failed, stopped) are sent to it marked as closed.
     Two gaps of this were closed the same day. (a) **A request that was not finished brings its own files again** when it
     goes on, whatever interrupted it (rate limit, usage hold, cap, dropped connection, stop, failure, restart), for
     every chat model; to an image model it goes alone with what was said to go on. What was asked and whether it was
     finished is stored per agent, not guessed from the room, so a crash or a request from another room loses nothing.
     (b) **"Make it bluer" has its picture:** an image model without tools gets the newest picture it made, named, with a
     request that brings none (all of them after variants; the person's reference when that is newer). For an agent that
     asks it is the newest one made for that agent: it does not see what others asked in between. An image child paused
     at a limit keeps its request open, so `ask_child` reports the picture once instead of a failure and then a stray.

### Pragma's engine for big swarms (docs/specs/pragma-engine.md, taken without the owner, 2026-12-21 and 22)

380. **The whole result is reviewed by default**, 3 looks at most, on the highest effort: the owner asked for the best
     result, not the cheapest. `agents.pragma.review_rounds` turns the looks down or off.
381. **A workflow pauses at $50 of real money** unless the owner sets another limit (`agents.pragma.budget_usd`). A
     subscription never triggers it.
382. **40 agents at once is the default, as a ceiling.** This Mac's memory and disk and the provider's answers decide how
     many really run, and the card says why it is fewer.
383. **A failed task asks the orchestrator** instead of ending the swarm, and a question never runs out: two reminders, then
     the owner. A workflow started from a file still stops everything unless it says otherwise.
384. **A conflict goes to the worker that comes second**, on its own branch, not to the orchestrator. Only what two rounds
     did not settle goes up, one merge at a time.
385. **`finish_task` carries findings and answers as data** and refuses a report without evidence. Agents that look never
     give a verdict; who did the work claims, the next fresh agent rules.
386. **Agents of a workflow are outside `agents.max_online`**: that limit is about the owner's own agents. They turn nobody
     off and are turned off only by their workflow; all workflows together run 64 at most.

Taken while the parts were put together:

387. **What the owner always allows the orchestrator, its workers may too** (approvals of scope Agent are copied when a
     worker gets its task), so he is not asked once for each of forty.
388. **Heavy commands of workflow agents take turns, nobody else's do.** Claude Code runs its commands itself, so it waits in
     its permission request, and its slot comes back when it leaves the tool or after a time limit.
389. **sub-zero ends no process for an agent's share while the tree is under 85 % of its budget.** Above a share of the cores
     a process only gets a lower priority: a build in a swarm is not killed while the Mac has room.
390. **The owner's number for one workflow wins** over its plan and over the setting. Uncommitted edits of the orchestrator
     refuse its own changes that start agents, but not a decision of the owner, who may not know of them.
391. **Unread workers stay folded** under their orchestrator unless the owner has opened them before: every message of a
     worker is unread, so nothing would fold. The open room and one that asks for something stay visible.
392. **While mlcd stops, nothing is concluded** and no agent is written down as off, so the next mlcd finds the swarm as it
     was. The lock of the data dir is released explicitly, because a process being started holds a copy of it.
393. **The workflow tools are offered only to agents on Pragma.** Every other agent's tool list stays as it was.
394. **Programs run through `run_code`, not through the shell** (2026-12-22). Of 273 approvals the owner had to answer,
     215 were scripts: `"$PY" x.py` (the policy cannot read a program in a variable), `cd "$DIR" && …`, inline code and
     here-docs. The policy stays as strict as it was; agents get a tool whose command it can read. `run_code` saves the
     program in `.scratch/code/` (ignores itself, emptied with the task's other dirs), runs it with the interpreter
     written out, through the same policy and sandbox as `bash`, and is offered to chat agents and, over MCP, to Claude
     Code. When the policy does ask (read-only mode), the card shows the program. The chat calls it "Code". The prompt
     ceilings of 236 rise by 150 tokens for the rule. Numbers 380 to 393 belong to the workflow engine's branch.
395. **"on" is never sent as a level** (2026-12-22). A custom endpoint with `send_reasoning_effort` got
     `reasoning_effort: "on"` for a model that thinks but has no levels; Requesty refuses the whole request (400), so
     an image agent failed before it saw any picture. Now such a request carries no level.
396. **The policy reads variables whose value is certain, and approvals name what they cover** (2026-12-22). The owner's
     database held 384 approvals, nearly all for one exact text: agents write `PY="…/python"` and then `"$PY" x.py 1 2`,
     which was "a program nobody knows", asked again for every argument. Now `$NAME` is read as its value when the name
     is assigned once in the text, mentioned nowhere else, sure to have run before (not in a branch, a subshell or the
     background) and nothing changes variables unseen (`eval`, `source`, `read "$x"`, …); else the text is judged as
     before (`mlc-policy/src/vars.rs`). The locks see through it as well: `X=rm; $X f` is denied, no longer asked.
     Replaying the 6,983 commands the owner's agents had run: 542 questions became 219 (of 355 real ones, 251 less), no
     allowed command asks, and one read of Malachite's own database is now refused.
     Two faults of "Always" went with it. A long text was stored as its first 200 characters: that approval, and the
     joining of equal requests on one card, covered any other text with the same beginning, and a text with ` && ` in it
     was never found again. Long texts now carry a hash of the whole (`signature::exact`); cut-off approvals stored
     before no longer match anything. And flags that change nothing about the question (`curl -s`/`-L`/`-o`, all of
     ffmpeg, ffprobe, sips) are left out of the signature; those that do (`curl -d`, `-T`, `-k`) stay. Older approvals
     are read the same way.
397. **Core rule for every agent: no hacky solutions** (2026-12-22, the owner's words: "add a core rule: no hacky
     solutions, all presets shall follow"). One block, `@@core` in `mlc-agent/prompts/method.md`, stands right after the
     identity in Basic, Moderate and High, for chat agents and Claude Code alike. It names what counts as a hack, so a
     model can check itself, and what to do instead: say that the clean way is bigger or impossible, and ask. The
     prompt ceilings of 236 rise by 140 tokens for it.
398. **The limit of agents at once holds for whatever wakes them** (2026-12-22, the owner's ruling). After a pause, a usage
     limit, an outage or a restart of mlcd, whoever was stopped in the middle of its work waits for a place
     (`TaskStatus::queued`, "Waiting" in the card) with its conversation kept, and `workflow/run.rs::start` alone gives
     places out. When the owner lowers the limit, running turns are not cut: agents finish their turn, then those above
     the limit wait. His answers to cards of agents that wait are handed over with their place. Only a message to one is
     answered at once, because a person who writes should not wait an hour for "yes": it is told to answer and to leave
     its task until it has a place, and that turn counts. It can go over the limit by the agents he writes to.
399. **An orchestrator's "always allow" is looked up for its agents, not copied** (2026-12-22). The copies were in memory
     only: gone after a restart, and still there when the owner took the approval back. `Policy::act_for` says for whom
     an agent works. Turning an agent off no longer makes the policy forget what the owner always allows it: a restart
     brought that back anyway.
400. **A budget that cannot count says so, it does not stop the work** (2026-12-22). A model on an API key without a known
     price adds nothing to what a workflow cost, so the promised pause at $50 never came. Pausing it at once, or guessing a
     price, would punish models that are free or cheap. The terms name it before Pragma is turned on, and the running
     workflow has a note.
401. **An agent that comes online gets everything it is owed as one input** (2026-12-22). Answers and notices went in one by
     one: its turn began on the first and knew nothing of the rest, which came in later turns.
402. **An uncertain place is no question, an uncertain program is** (2026-12-22, ruling of the owner's coordinator for
     full-auto and workspace-write). The sandbox bounds writes by the real path, so a `cd` or path the policy cannot
     resolve, a link to a working copy of the same project and running in one pass while it encloses the command;
     without a sandbox and in read-only mode they are judged as before. Programs whose name is certain and only the
     folder unknown (`"$M/bin/python"`, `"$(command -v node)"`) are judged by the name, and so are the locks, in any
     letter case. Code that is unknown (`python3 -c "$X"`) is an uncertain program. Files that Claude Code's sandbox has
     to leave readable (`~/.zshrc`, `~/.claude*`, the keychains) stay a question in an uncertain place. Replaying the
     6,983 commands with 403 and 404: 219 questions became 105 (of the 366 once asked, 104 became 37), none is new, and
     read-only mode asks as often as before (3,994).
403. **Here-docs are read by the shell's rule, before the grammar** (2026-12-22). tree-sitter-bash ended the body of
     `<<'E'` at any line that begins with `E`, so in a Python script with `EPS = 1` the next `dd = 2` was the disk tool
     and refused. `mlc-policy/src/heredoc.rs` cuts the bodies out first; what a shell reads is still judged as commands,
     by what bash or zsh would run. The grammar also joined lines (`ls`, then `\rm x`; `a | b | c`, then `rm x 2>f`) and
     did not see the program on the second one: they are parted now.
404. **Converting files of the workspace is no question** (2026-12-22). `python convert.py` ran and `sips`, `ffmpeg`,
     `djpeg`, `cwebp` and `afconvert` doing the same in the same sandbox asked (40 commands in four days). They are dev
     tools now and what they write is checked as what `cp` writes is. A question in workspace-write as before: ImageMagick
     (its files can be programs), `sips --js`, camera, microphone and speakers, a network address, `-f tee` and a format
     that is unknown. Read-only mode knows none of them, as before. The denied forms stay denied.
405. **A turn is as long as its work** (2026-12-22). Chat agents stopped after 64 steps in the middle of their work and
     waited to be told to go on. 64 (Moderate 32) is now where a turn makes way for a message that waits; with none it
     goes on to 512 (256), under the same spending limits, loop guards and compaction. And they may look at any number
     of pictures in it: older ones make room, instead of the ninth going to a helper that was busy 118 times.
406. **An agent stops what it started** (2026-12-22). `kill` stays locked: it reaches every process of the owner. But a
     preview server left running stayed for hours and agents asked the owner to end it. `stop_process` lists and ends
     the agent's own programs through sub-zero, which knows whose a process is; never the loop the agent runs in, never
     another agent's. The refusal of `kill` names it.
407. **A request that was reported as not done is not done later, and a paused one keeps those behind it** (2026-12-22).
     A request to an image agent that is given up (turned off, let go, stopped, its pause cancelled, its message deleted,
     its conversation cleared) is taken back from the hold and from what the agent was asked, also when it was half done:
     nothing is drawn and paid for after its parent was told, and its words and files do not go along with the next one.
     The agent asks before each turn (`request_withdrawn`), so it does not matter whether it runs. What others asked stays. Whether
     an agent was turned off is decided once whoever stopped it is done, so a changed setting gives nothing up. A request
     that a hold refused waits behind the one the hold stopped and is done at the resume; after Cancel neither is.
     Requests cut together are done one after the other, each with a message of its own, so that a second one sees what
     became of the first, whoever asked gets only what was made for it, and a failure of one takes no other with it.
408. **A message brings a failed agent back** (2026-12-22, owner's ruling). An agent in error refused everything but
     `/agent on`, so messages to it were lost. Now a message from a person, or from an agent that may write to it, is
     delivered whatever runs the agent, and its next turn is the retry; without an actor (mlcd restarted) one is started.
     If that fails the room says why and the message is kept. Mentions, routing, hand-offs, plans, schedules and watches
     share the rule (`Core::can_take`). An agent that is off stays off.
409. **Agents send each other files with `send_files`** (2026-12-22, owner's ruling: "like airdropping things to
     themselves"). Any file or folder, to any agent of the project, copied into the receiver's inbox without a commit or
     a merge. A folder is not refused for one bad entry: links to the outside and credentials are left out and named. The
     chat line shows the files in Finder and never opens one, because an agent chose them. A model that cannot open
     paths gets the files with the message.
410. **An image agent with an open request keeps its place** (2026-12-22). The online cap turned off a child that waited
     for a usage limit, and its request was reported as not done. It now counts as busy. If every place is taken by such
     agents, turning on one more is refused, as with busy ones: the cap is never exceeded.
411. **Disk space is counted by what becomes free** (2026-12-22). `du` said 48.7 GB for the owner's data folder, but working
     copies share their blocks since December 17: really about 36.5 GB, and stopped agents' copies next to nothing. So
     every number answers "how much is free when this is gone": each block once, at the smallest place that holds
     everybody who shares it. What a file outside shares is not counted and said separately. A Time Machine snapshot on
     the disk holds blocks like a file outside does; that was not tried (this Mac has none).
412. **What changed is asked of macOS (FSEvents)**, whose record also covers the time mlcd did not run. An own watcher would
     have to run all the time for a page that is opened rarely. The index is on disk between looks, not in memory.
     With 400,000 files (debug build): first look 28 to 49 s, later ones under a second; meanwhile reading a room takes as
     long as before, 1 in 100 commits up to 0.15 s.
413. **Only folders that can surely be made again are cleaned.** `dist`, `out`, `build` without the tool's project file, a
     Python environment nobody wrote a list for and `.scratch` count as what they are, are named, and stay: about 26 GB of
     the owner's folder are scratch images that exist nowhere else. A person decides about those (Show in Finder).
     The name alone is not enough: a folder in which the project ignores not everything stays too, also `target` in a
     project without a `.gitignore`, because a file nobody committed or ignored is somebody's work. Of the tools' own
     folders only the caches go; programs installed with `cargo install` or `go install`, and browsers, stay.
414. **No sharing of `node_modules` and Python environments by Malachite.** pnpm and uv already clone from their caches;
     npm and pip write into what they installed, and a folder taken from another agent would carry its state. What goes
     further is a shared cache per tool, not a shared result.
415. **A cleaning is one list and one yes**, good once and for an hour; agents may look but not clean (CLI and policy).
     Something locked in the Finder stays, and the folder around it whole.
     sub-zero alone keeps removing its old builds of the app, so they are not on the list.
     The Storage page follows Apple's: the bar shows the whole disk to scale, so Malachite's parts are thin when the disk is
     large (never under 3 px). Projects beyond the seventh share one grey, and no color is used twice.
416. **Builds are packed by a store of our own, not by APFS** (2026-12-22, the owner's rulings 16 and 17). Measured on this
     Mac: APFS compression makes a release build 2.7 times smaller and shares nothing; pieces cut by content, kept once and
     compressed with zstd make it 6 times smaller, and a second agent's build of the same project adds a twelfth of its
     size, the same Node packages nothing. So the store does all of it (`mlc-buildstore`, `docs/specs/build-store.md`).
     Compression above level 10 wins nothing. A finished task no longer deletes the agent's target dir (27); agents of a
     workflow still lose theirs, because nobody builds there again.
417. **What deletes a build is only the owner's choice** (2026-12-22). By default builds are packed after an hour and none is
     deleted. "Smallest", an age and a limit delete, never a build in use, never a finished result, never a folder the
     version history has files in. Estimates are called that and may be too high, not too good; what was saved is measured.
     Agents cannot change these settings (`mlc` and the policy refuse).
418. **Languages are data, and nothing is deleted that nobody said how to make again** (2026-12-22, the owner's ruling 18). 55
     files, each with the pages it is from; eleven were tried with the real tools here, the others say "documentation". A folder is
     deleted only when its preset says how it comes back and what that needs is beside it: a Python environment without a list of
     packages, CMake's options without a preset file and Terraform's chosen workspace would be lost. `dist`, `build` and `out` of a
     Node project are finished results and are left alone, though most of them could be built again.
419. **What makes a build is learned from the time of its files, not from its name** (2026-12-22, ruling 19). Every file has to
     have changed while a command ran that does not only fetch or copy. Written again by the same command: packed. Came back
     after it was gone, or in another agent's fresh copy: may be deleted, if the owner chose that. Agents may add presets, but
     not what deletes builds or changes the commands of other agents.
420. **A pack goes only when it is damaged, and a command does not run without the build it needs** (2026-12-22). A restore that
     fails for any other reason (no room, a file that cannot be read) stops the command with that reason: run without the
     build, it would make another in its place and the pack would be dropped for it. A packed folder is judged by the same
     rules as one that is there, so packing never makes something deletable. An `ls` restores what it would show; before, it
     hid the folder, and an agent would have installed the packages again. Nobody but the owner says anything of a folder that
     a preset knows already.
421. **The app does not merge** (2026-12-22, the owner: agents settle merges, the app does not offer them). No merge cards,
     choosers, buttons, badges or "needs you" entries. A merge that waits is one quiet line with the command to copy
     (`mlc merge <branch>`), in its room and on the branch in the changes view, whose diff stays read only. What an agent
     lands is one line in the chat.
422. **A list keeps the row that is read, and an open choice stays open** (2026-12-22). Lists compare their rows by a key and
     hold the row at the top of the view (`mlc_ui_scroll::Edits`); only a list at its very top shows what is new. New
     options no longer close an open `Select`: the cursor and the selection follow their values.
423. **Fullscreen ends when another view is opened or focused** (2026-12-22). The alternative, opening it in the fullscreen
     pane, would change the layout the person comes back to. A view that opens as a tab of that pane anyway stays
     fullscreen. "Close view" closes an open header editor and nothing behind it.
424. **Text that is cut waits for a place that reads the same in two blocks** (2026-12-22). A sentence that would become a
     heading, a quote or a list at the start of a block stays above, and so do words in brackets and quotation marks of any
     kind. In doubt (an apostrophe after an s, a number whose first digit is all there is) it stays above too. The price is
     that a cut sometimes comes a sentence or a list item later. The chat's own parser is the judge
     (`mlc-ui-chat/tests/settle.rs`).
425. **Only what is meant is stored** (2026-12-22): of the effort slider the level the keys rest on, of the Pragma budget not
     what deleting passes. A new model never carries an answer about Pragma: mlcd decides it and tells the room.
426. **What a selection copies** (2026-12-22, ruling 25). What is read, not what is drawn around it: blank lines between
     paragraphs and messages, line breaks between list items and code lines, tabs between table cells, list markers, code
     with its own tabs. Not copied: line numbers, the `+`/`-` of a diff (its copy button gives the patch), names, times,
     headings of tool calls, link addresses. Text cut with an ellipsis cannot be selected.
427. **cmd-C belongs to where the owner was last** (2026-12-22). A click on text does not take the focus from the message
     box, so the focus cannot say which text cmd-C means. A press on text gives cmd-C and cmd-A to it; typing or moving
     in an input takes them back and puts the selection away. "Select all" is the code block, else the message, the file
     of a diff, or the previewed file. A right click on a word selects it, as on the Mac.
428. **One place says which folders are builds** (2026-12-22, ruling of the owner's coordinator). The Storage page had a list
     of names, the build store has presets, and they disagreed: the page promised what the store would never delete. Now the
     presets decide for the page, a cleaning and the store, and a changed preset is asked about everything again. A cleaning
     deletes a build only as the store does, with the checks of both; where they differed the stricter one holds. So
     finished programs in a `target` stay in a cleaning too, their space is not promised, and the files of a stopped agent
     that has some are not put away. A `node_modules` without its `package.json` counts as what its files are.
429. **A changed setting is told, without its value** (2026-12-22). The app read the settings when it connected, so Pragma was
     still offered after spawning was switched off in the terminal. `Event::SettingChanged` names the key, only to clients
     that know the event; whoever shows it asks for it. A value could be private, and two that cross would show the older.
430. **What the system says to an agent waits until it can be heard** (2026-12-22). Four places put such words into the agent's
     mailbox themselves: an agent that was off never heard that the owner took its work back, and one whose workflow was
     paused began a turn on a merge into its branch, beyond the limit. All go through `plans::tell_agent` now, which keeps
     them.
431. **A landing says that the owner's folder is as it was** (2026-12-22, ruling of the owner's coordinator). `main` in Malachite
     is not the project folder. Bringing it there stays a step of the owner (`mlc vcs export`); the line in the room, what
     the agent is told and its prompt say so, so that nobody reports "it is in your project".

### Agents merge themselves (2026-12-22; the owner's rulings, how they were built)

432. **Agents settle merges themselves.** `ask_about_conflict` is gone; a question in an old record stays readable. Until
     now an agent had no way to bring in another branch: `mlc vcs merge` in `bash` stopped at an approval and could not
     reach the daemon from the sandbox. `merge_branch` does it, in every mode, because only the agent's own branch and
     copy change. Files are settled conflict by conflict, so nobody writes a whole file again to combine two lines.
433. **Conflicts of a landing are settled on the agent's branch, never on `main`.** `main` is brought in first, and it only
     moves to a state that stood in a working copy: after files to decide, or files combined line by line, the tool stops
     once for the agent's check. Read-only agents and agents of a workflow do not land. A landing card that nobody
     answers is not a yes.
434. **`mlc vcs undo --change <id>` instead of a `backout` command.** The line in the room names the landing, so the command
     is right also after others landed. It is always a new change that reverses the old one: a branch that stepped back got
     the work again with the agent's next landing. The agent whose work it was is told. When later work changed the same
     lines it says which files, and moves nothing.
435. **A merge a person starts wakes no agent.** `SettleMerge` leaves it to one: the merge is turned round into that agent's
     branch with the person's decisions kept, and the agent may land that merge once without a card. The order names the
     merge, and ends when its work is on the target, whoever put it there, or when it is given up or taken back. A merge in
     which the person has chosen something is theirs: the agent's landing is refused until it is over, and its other merges
     leave it alone.
436. **`mlc merge` keeps every choice in mlcd at once.** Half a file is a draft in the merge record, not a file of the tool's,
     so quitting, a closed window or a moved target lose nothing, and nothing has to be saved or locked. It is given to an
     agent only as a whole decision. `--current` and `f` take the whole file; `c` at a conflict takes its lines, and what the
     other side changed elsewhere in the file stays, as with git. Edited text with markers left is never guessed at. Text
     that cannot reach mlcd stays in a file whose name is printed. A merge with choices in it is not made again when the
     branch gets more: that comes with the next merge, and is said.

### Used from end to end before the release (2026-12-23)

437. **What an agent was told and what waits for it are two lists.** Both were kept under `agent.<id>.notices` in two shapes,
     so each write threw the other away: words for an agent that was off got lost, and after a restart it was told things
     again. The first list is now `agent.<id>.told`; old entries move over once, when mlcd starts.
438. **An undone merge is not "already on main".** Its changes are in the history of `main`, so merging the branch again
     would do nothing, and said that all was well. `mlc merge` now says that it was undone and prints the command that
     brings it back: the undo of the undo. `--change` on a change that is undone already is refused.
439. **Only a provider's reset time gets a minute of slack.** A pause whose end mlcd chose itself (the provider broke off)
     ends at the time that is shown.
440. **The commit after a turn the system began is named after its files.** "You are back after an interruption" said nothing
     about the work, and stood in the history and in `mlc merge`.
441. **The policy knows what mlcd sets for a command** (2026-12-23). An agent that ran `$CARGO_TARGET_DIR/debug/x`, a program
     it had just built, was asked even in full-auto: unquoted, a variable without a known value may be any command. The daemon
     now passes the variables a command starts with, and the policy reads them unless the text may change them. The folders
     behind them (build output, caches, temporary files) count as the agent's own, as in the sandbox; otherwise a known path
     into them would be a question that an unknown one was not. The data folder has a blank in its name, so of an unquoted path
     only the file name is taken as certain: zsh does not split it, and what bash would start is no program. A link made in
     the same command keeps such a path uncertain where it names a secret, git's or Claude Code's settings. The locks see
     through it as well. The replay is unchanged (6,983: 6,749 allowed, 105 asked, 129 refused; none of them ran a program
     by such a path).
442. **`mlc send` says who did not get the message, and exits with 3** (2026-12-23). It printed "sent" for an agent that was off,
     and with `--wait` waited for its reply. It now asks with `PostMessage`, as the app does, so the reason is in the terminal
     (and in `--json` as `delivered`) and no longer a line in the room. The message stays in the room and is not handed over
     later, which is said too. 1 stays for errors, where nothing was posted.

### No file is lost by packing or deleting builds (2026-12-23; the second look at everything that removes files)

443. **What lies in the place of a packed folder stays.** An older version, a tool or a person may write there. The packed files
     come in beside it, and the newer of two files with one name stays. What is written while a folder is on its way out brings it back.
444. **Damage takes only what it hit, unless the whole can be made again.** Of a folder that cannot be made again every whole file comes
     back and the line names the others. A frame is read twice before it counts as damaged, and its hashes are kept.
445. **A build with something in it that its tool never puts there is packed and never deleted** (`only` in the preset), and pictures,
     sound, films, models and pages in a build stay like its results. A build that stays without need costs space; a deleted
     picture cannot be made again. A cargo profile with a name of its own makes such a build too.
446. **The version before can read the state of a working copy.** `away` is written only when it is true. Going back to 2dc2e89 loses
     no packed file, but that version does not show them: `mlc storage builds restore` before going back.
447. **A file is made outside of the working copy and moved in with one rename** (`cache/fp/placing`). Before, it had a temporary
     name beside its place, and a crash left that name where the agent's next commit took it into the project. (Found by the
     swarm whose daemon dies every few seconds.) What a crash leaves there goes with the next clean-up of the history.
448. **A compressed folder comes back for every agent that uses it, not only for its own** (2026-12-23). Whoever names a path in the
     working copy of another agent, or has a link that leads there, is served like that agent. A folder counts as used when an agent
     whose copy links to it was last active: links are the one sign of a use that no command names. Paths in configuration files
     that no command names are not looked for; there a restore by hand helps.
449. **One command brings compressed folders back for a terminal**: `mlc storage builds restore`, of an agent, a folder or
     everything, also what was kept of a removed agent. What was asked for stays for an hour at every level, so that Small or a full
     disk does not take it away again before it was used. It is all that going back to 2dc2e89 needs.
450. **`mlc send` says when somebody else got the message** (2026-12-23; found while trying out the guide). "Send your notes to
     @ann", written to ben, goes to ann alone (85, 86), and `send --wait` waited ten minutes for ben. It now names who has it,
     who lives in the room and does not, and how to change that. It waits only when one who has it lives in the room.
451. **The Simulator is macOS only and not installed elsewhere** (owner, 2026-12-23). Both crates are empty on other systems
     and every dependency on them is declared for macOS only; hiding the widget would still have built and shipped it.
452. **The first version of the widget talks to the simulator itself, without the daemon** (2026-12-23; the owner put time
     first). `mlc-sim` is headless, so the daemon can take it over; until then agents have no `sim_*` tools.
453. **The wheel is a finger, not a swipe** (2026-12-23, from the owner's first try). Short swipes are flicks, and one of two
     points is a tap: scrolling coasted and pressed things. It goes down after 12 points and lifts after 100 ms of rest.

### T3 Code history (branch feat/import-t3, 2026-12-23)

454. **T3 Code history comes in as a `#t3` forum per project** (`Request::ImportT3`, `mlc import t3`, capability
     `import.t3`, `mlc_protocol::history`, `mlc-daemon/src/import_t3.rs`). The T3 database is only read. A T3 project
     goes to the project with the same root (after `--map FROM=TO`, for T3 on Windows and mlcd on Linux), or with
     `--create-projects` to a new one when the directory exists; otherwise it is reported as skipped. Each live T3
     thread is a post (tags: `t3`, provider, model, `archived`, `subagent`); user messages stay a person's, the turn
     items up to the next assistant text form one agent message (reasoning, tool call/result pairs for commands, file
     changes, tools, web searches and sub-agents), compactions and notices are system messages, checkpoints are
     dropped; tool output is kept to 8 KB and diffs to 16 KB (head and tail). The answers are signed by one offline
     agent per project, `@t3` (`custom:mock`, `Stopped`, room = the forum, a branch that does not exist), so a restart
     never brings it online and a post in an imported thread reaches no agent. Ids are T3-derived ULIDs (time = the T3
     time, random part = blake3 of the T3 id): a second run skips the posts it wrote and history keeps its order.
     `mlc import` gets a 2-hour one-shot deadline (`--for` still bounds it).
     Threads another thread started (T3's lineage names the parent; the id alone misses the provider's own sub-agents)
     go to a second forum, `#t3-subagents`. The project's main conversation, the only one a person started or one five
     times longer than the next, goes into `#general` while that is empty; without a clear one, all stay in `#t3`.

### Builds for three platforms, and the app on Windows (2026-12-23)

455. **One script builds every platform** (`script/build.sh`, BUILDING.md): Linux and Windows in Docker, macOS on a Mac. No CI yet. The compiled
     Direct3D shaders are in the repository with the hash of their source, because only Windows can make them.
456. **On Windows the app is only a client.** It starts no daemon, no supervisor and no agents; it reaches `mlcd` in the container `malachite`. The
     container is the only isolation of its agents, so the rule of LINUX.md §1 is still open for a daemon that runs directly on Linux.
457. **Shortcuts off the Mac** use Ctrl where macOS uses Command. The dock's own ones add Shift or Alt where the terminal or a text field needs the
     plain one.
458. **The mock provider is hidden** from the lists of a real daemon. Agents that already use it keep it.
459. **Numbered code and diffs of tool calls do not wrap; they scroll sideways.** Each column is then one text instead of several elements per line
     (perf.md §4).

### A real terminal, and the look of the app (2026-12-23)

460. **The terminal is a real one.** Each project has a live shell on a pseudoconsole (ConPTY on Windows, a pty elsewhere) instead of one
     `$SHELL -lc` per line, so colours, Tab, editors, pagers and other agents work. The emulation is `alacritty_terminal` (Apache-2.0); the drawing,
     the keys and the colours are ours. A program can neither read nor write the clipboard (OSC 52 is off), a paste cannot end itself, and only http(s)
     links open, with Ctrl and a click.
461. **A shell starts when its project is shown** in a terminal, after a quarter of a second, and only in the project's folder or the one it was in.
     This replaces the part of 177 that the app touches the folder only for a command. A shell in which nothing was ever typed ends when another
     project is shown. Nothing of what was typed or printed is saved, only the folder.
462. **The keys of a shell are the shell's.** With the focus in it, Ctrl+A, C, K, N, T, W and `\` and Alt+Left and Right go to the shell and not to the
     app. Escape too, so it no longer leaves the terminal; Ctrl+` does. Ctrl+C copies when something is selected.
463. **On Windows the terminal runs on the computer, not in mlcd's container**, in the Bash of Git, else PowerShell. Docker is asked for the
     container's bind mounts to turn a project's path into one of the computer. Sub-zero does not see these shells: its pids are the container's.
464. **Blue is the only colour of the brand**, with warm greys for everything else. Selection and focus are grey; a state (running, failed, waiting)
     keeps its colour. The accent, light or dark, and the width of the text of a conversation can be chosen in Settings → Appearance.
465. **A list of choices is drawn over the page**, never in it, by one component (`mlc-ui-kit`, `dropdown`), so opening one moves nothing.
466. **Search groups what it finds** by projects, coordinators and conversations, and a coordinator is shown by its project's name: every project has
     one called the same.

### Prompts, safety and limits of the daemon (2026-12-23)

467. **What differs between agents comes last in the prompt.** Name, branch, mode, workspace and abilities stand under "This agent", after
     everything the agents of a preset share, so providers can cache the shared part.
468. **A summary is made from the whole older conversation.** It was cut to 30 KB first. Now the limit follows the model's window, the middle is
     what goes, and a refusal for length is retried once with a quarter.
469. **One rule says which environment variables are secrets**: `mlc_protocol::keys::is_credential_env`, for commands, Claude Code and ADK.
     `DATABASE_URL` is not one of them, because projects need it.
470. **Grouped short options are read like single ones.** `fd -Hx rm` and `sort -uo FILE` passed as read-only.
471. **A dropped command ends with its process group**, also when its turn or install step is cancelled.
472. **An agent whose task panics reads as failed**, and the panic is in `mlcd.log`. Turning it on starts it anew.
473. **`mlcd.log` holds 32 MiB**, with one older file, `mlcd.log.1`.
474. **A provider that is silent for 10 minutes is given up on**, also before its first header.
475. **The page shortcuts of Settings follow the order of the list.** They kept the numbers of an older order.
476. **The app on Windows starts its container** when nothing answers, once per run of the app. It never creates one.
477. **Whether an agent rests, and what the settings say, is asked again right before its builds are deleted or compressed.** One that worked
     again meanwhile lost its build, and a change of the settings came too late for a pass that was under way.
478. **A run of a command starts, for its files, by the clock that stamps files** (`learn::file_now_ms`). On Linux that clock is up to 10 ms
     behind, so what a command made was often taken for the owner's, and the build was kept.
479. **`run_code` tells Python to write no `__pycache__`**, which showed up as a change of the project.
480. **Tests that need the shells, the sandbox or the `sed` of macOS say so** and check the rest on Linux.

### Dependencies (2026-12-23)

481. **gix 0.90, with only what the export to git uses.** All 11 open Dependabot alerts were in gix 0.73. mlc-vcs writes objects and one ref into a
     repository the owner chose, so checkout, the index and revisions are off; submodules and network transports were never used.
482. **rusqlite 0.41** (SQLite 3.54.1), for RUSTSEC-2026-0459. mlcd opens databases that others wrote: `mlc import t3` does.

### Git (2026-12-28, ruling of the owner)

483. **`main` goes into the owner's git branch by itself, and their commits into `main`** (docs/specs/git-sync.md; replaces
     that bringing it there is a step of the owner, 431). Malachite's `main` had stayed at the first import while the folder
     went on for 691 commits: agents worked on old code, and git refused to merge "unrelated histories". One direction alone
     would not have helped, so both go.
484. **Git's branch only moves forward.** Its commits come in first, and what clashes is settled in Malachite like every
     other merge. The other way round git would leave a half-done merge in a folder where somebody is working.
485. **What goes over is found by content**, since they met last, not by walking histories. A rewritten history, a merge
     done by hand and a daemon that was killed halfway need no code of their own.
486. **The git program does what touches the owner's files.** It knows line endings, Git LFS, worktrees and sparse checkouts, and
     refuses what would overwrite an edit. Ignored files it does overwrite unless told not to, so it is told. Hooks are off.
487. **`mlc vcs undo` refuses a step that came from git.** It would be back 2 seconds later. `git revert` does it on both sides.
488. **A file that is there is not deleted.** One that an ignore file names after it was committed read as deleted in `mlc vcs
     status`; with 483 a commit of that would have removed it from the owner's folder.
489. **An export continues the owner's history.** It was the first commit of a history of its own. Git's log of the folder says
     what was checked out when Malachite took it.

### Remotes (2026-12-28, ruling of the owner)

490. **A project can be on a hub: `mlc cat clone`, `mlc vcs push`, `pull`, `remote`** (docs/specs/remotes.md; replaces that remotes are
     not wanted). Behind the website is `mlc-engine` with the storage that mlcd has, so records travel as they are stored.
491. **What a branch has on the hub is the branch `hub/<name>` here.** It is merged like every other one, and a conflict waits like
     every other one. `pull` has no rules of its own.
492. **The folder of a clone is a git repository.** The automatic merge (483) then brings the files and keeps them up to date. There
     is no second way in which Malachite writes into a folder of the owner.
493. **Dropped history does not come back by accident.** Whoever still has it would push it again without noticing, as with git. mlcd
     remembers where the branches of the hub were, stops, and names both ways out.
494. **`pull --force` changes git's branch first.** Git still had what was dropped, and 483 would have brought it back.
495. **`mlc` signs, mlcd does not.** A daemon has no terminal to ask for a passphrase, and it need not know a key.
496. **What comes from outside is hostile until it is checked, and work is counted, not timed.** A few kilobytes can describe folders,
     files or merges without end. Counting gives the same answer on a busy machine.
497. **The engine knows no people.** The website decides who may do what. That is one place to check, and it needs no Rust.
498. **A working copy never goes through a symlink.** An agent could put one in the place of a folder, and commits, merges and undos
     then read, wrote and deleted outside its copy.
499. **What was said to be stored is there, also after a full disk.** One failed write put everything that came after it in the wrong
     place, half a line in the log took the next one with it, and a damaged object was never written again.
500. **`undo` takes back the step it looked at.** A commit that came in the same moment went with it.

### Whose commits (2026-12-28, ruling of the owner)

501. **What `main` gives to git is committed in the owner's name, and signed if they sign theirs** (docs/specs/git-sync.md §3). It was
     `Malachite <malachite@localhost>` without a signature, so the owner had to make the commits again before a push. The git program
     writes them, and with that the owner's `gpg` or `ssh-keygen` signs. 495 stays: mlcd sees no key, and what goes to a hub `mlc` signs.
     A signature that fails stops the commit. One without it would only be noticed on the server.

### Attachments on Windows (2026-12-27)

502. **The Windows app copies attachments between Windows and the Linux mlcd runs in.** mlcd answers with a path of its own system, which Windows
     cannot open, so Save, Reveal, Open, Copy and the previews failed. `mlc-client` now fetches the file into the temporary folder and answers with
     that copy. A file picked on Windows goes the other way, into a folder that lasts until mlcd has read it. The rules about keys and sizes are
     checked on Windows first, because mlcd sees only the copy.
503. **On Windows Malachite brings its own Linux instead of a Docker container.** The container had no login, no Docker and no sandbox, and its owner had
     to install and start it. A native Windows daemon would need a second sandbox and a second supervisor. A WSL 2 distribution of our own runs the
     same daemon as Linux does: the app creates it, updates it and keeps it running. Programs of Windows cannot be started from it, because they would
     be outside every sandbox. Claude Code uses the login of the Windows user, so there is one login on the computer (docs/BUILDING.md).
504. **Agents on Windows get a Docker of their own.** It runs without root as a service that sees only the agents' working copies: no drive, no other
     project, no data of Malachite, no way to the Docker of the owner. Its containers are for what projects need to build and run.
505. **One process module per system, behind the same functions** (`proc::system`). Linux reads `/proc`. A trait would add nothing:
     a build has only one of them.
506. **`mlc_protocol::process::group_alive` is the only answer to "does this group still live?"** On Linux `killpg(group, 0)` also
     succeeds for a group of ended processes that nobody collected. The function reads their state from `/proc`.
507. **New processes are looked for every 25 ms on Linux.** `pidfd` reports exits only, and the kernel's reports of a fork need
     root.
508. **Lower priority is `nice` 10 and idle disk priority, for every thread.** Taking it back needs a right that our service of the
     system has (`LimitNICE=`) and a service of the user usually has not. There the process keeps the lower share of the processor
     to its end, which it notices only while others want the processor too. The disk is always given back.
509. **Two services on Linux, one at a time.** One of the user for a person who sets it up alone, one of the system for an
     installer. The second runs as an ordinary user; root is refused. Each refuses to be set up beside the other.
510. **`subzero install --system` always starts the service again**, so an installer may call it after every update. That of the user
     is left alone when its unit is the same, as on macOS.
511. **The unit names the program through `current`** when the folder beside it has that link, so old versions can be deleted.
512. **Stopping the service ends its whole cgroup within 30 seconds** (`KillMode=mixed`). Sub-zero stops the others in order first;
     systemd ends what left its process group. Containers of agents belong to Docker's service and stay.
513. **systemd never gives up starting sub-zero** (`StartLimitIntervalSec=0`), as launchd does not. When memory runs out and the kernel
     ends one process, the others go on (`OOMPolicy=continue`).
514. **The service does not wait for the network to be up** (`After=network.target`), so that a computer without one starts too.
515. **On Linux a sub-zero started by hand counts.** Not every Linux has systemd. On macOS the LaunchAgent stays required.
516. **The app is off on Linux** unless `malachite-ui` lies beside sub-zero (or is an own build) and there is a display.
517. **A daemon's child with a session of its own stays when only the daemon's first process is killed**, and ends with sub-zero.
     Kept as on macOS.
518. **Open: a second sub-zero of the same user ends the ADK agents of the first** when it shuts down, because their runner does not
     carry `MLC_HOME`. A test in mlc-adk wants it so, and the other cure changes what sub-zero ends on macOS. Left for the owner to
     decide.
519. **On Linux agents run in bubblewrap (`bwrap`), and without it not at all.** Landlock alone can only allow, so "read everything but
     `~/.ssh`" cannot be said in it. Bubblewrap gives the namespaces, one seccomp filter the system calls, and Landlock (ABI 6, Linux 6.12)
     the abstract Unix sockets of a program that keeps the network. A machine that lacks one of them starts no agent.
520. **`mlc-jail` is a leaf crate that knows nothing of Malachite.** `mlc-policy`, `mlc-claude-code`, `mlc-adk` and `mlc-daemon` say what may be
     done in a `Jail`; it alone knows how. On macOS it is not built, and the Seatbelt profiles are what they were, to the letter.
521. **The daemon starts without a sandbox, the agents do not.** The owner has to be able to read why. Making an agent, a command, `delegate`
     and a turn are refused with the same sentence; agents that were on read as failed with it.
522. **The proof at the start is a program, not a look.** `mlcd` runs itself inside (`--try-the-sandbox`) and tries what is forbidden, with and
     without network. A failure stays until the next start of `mlcd`.
523. **`--no-sandbox`, `MLC_CLAUDE_SANDBOX=0` and `cfg.sandbox = false` have no effect on Linux.** On macOS they keep their meaning.
524. **Each working copy has a `/tmp` of its own.** The shared one holds the sockets and files of every other program. So two agents, or an agent and
     the owner, do not meet in `/tmp`, and the daemon's file tools see the real one, not the agent's.
525. **`localhost` of a command without network is its own.** A server and the program that asks it have to run in one command, as the
     prompts say already. A command with network sees the machine's.
526. **Under Windows every drive of the PC is hidden from every sandbox**, by the type of the mount (9p, drvfs, virtiofs) and not by its name, so
     one that is mounted elsewhere is hidden too. Shown again, read-only, are the project's root and what the owner granted (with the right he
     granted). The daemon's own file tools follow the same rule. This replaces a list of secret places below `/mnt/<letter>/Users`.
527. **`[defaults] never_read` in `policy.toml` names folders that no agent ever reads**, above every grant and also for the file tools. It counts from
     the next start of `mlcd`. An entry that is no full path, or a `policy.toml` that cannot be read and names it, stops the start: a folder that was
     to be closed must not be open without a word.
528. **`MLC_CLAUDE_ACCOUNT_DIR` is the folder whose Claude login is used.** Claude Code reads and renews `.credentials.json` there
     (`CLAUDE_SECURESTORAGE_CONFIG_DIR`), and everything else of it is in `$MLC_HOME/claude`. The login folder is shown at
     `/run/malachite/claude-login`, where everything but the login and the names Claude uses to replace it is covered. Malachite only asks
     whether the file exists (`mlc_claude_code::login_there`).
529. **Where one of the guarded files of Claude Code is missing, an empty one is made**, in the owner's `~/.claude` or the account folder: `settings.json`,
     `settings.local.json`, `.claude.json`, `.mcp.json`, `keybindings.json`, `CLAUDE.md`, `CLAUDE.local.md` and the folders of commands, agents,
     skills, plugins, hooks, rules, output styles and `ide`. Only something that exists can be covered, and the folder itself must be writable,
     because Claude replaces the login by renaming.
530. **A cover over a single file is watched.** When the owner's own Claude replaces `settings.json`, the kernel drops the cover. The agent is stopped
     within about a second and starts again with the next message.
531. **`codex` and `gemini` get a folder of Malachite, not the owner's.** `~/.codex` and `~/.gemini` hold sessions and settings that name programs. Of
     the owner only the login is lent, writable, because it is renewed, and the settings, read-only. `codex` runs with
     `--sandbox danger-full-access` there: it cannot build its own sandbox inside ours, which keeps the working copy read-only.
532. **`docker` stays a question, and by itself leads nowhere**: no Docker socket is shown. With `MLC_AGENT_DOCKER` (the socket of a separate, rootless
     Docker) that one socket is shown, `DOCKER_HOST` points to it, and `docker` runs without a question. The Docker of the machine is refused
     there. What runs in its containers has that Docker's network and folders, also when the command has no network permission.
533. **`PATH` of `mlcd` loses the folders of Windows**: their programs do not run in the sandbox, and a `codex` of Windows found first would
     stand before the right one.
534. **Tests of the sandbox fail on Linux where there is none.** `script/build.sh test` starts its container with the options that bubblewrap needs.

### The two lines of work together (2026-12-29)

535. **Language servers and MCP servers run in the sandbox of the commands on Linux, too**, but without the agents' Docker, and Swift's server
     as well: only on macOS SourceKit cannot work in one. An MCP server sees the files that its command names, also on a drive of Windows
     or in `/tmp`, and nothing beside them. A whole folder is not shown because of a name in it: beside a script may lie keys.
536. **The app hands the settings of the git on Windows to its Linux** (line endings, name, e-mail, whether commits are signed) with each
     version it installs, in a file that only mlcd's own git reads (`MLC_GIT_CONFIG`). In the environment, agents would have checked out
     scripts with the line endings of Windows. The key is not handed over, so where commits have to be signed the sync stops and says so.

### One header for each widget, and what a message reached (2026-12-30)

537. **A widget has no bar of its own under its pane header.** `Widget::controls` gives a context, at most two buttons and one menu without
     submenus (View, Show, Sort by, own groups, acts); the dock adds the entries of the pane. ⋯, right click and Shift+F10 open the same
     menu, and a narrow header moves the buttons into it. A row shows a name, a place and a state; at most two buttons appear on hover or
     focus, and the rest is in its right-click menu. A search has a field only while somebody searches, unless it is what the widget is for
     (Symbols). Only the chat keeps `toolbar()`: what it shows changes while one looks at it.
538. **The pencil edits the last message of the person, and copies the text of an earlier one.** Sending the edit replaces the message, unless
     somebody has answered it by then: what an agent has read is not rewritten, so the edit goes out as a new message.
539. **A message says whom it reached and how that goes on** (received, working, needs you, answered, offline), from what the store knows
     already and without a call of its own. A room also says which agents wait for the person in other rooms of the project.
540. **Settings has one Providers page.** It lists only what somebody set up (a key, a key that was found, an address, a sign-in, an endpoint);
     everything else is in a dropdown with a search. Claude Code is listed where its program is installed, because `mlcd` does not read whether
     it is signed in. Updates and About are a group of their own, and the details that About copies hold only versions, the signature of the
     release and the system.
541. **A running message is saved by its parts.** While it streams, only the changed parts are written, to the side table `message_parts`; reads
     include them, and the next whole write takes them in. Tool results are still stored at once and words every 2 s. The version of the
     schema stays: after a crash, an *older* build shows that turn as it was last written whole.
542. **Two channels of events.** `Core::bus` carries every event to the clients, and a connection joins it with its first `Subscribe`.
     `Core::signals` is for the daemon's own listeners, with at most one `MessageDelta` of a message every 250 ms.
543. **The snapshot of the index is a cache.** The watcher writes it after 30 s without a change, at least every 10 minutes while files keep
     changing, and when it stops. After a crash the next start reads the changed files again.
544. **A yes counts for what was shown.** Requests join, and the ticket of a held call passes, only for the same command or the same input of
     the tool, and the app folds cards by the same rule (`PermissionRequest::ask`). A yes for longer than once also answers the other cards
     of that signature of the agent. A no counts for the whole signature.
545. **The daemon opens the path that it judged.** The file tools follow no link that appeared after the check, and read and write regular files
     only: a pipe or a device would hold them for ever.
546. **Only the owner's user and root may connect to `mlcd`**, and the data folder is closed to other users at every start.
547. **A program that starts another is looked through** (`flock`, `script`, `parallel`, `env -C`, `find -execdir`, …): the command behind it is
     judged. What runs inside an interpreter, a script or a Makefile is held by the sandbox, not by the list.
548. **What an agent wrote cannot steer what the owner reads.** In a request, control characters and the invisible ones of Unicode are shown as
     their code points, and the command is shown whole.
549. **A started agent hangs from its parent's picture**: a line leads from it to each child, a child's picture is smaller, and the button for
     its details stands on the line. The indentation alone looked like the same level. The list of children has no fold of its own: only the
     agents of a workflow are one row until it is opened.
550. **A package runner hides no blocked command, and more commands are blocked.** `npx ngrok`, `uvx --from sqlmap python` or `uv run rm` were
     seen as the runner alone. The package and what it starts are now held against the blocks, and only against them: `npx tsc` asks nothing
     new. They are kept apart from the commands of a line (`Parsed::fetched`), so nobody else who reads those sees a difference. A package is
     known by its name, so one whose program is called otherwise passes unless that program is named too. Nor is a name behind `yarn x`,
     `pnpm x` or `npm run x` read: it may be a script of the project. The table grew within its groups, so what an owner unblocked stays
     unblocked, with its new names. Password managers and remote control are groups of their own: who allows `ngrok` does not allow `sshd`.
551. **The tests wait in one queue, and the build volume loses only what is old.** All crates ran at once, with up to 48 threads each, and tests
     with a time limit failed. Now the programs have together as many threads as the machine has cores, the longest first. The daemon's test
     files stay programs of their own: many set the environment of the whole process. Above its limit the volume loses what builds have not
     used for the longest time, not all of our crates. `windows-quick` builds the app without the slow last optimization, into a folder of its
     own without the tars, so it cannot be taken for a release.

### Usage of every subscription, and Grok (2026-12-30)

552. **A subscription is asked what it used**, every 10 minutes, after a sign-in and on refresh, if that costs nothing. ChatGPT showed no limits
     until an agent had worked with it, and the owner wants to see them as with Claude. This changes 256: `/wham/usage`, which `codex` asks for
     its `/status`, and `_x.ai/billing` of the Grok CLI are not documented as interfaces, so what they answer is read leniently. A failure
     changes nothing on the screen; only a refresh by hand says why.
553. **A Grok subscription is used through the official Grok CLI**, as Claude Code is: `grok login` is the owner's, and Malachite neither signs in
     nor opens the file. xAI's OAuth client is made for that program, not for others. `xai` stays the provider for keys, and "grok" alone
     still means it.
554. **A Grok agent has only Malachite's tools.** The profile of the session takes its own away, and what it asks for all the same is refused,
     which ends the turn. Its settings, servers, hooks and skills, and those of other programs that it would read, stay out.
555. **The sign-in of Grok is writable in the sandbox**, that one file and what is made next to it. The program renews it, and a renewal that is
     lost would sign the owner out. The tools of agents cannot read it.
