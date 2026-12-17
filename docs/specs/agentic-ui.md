# Spec: make the Discord-like agentic UI usable (Parts 1–5)

Owner's spec (2026-12-17), verbatim below the mapping. It is built by a **separate agent** from the memory layer
and the VCS work (`docs/ROADMAP.md`).

## Mapping onto Malachite

- **Part 1 (persistent agents)** reverses DECISIONS 26 and the step-2 rule "task-scoped agents, `finish_task`
  releases everything". New mapping:
  - `AgentState` gains `Online`/`Offline` semantics. Finishing a task returns the agent to idle, **not** finished.
  - The working copy and branch stay. The per-task target dir and sandbox tmp are still released at task end
    (resource discipline).
  - The online cap (`agents.max_online`, LRU-evicts idle agents only) is the resource bound that replaces
    task-scoping.
  - Sub-zero's lease model still applies (owner decision): after 10 idle minutes the `claude -p` process is
    stopped, and the next mention resumes it with `--resume`. The agent stays *online*; only its process is
    released.
- **"Errors → error state"** maps to `AgentState::Failed`. `/agent on` retries.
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
- **Part 5 (copy/attach/render):**
  - Attachments are stored content-addressed in the data dir and referenced by id; they are not inlined into
    messages.
  - Rendering lives in `mlc-ui-chat`. HTML is never rendered inline.
- Slash commands are new and parsed in the composer: `/agent`, `/schedule`.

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
