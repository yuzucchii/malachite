# Decisions log

The owner was away while these were made. Each entry gives the decision and the reason for it.

1. **Anthropic goes through the official `claude` CLI running headless**, not Claude subscription OAuth.
   Anthropic's consumer terms allow Pro/Max OAuth tokens only in Claude Code and claude.ai.
   Third-party harnesses that reuse them have been blocked. Running `claude -p` keeps the subscription
   legitimate, and Malachite still controls permissions (`--permission-prompt-tool`) and collaboration
   (an MCP bridge to channels, the index and the VCS).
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
24. **Agents are task-scoped** (`finish_task`) for now. 24/7 agents are deferred.
25. **Reasoning is streamed and never kept** (not persisted, not re-sent).
26. **CLI follow and REPL modes end after 10 minutes of silence** (`--for` overrides). The owner asked for
    "predictable, simple".
27. **Each task gets its own cargo target dir**, deleted when the task finishes. sccache is used if installed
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
45. **Agents become persistent** (`docs/specs/agentic-ui.md`), replacing the task-scoped rule in 26 and step 2. An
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
    300 chars); a person's may be empty.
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