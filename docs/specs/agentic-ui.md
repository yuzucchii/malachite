# Spec: make the Discord-like agentic UI usable (Parts 1–5)

Owner's spec (2026-12-17), verbatim below the mapping. It is built by a **separate agent** from the memory layer
and the VCS work (`docs/ROADMAP.md`).

## Mapping onto Malachite

- **Part 1 (persistent agents)** reverses DECISIONS 24 and the step-2 rule "task-scoped agents, `finish_task`
  releases everything". New mapping:
  - `AgentState` gains `Online`/`Offline` semantics. Finishing a task returns the agent to idle, **not** finished.
  - The working copy and branch stay, and so does what the agent built: the build store packs it when nobody uses it
    (`build-store.md`). The sandbox tmp is still released at task end (resource discipline).
  - The online cap (`agents.max_online`, LRU-evicts idle agents only) is the resource bound that replaces
    task-scoping.
  - Sub-zero's lease model still applies (owner decision): after 10 idle minutes the `claude -p` process is
    stopped, and the next mention resumes it with `--resume`. The agent stays *online*; only its process is
    released.
- **"Errors → error state"** maps to `AgentState::Failed`. `/agent on` retries, and so does the next message to the
  agent, from a person or from an agent that may write to it (owner's ruling, DECISIONS 408): its next turn is the
  retry. When mlcd was restarted since and no actor runs, one is started for the message; if that fails, a notice in
  the room says why and the message is kept until the agent is back. Whoever was let go takes nothing.
- **Part 2 (Chordinator):**
  - It's a built-in agent created on boot in **every category** (owner decision: one per project).
  - Its prompt lives in `$MLC_HOME/agents/chordinator.md` and the routing rule in `$MLC_HOME/routing.toml`.
  - It can't be turned off; `/agent off @chordinator` is refused with a message.
- **Part 3 (mentions):** parsed in mlcd when a message is posted. The agent receives `mentioned_by` and the text
  with mention tokens removed. Autocomplete is in `mlc-ui-chat`'s composer.
- **Part 4 (schedules):** sub-zero owns `$MLC_HOME/subzero/schedules.toml` and the 5-field cron loop.
  - Fired commands are ordinary supervised processes: tagged, with a lifetime, budgeted and reported.
  - Output is posted through mlcd (the system channel, a channel, or an agent's inbox).
  - Catch-up policy: run once on restart if any run was missed.
  - **Built (C3; DECISIONS 90–94):**
    - `mlc_subzero::schedules`: store, loop, runs and outbox.
    - `mlc-daemon/src/schedules.rs`: target checks on add, posting, acknowledgement.
    - `mlc schedule add|list|remove|pause|resume`.
    - The UI mock's in-memory schedules (`mlc-ui-state/src/mock/schedules.rs`).
    - "The system channel" is `#schedules` in the system category (else in the oldest project).
    - An agent target is posted in the agent's room and handed to it when it is live. This goes through the
      existing user-message path, not C1's `Delivery` mailbox, so it is not yet `MentionRole::Routed`.
    - Catch-up applies when a schedule is more than a minute late (downtime or sleep). The run is marked
      `catch_up`.
    - Local time follows daylight saving as Vixie cron does (DECISIONS 92). Hand edits of `schedules.toml`
      are never written over, and its comments survive sub-zero's writes (DECISIONS 93).
- **Part 5 (copy/attach/render):**
  - Attachments are stored content-addressed in the data dir and referenced by id; they are not inlined into
    messages.
  - Rendering lives in `mlc-ui-chat`. HTML is never rendered inline.
- Slash commands are new and parsed in the composer: `/agent`, `/schedule`.

### Contracts (C0, landed first; DECISIONS 74–79)

Everything below is in `mlc-protocol` (additive) with typed helpers in `mlc-client` (`crates/mlc-client/src/agentic.rs`).
Stubs that answer `"not available yet"` are marked `// C1`, `// C3` or `// C4` where an exhaustive match forced
one; the owning line replaces them.

| Module | What it fixes |
|---|---|
| `lifecycle` | `Lifecycle` (busy / online-idle / error / offline) derived by `AgentState::lifecycle()`; `AgentRef` (id, or name in a category); `AgentStatusEntry` (+ current task, last active, resident, builtin); `AgentSwitch` / `SwitchOutcome` (`Done{evicted}`, `Unchanged`, `NeedsConfirm`, `Refused`); `CHORDINATOR`, `agents.max_online` (default 8), `IDLE_RELEASE_MS` (10 min). |
| `mention` | `parse` / `find` / `handle` (pure parser); `MentionedBy` + `MentionRole` (`Addressed`, `Coordinator`, `Routed`, `Delegated{by}`, with memory ids); `Delivery` (what an inbox gets); `MentionOutcome` (`Routed`, `Offline` → "Bring online", `Unknown` → inline error); `PostResult`. |
| `routing` | `RoutingConfig` = `routing.toml` (`[[default_agent]]`, `[requests]` verbs/openers); pure `route()` → `DefaultAgent` / `Chordinator` / `Chat`; `RouteOutcome` in `PostResult`. |
| `cron` | Pure 5-field parser/evaluator with sentences for errors; `CivilTime` (local time from a UTC offset), `next_after`, `missed` (catch-up = once). Shared by the composer, the CLI (validate at add time) and sub-zero. |
| `schedule` | `ScheduleId` (small number, never reused), `NewSchedule` (+ `validate`, `same_job` for duplicates), `Schedule`, `ScheduleTarget` (`None` / `Channel` / `Agent(AgentRef)`), `RunStatus`, `ScheduleRun` (+ `capture` tail-truncation at 16 KiB, `render` for posting). |
| `attachment` | `AttachmentId` (64-hex BLAKE3, path-safe), `Attachment`, `AttachmentKind` (`Image`, `Text`, `Pdf`, `Html`, `Binary`), `AttachmentSource` (`Path` or pasted `Bytes`); `detect`, `sniff_mime`, `mime_from_name`, `language_for`, `sanitize_text`, `human_size`, `too_large`; setting `attachments.max_bytes` (default 25 MiB). |
| `slash` | `parse` → `SlashCommand` (`None` for lines that are not `/agent` or `/schedule`, so `/usr/bin …` stays a message); `into_request` maps to the requests below; `COMMANDS` for suggestions. |

Wire additions:
- `Request::AgentOn { agent, deliver }`, `AgentOff { agent, confirm_busy }` → `Response::AgentSwitched`;
  `AgentStatus { category }` → `AgentStatuses`. State changes stay `Event::AgentUpserted` (no new event).
- `Request::PostMessage { room, text, attachments }` → `Response::Posted(PostResult)`. `SendMessage` stays for old
  clients (answers `Message`, same routing).
- `Request::AddAttachment { category, source }` → `Response::Attachment`; `ReadAttachment { id }` →
  `AttachmentFile { path, size }`. Messages carry attachments as `Part::Attachment` (not a new `Message` field).
- `SzRequest::ScheduleAdd|ScheduleList|ScheduleRemove|SchedulePause|ScheduleResume` (reachable through
  `Request::Subzero`), `ScheduleUndelivered` / `ScheduleDelivered { upto }`; `SzEvent::ScheduleChanged`,
  `ScheduleRemoved`, `ScheduleFired(ScheduleRun)`. A fired command's owner is `subzero::schedule_owner(id)`
  (`other:schedule:<id>`).
- Paths: `routing_path()`, `chordinator_prompt_path()` (`agents/chordinator.md`), `schedules_path()`
  (`subzero/schedules.toml`), `attachments_dir()` / `attachment_path(id)`.

**How a fired run reaches a room.** `mlc-subzero` depends only on `mlc-protocol` and must not import mlcd, and mlcd
already holds a subscribed `SzClient`. So sub-zero publishes `SzEvent::ScheduleFired` and keeps the run in an
outbox (at most 200). mlcd posts it (`ScheduleRun::render`: label, command, exit code, duration, stdout/stderr
tails) and acknowledges with `ScheduleDelivered { upto: seq }`. After every (re)connection it first drains
`ScheduleUndelivered`. Delivery is at least once. Targets: `Channel` → that channel; `Agent` → the agent's inbox
(`Delivery` with `MentionRole::Routed`, author System); `None` → the system channel (C3 decides the fallback when
the system category is off).

**Who builds what:**
- **C1, lifecycle + mentions + routing** (mlc-agent, mlcd `agents.rs`/`handlers.rs`, mlc-cli `agent on|off|status`):
  replace the `AgentOn/AgentOff/AgentStatus/PostMessage` stubs. Finishing a task → `Idle`. The online cap evicts
  LRU idle agents. `deliver` on `AgentOn`. `Delivery` to the agent's mailbox. Routing of unaddressed messages
  through `routing.toml`.
  - *Lifecycle half: done* (DECISIONS 80–84). `finish_task` → online-idle; `AgentOn` (with `deliver`, error
    retry) / `AgentOff` (`NeedsConfirm` for busy) / `AgentStatus` in `crates/mlc-daemon/src/lifecycle.rs`; the cap
    and LRU (`agents.last_active_ms`, store migration 3); restore of online agents after a restart; idle process
    release → `ReleaseOwner`, still online; `mlc agent on|off|status`. Tests: `crates/mlc-daemon/tests/lifecycle.rs`,
    `resources.rs`, `subzero.rs`; `crates/mlc-agent/tests/task_scope.rs`.
  - *Mentions/routing half: done with C2* (DECISIONS 85–86, 89). `PostMessage` / `SendMessage` →
    `crates/mlc-daemon/src/routing.rs` (mention delivery with `mentioned_by`, the `routing.toml` rule, one delivery
    per agent per message); `$MLC_HOME` defaults written once.
- **C2, Chordinator** (after C1): the built-in agent per category, its prompt file, `Coordinator` role (no
  double dispatch), the memory-id hand-off (`MentionedBy::memory`), the schedule tools.
  - *Done* (DECISIONS 87–88). `crates/mlc-daemon/src/chordinator.rs` (provisioning, default provider, the
    coordinator actions) and `crates/mlc-agent/src/tools/coordinator.rs` (tools), `prompt.rs` (prompt). Mention
    autocomplete data: `mention::suggest` (online first, `@chordinator` always). Tests:
    `crates/mlc-daemon/tests/mentions.rs` (single/multiple/offline/unknown mentions, boot and restart, can't be
    turned off, routing per config, no double dispatch, hand-off after memory search) and
    `crates/mlc-agent/tests/coordinator.rs` (no-index guard with a counting env, tool offer, turn headers).
  - *Review fixes* (DECISIONS 81, 82, 85, 87, 89 amended). `@words` naming no agent fall back to the rule; the
    ledger forgets inputs no turn took (`AgentEnv::inputs_dropped`), so "Bring online" delivers them; `Coordinator`
    only when a worker got the message; `assign_task` claims before posting; the `#chordinator` channel can't be
    deleted; a Claude Code Chordinator runs without Claude's own tools (`--disallowedTools` + the permission
    bridge); its prompt says posts don't reach agents; it keeps taking messages after a failed turn; it is
    recognised by a stored record (a same-named user agent is renamed aside); agents in error count against the
    cap and an agent with a waiting message is never evicted; spawn evicts only once its room exists. Tests: the
    "review fixes" section of `crates/mlc-daemon/tests/mentions.rs`, `authorize.rs` unit tests,
    `crates/mlc-claude-code/tests/fake_claude.rs`.
- **C3, schedules** (mlc-subzero store + loop + outbox, mlcd `subzero.rs` posting, mlc-cli `schedule …`):
  replace the `Schedule*` stubs in sub-zero and the UI mock. Fired commands are tagged, run in their own process
  group, bounded by `DEFAULT_RUN_TIMEOUT_MS` and reported.
- **C4, UI** (mlc-ui-chat composer and rendering, mlc-ui-state, mlcd attachment handlers): slash commands,
  `@` autocomplete (online first, `@chordinator` always), attach/drag/paste, copy buttons, `Part::Attachment`
  rows (stub: hidden), and `AddAttachment`/`ReadAttachment` in mlcd.

### C4 as built (DECISIONS 95–99)
- mlcd `attachments.rs`: `AddAttachment` / `ReadAttachment`; `attachments::resolve` for C1's `PostMessage`.
- `mlc-ui-state/src/agentic.rs`: AppStore actions and the pure composer helpers; `mock/agentic.rs` answers the six
  agentic requests (C1 replaces only mlcd's stubs; the mock's schedule stubs stay C3's).
- `mlc-ui-chat/src/chat/composer.rs`: suggestions, commands, notices, attachments; `mlc-ui-kit` gained
  `TextInput::set_cursor`.
- Not done in C4: rendering `Part::Attachment` rows and the copy buttons (C5, below).

### C5 as built (copy + render; DECISIONS 99a–99c)
- `mlc-ui-kit`: `CopyButton`, `highlight` (lexical highlighter) and `CodeBlock::syntax` / `spans` / `copy_text`.
- `mlc-ui-chat/src/attachment.rs` (pure): `effective_kind`, `file_type`, `strip_ansi` / `sanitize`,
  `text_preview` (bounded, collapsible, highlighted), `fit_image`, `message_raw_text`, `attachment_only_copy_text`.
- `mlc-ui-chat/src/chat/attachments.rs`: fetching (`ReadAttachment` only for images and text), image decoding
  (`decode_image`), the rows, "Save…".
- Images preview inline (click to expand); text and code are highlighted and collapsed past 40 lines; **PDFs are
  download links** (GPUI has no PDF renderer); HTML and everything else are download links with a file-type
  icon. Pasted screenshots are images, pasted binaries downloads: the same path as any attachment.
- Tests: `crates/mlc-ui-chat/tests/render.rs` (exact clipboard text for a message and a code block; image inline
  and expanding; code highlighted and collapsed; PDF / binary / HTML links, HTML never read; saving; pasted
  screenshot and binary; an agent's attachment).

### Review fixes on C4/C5 (DECISIONS 99d–99h)
- Attachment ids hash the name and the content (`mlcd attachments::content_id`; the mock mirrors it), so an id
  never changes what it resolves to; stored files are compared on upload and hash-checked on every read/resolve.
- Images are decoded by the chat widget (`chat/attachments.rs` `decode_image`) and drawn from the decoded image:
  SVGs can't read other files, and decoded images are released with the room. Tests: `tests/render.rs`
  `svg_attachments_never_read_other_files`, `decoded_images_are_released_with_the_room`.
- `mention::handle` output always parses back as itself (`every_handle_parses_back_as_itself`,
  `mlc-ui-state/tests/agentic.rs` `completed_mentions_reach_the_listed_agent`).
- HTML sniffing skips comments and prologs and knows the WHATWG opening tags (`describes_content_and_names`).
- Large pastes keep their name (`tests/composer.rs` `large_pastes_keep_their_name`); composer notices, answers
  and chips are per room / project (`composer_assist_belongs_to_the_room`).
- Text previews collapse past 6 KiB and cut lines over 2000 bytes (`one_long_line_collapses_and_is_cut`); the
  Rust highlighter is linear on unclosed `#[` (`unclosed_constructs_stay_linear`); markdown code blocks are
  highlighted at parse time (`code_blocks_are_highlighted_once_when_parsed`).
- Attachment-only messages get "Copy message" (copies the names; `attachment_only_messages_copy_their_names`).

## Files between agents (DECISIONS 409; capability `files.send.v1`)

Tool `send_files {to, paths, text}` (`mlc_protocol::SendFilesInput`; the tool in `mlc-agent/src/tools/send_files.rs`,
the work in `mlc-daemon/src/send_files.rs`), for chat agents and Claude Code: files or whole folders for any agent of
the project, with a line of text. No question to the owner, no commit, no merge. The Chordinator has no files and no
such tool, but can receive.

- **What goes.** 1 to 64 paths of the sender's working copy or its own inbox, at most 10,000 files in all. Links are
  followed first and the place they lead to is judged. A path the agent names that lies outside, in `.git`, in the
  skill shelves or in a credential location (`.ssh`, `.aws`, `.gnupg`, …) refuses the call; inside a folder such an
  entry, a link to a folder and a special file are left out and listed in the answer (`.git` silently). The open file is
  checked again before it is copied.
- **Where to.** A new folder `from-<sender>-<n>` in the receiver's inbox (`<data>/categories/<cat>/inbox/<agent>/`):
  its own copies, writable, cloned with `fclonefileat` so that they take no space on APFS (a plain copy elsewhere). All
  arrive or none. They stay as long as the agent and go with it (`RemoveAgent`); the 30-day sweep takes only the copies
  of attachments.
- **How it is told.** A message in the receiver's room, written as the sender: the text and `Part::FilesSent`. Its
  model reads the text, who sent them, the folder and up to 20 names (`SentFiles::note`). Delivery is that of any
  message: a busy agent reads it next, one at a limit when that ends, one in error is brought back, one that is off
  finds it when it is turned on (files turn nobody on), and one written to while mlcd is quiesced at `Resume`. A
  receiver that cannot open paths (an image model, a model without tools, the Chordinator) gets the files with the
  message, at most 8.
- **Limits.** The forward limit between two agents counts them (6 in 2 minutes) and so does the one for posts of a
  workflow's workers, whose posts wake nobody.
- **In the chat.** One quiet line on both sides, "rigger sent 12 files to painter" (`mlc-ui-chat/src/chat/sent_files.rs`):
  a click shows them in Finder and opens nothing.
- Tests: `crates/mlc-daemon/tests/send_files.rs`, the line in `chat/sent_files.rs`.

## Spec (verbatim)

TASK: Make the Discord-like agentic UI usable. Five features, one coherent
change set.

EXISTING:
- Discord-like UI: channels, messages, message threads.
- Agents that currently terminate when they finish a task or exhaust their
  "purpose."
- A daemon named subzero.
- A fuzzy-first, DAG-aware memory layer (memory_search / memory_get) already
  wired into the harness. Use it; do not add embeddings or pre-indexing.

HARD CONSTRAINTS:
- No upfront embedding index. Retrieval stays fuzzy-first.
- No new infrastructure beyond what subzero and the existing harness already
  provide. Schedules are plain bash cron jobs managed by subzero.
- Every command below is a slash command surfaced in the composer.

----------------------------------------------------------------------
PART 1 — AGENT LIFECYCLE (replace auto-terminate with persistent agents)

- Remove the "terminate on task complete" behavior.
- Agent states: offline -> online-idle -> busy -> online-idle.
  Completing a task returns the agent to online-idle, NOT offline.
  Only an explicit command or error takes it offline.
- Commands:
    /agent on  @name     activate (spawn if offline)
    /agent off @name     deactivate (flush to offline, keep record)
    /agent status        list all agents with state and current task
- Online-idle agents stay resident so the next mention reuses them without
  re-spawn. Cap concurrent online agents with a configurable limit; if
  exceeded, LRU-evict an idle agent (never evict a busy one).
- Errors transition to an error state, not offline; /agent on retries.
- Persist agent state across harness restart (which agents were on, their
  config). Do not auto-terminate on restart.

----------------------------------------------------------------------
PART 2 — CHORDINATOR (base coordinator, always present)

- Installed automatically on harness boot. Cannot be turned off by /agent off.
  Mentionable anywhere as @chordinator.
- Role: coordinator, not worker. It:
    * routes a message that names no agent (optional, see below),
    * can spawn/activate other agents on request via /agent on,
    * can create/remove schedules on request,
    * answers "who is doing what" from live agent state.
- Routing rule for unaddressed messages: if the message is in a channel with
  a "default agent" set, route there; else if the message looks like a
  request (imperative) hand to the Chordinator; else leave it as chat.
  Make this rule configurable and testable, not buried.
- The Chordinator uses memory_search to find prior decisions before it
  delegates, and passes the relevant memory IDs to the worker agent it
  routes to. Do not re-derive facts already in the memory layer.
- Its system prompt is a config file the user can edit, not a hardcoded
  string.

----------------------------------------------------------------------
PART 3 — MENTIONS (Discord-like, but agentic)

- @name in any channel routes the message to that agent's inbox.
  Multiple mentions route to each named agent.
- Autocomplete on "@" showing online agents first, then offline.
- Mention tokens are parsed out of the message body before the agent sees it;
  the agent receives the message plus a structured "mentioned_by" field.
- A message mentioning an offline agent offers a one-click "bring online"
  affordance rather than silently failing.
- Chordinator is always in the autocomplete list.

----------------------------------------------------------------------
PART 4 — SCHEDULED TASKS (subzero-managed bash cron)

- subzero owns the schedule store (a single file in its config dir) and the
  scheduler loop. No external cron daemon required; subzero evaluates
  standard 5-field cron expressions itself.
- Schedule record:
    id, cron (5-field), command (bash string), target
    (channel_id | @agent | none), label, enabled, last_run, last_status
- Commands:
    /schedule add "*/5 * * * *" "cmd" [#channel | @agent] "label"
    /schedule list
    /schedule remove <id>
    /schedule pause <id> | /schedule resume <id>
- On fire: subzero runs the bash command, captures stdout/stderr, and:
    * target = channel -> post output as a message in that channel
    * target = @agent -> deliver output as a message to that agent
    * target = none -> post to the system channel
  Include exit code and duration in the posted result.
- Persist schedules across restart; reschedule missed runs on restart
  according to a documented catch-up policy (default: run once, not N times).
- Validate cron expressions at add time and reject malformed ones with a
  clear error. Prevent duplicate identical schedules.

----------------------------------------------------------------------
PART 5 — UI: copy, send files, render files

Copy:
- Hover copy button on every message (copies raw text).
- Copy button on fenced code blocks (copies just the code).

Send files:
- Attach button in the composer, drag-and-drop, and clipboard paste.
- Uploaded files appear as a message attachment with name, size, and type.
- Enforce a configurable max size; reject oversize with a clear message.

Render files in chat:
- images -> inline preview (click to expand)
- code/text -> syntax-highlighted block, collapsible past a line threshold
- pdf -> preview if the renderer supports it, else download link
- everything else -> download link with file-type icon
- Detect type from mime + extension; never render untrusted HTML inline
  (download only). Sanitize any rendered text.
- Attachments from agents and from humans follow the same rendering path.

----------------------------------------------------------------------
EDGE CASES:
- Mention of an agent that does not exist: inline error, do not drop the
  message.
- /agent off a busy agent: warn, require confirmation, do not corrupt state.
- Schedule whose command fails: post the failure with exit code; do not
  auto-delete the schedule.
- File paste of a screenshot: render inline; file paste of a binary: offer
  download.
- Chordinator mentioned alongside a worker: Chordinator coordinates, worker
  executes; do not double-dispatch.

TESTS:
- Lifecycle: complete a task -> agent is online-idle, not offline.
- Restart: online agents come back online; schedules persist.
- Mention routing: single, multiple, offline, unknown.
- Chordinator: auto-present on boot; cannot be turned off; routes an
  unaddressed request per the configured rule.
- Schedule: add/list/remove/pause/resume; fire posts to the right target;
  malformed cron rejected; missed-run catch-up runs once.
- Copy: message copy and code-block copy produce exact text.
- Files: image renders inline, code highlights, pdf previews or links,
  binary offers download, HTML never renders inline.
- No-index guard: the Chordinator and schedule paths perform no upfront
  embedding or file pre-scan before acting.

DELIVERABLE:
UI components for mentions/autocomplete/attach/copy/render; harness changes
for persistent agent lifecycle and the Chordinator; subzero changes for the
schedule store and scheduler loop; command handlers for /agent, /schedule;
tests above. Keep the Chordinator prompt and the routing rule in editable
config.
