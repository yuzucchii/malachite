# Pragma: an effort level that runs swarms in phases

Status: contracts landed (commit "pragma: contracts" and "pragma: UI contracts"), five packages build on them.
Owner's words: *a new effort level (Pragma) that injects swarming instructions to build a group of agents and work in
phases, one swarm per phase; a slider for the effort on the chat, from low to max to pragma; Pragma turns it on fire and
shows the higher-usage terms; Pragma spawns copies of its own model, or a model chosen in Settings; the orchestrator sets
the effort itself.*

Words: the **orchestrator** is the agent on Pragma. A **workflow** is one `run_workflow` call: ordered **phases**, each a
swarm of **workers** (one agent, one task). `A`–`E` are the packages of §9.

## 1. The value

* `AgentSpec::reasoning_effort = "pragma"` (`mlc_protocol::PRAGMA`; test with `is_pragma(Option<&str>)`). It is the
  harness's level. `ReasoningCaps` never lists it.
* For the model it means the strongest level it has: `reasoning::request_effort(stored)` turns it into `"max"`, and
  `ReasoningCaps::resolve` (which also understands `"pragma"`) maps that to the strongest level; a switch-only model gets
  "on"; a model that cannot reason gets nothing.
* **Boundary rule:** every place where a stored effort becomes a request goes through `request_effort`. Done in the
  contracts: `mlc-agent` `chat.rs` (`ChatRequest`) and `external.rs` (`AgentSessionConfig`), `resolve`, the raw
  pass-throughs of `compat.rs` and `gemini.rs`, `effort_for_adk`. No request, argv, environment or prompt variable may
  contain the word; B proves it per provider.
* **It stays stored.** `tuning::normalize_effort` keeps it for every model (levels, switch, no reasoning, unknown), so
  spawn, `UpdateAgent`, a fork and a model change keep it. `ReasoningCaps::current(Some("pragma"))` is `"pragma"`.
  `effort_label("pragma")` is "Pragma". The one way off besides the owner's choice: a new model that cannot call tools
  (§2).
* Capability string `pragma.v1` (`build::caps::PRAGMA_V1`), in `DAEMON`, `UI_WANTS`, `CLI_WANTS`. It covers the value and
  the engine. Without it in the daemon's build the UI and the CLI never offer or send `"pragma"` (an older mlcd would
  clamp it to another level).

## 2. Who, and the settings

`mlc_protocol::pragma::block(spec, meta, tools, spawn_on) -> Option<Block>` is the one rule; `Block::reason()` is the one
wording (daemon error, tooltip, CLI):

| `Block` | when | reason |
|---|---|---|
| `Coordinator` | `@chordinator` | @chordinator hands work to other agents and cannot run a swarm itself: turn Pragma on for a worker agent. |
| `Spawned` | `meta.parent` or `meta.workflow` is set | An agent that another agent started cannot be on Pragma. |
| `NoTools` | `ModelCaps::tools == Some(false)` | This model cannot call tools, so it cannot run a swarm. |
| `SpawnOffForAgent` | `tuning.spawn == Some(false)` | This agent may not spawn agents, and Pragma is made of spawned agents: allow it in the agent's settings first. |
| `SpawnOff` | `agents.spawn.enabled` false or `max_depth` 0 | Spawning agents is turned off for every agent (agents.spawn.enabled), and Pragma is made of spawned agents. |

Deviation from the ruling, on purpose: `@chordinator` may spawn and has tools, but it is refused, because the code gives
it no workflow, merge or file tools (`COORDINATOR_OFFERED`), it could never decide a merge of a phase, and its prompt is
the owner's own file.

Daemon (B, `pragma.rs` has the parts; `manage.rs`, `agents.rs` call them):

* `UpdateAgent` whose patch asks for Pragma, and `SpawnAgent` (`Core::spawn_agent`) with it: `pragma::refusal(core, spec,
  meta, model)` with the **final** name, model and tuning. Refused with `BadRequest` and the reason; nothing changes.
  The slider shows the same reason before anything is sent.
* `UpdateAgent` that does not ask for it but leaves a stored Pragma blocked by `NoTools` (a new model): the change goes
  through, the effort becomes `None`, and the room's notice adds "Pragma is off: This model cannot call tools, so it
  cannot run a swarm." A change of `tuning.spawn` to `Some(false)` does the same with its reason. Never silent.
* `SpawnOff` later on: the value stays stored; `pragma::turn` is `None`, so the agent runs like any other (strongest
  level, no block, no workflow tools) until spawning is on again.
* The change notice says "with Pragma on" instead of "with pragma reasoning effort".
* `spawn_agent` / `run_workflow` asking for `effort: "pragma"`: refused (`clean_effort`, `WorkflowSpec::validate`). A
  child without an effort of its own never inherits Pragma: it runs at its model's default.

Settings (`tuning::settings`, JSON values, checked by `SetSetting` through `pragma::check_setting`):

| key | const | value | unset |
|---|---|---|---|
| `agents.pragma.model` | `PRAGMA_MODEL` | `null` or `{"provider": <ProviderId>, "model": "<id>"}` (`HelperModel`) | a copy of the orchestrator's provider and model |
| `agents.pragma.max_parallel` | `PRAGMA_MAX_PARALLEL` | whole number 1..=16 | 8 |
| `ui.pragma.ask` | `PRAGMA_ASK` | `true` / `false` | `true`: ask before turning it on |

Worker model: `mlc-daemon` `pragma::worker_model(core, &orchestrator) -> Result<(ProviderId, String), String>` (written).
An unusable preset (no provider, no key, unknown model, makes media, no tools, unreadable value) is an error that names
the setting; never another model.

* `run_workflow`: every worker runs on it. A `model` named for a task is not used; `WorkflowStatus::notes` gets "The owner
  chose the workers' model ({provider:model}): `model` of {tasks} was not used." and the tool result prints the notes.
* `spawn_agent` by an orchestrator: a text model (named or not) is replaced by it, `ChildInfo::note` = "The owner chose
  the model of your agents ({provider:model}): {asked} was not used." (no note when nothing else was asked). A model that
  makes media is used as asked, exactly as today.
* Key, route and speed of a worker: `spawn_child`'s rule (key and route only on the same provider, speed only on the same
  model).

## 3. The prompt block and the tools (B)

`EffectiveTuning::pragma: Option<PragmaTurn { max_parallel, worker }>` is `Some` only while Pragma is stored and nothing
blocks it. `PromptOptions::pragma` carries it into `preset.rs`, which appends the block **last** in every preset, chat and
external. Everything before it is byte for byte the prompt without Pragma (test landed), so an agent not on Pragma keeps
its cached prefix, and one that is keeps all of it but the tail. `inject.rs` keys its cache on `PromptOptions`.

The text is `crates/mlc-agent/prompts/pragma.md` (`{{p}}`: MCP prefix, `{{max_parallel}}`), the file is what counts; at
most 620 estimated tokens:

> ## Pragma: you run swarms
> The owner put you on Pragma, the level above max effort. For real work you orchestrate: scout, plan, hand out, judge. Swarms of agents do the parts.
> 1. Conversation, a question, a small edit: do it yourself, no swarm.
> 2. Scout first, alone: read the code, reproduce the problem, list the owner's requirements, find where the work splits.
> 3. Then design phases and run them with `run_workflow`, one swarm per phase: usually groundwork others need (interfaces, types), build, refute. A phase starts when the whole one before is done, from your branch with its work merged in. Include only phases you can specify now; start another workflow for what depends on a report.
> 4. Each worker gets one role, one goal, acceptance a command can check, and files only it may edit in that phase. It sees nothing of this conversation: write a self-contained task that quotes the owner's requirements and your findings and names files, interfaces, commands and limits.
> 5. Set `effort` per worker by difficulty: low for mechanical work, medium for clear work, high or xhigh for hard parts, max for design and refuting. The owner chose the model: name none. Up to 8 run at once, the rest queue.
> 6. `commit` first (workers start from your last commit), start the workflow, end your turn: never poll, the report arrives as a message. If a merge waits for you, decide it. If a task failed, find out why and change it before you run it again.
> 7. End with a phase that tries to refute the result: workers that built none of it, each from its own angle (run it, break it, hold it against the owner's words), edit nothing and report defects with evidence. Confirm them, fix the real ones, check again.
> 8. Tell the owner what each phase produced. A worker's "done" is a claim: say what was verified and how, what failed, what nobody checked.
> 9. *(Claude Code and ADK only)* Use Malachite's workflows, never your built-in sub-agents (Task, Agent): the owner follows the phases and can stop them.

Claude Code and ADK sessions (`external.rs`):

* A session's prompt is fixed at its start. When `eff.pragma` differs from what the running session was started with, it is
  restarted before the turn (like a changed capability line). Remember what it was started with (`pragma_started`).
* A session started with `--resume` while Pragma is on and `pragma_started` is not known to be the same block also gets
  `preset::pragma_block` in front of the turn's first message (a `ContextInjected` part "Pragma"), once. After an idle stop
  of the same actor it is not repeated.
* While Pragma is on, and for every worker of a workflow, Claude Code is started with `Task`, `Agent` and `Workflow` added to `disallowed_tools` (const
  `PRAGMA_DISALLOWED_CLAUDE_TOOLS` in `prompt.rs`): a swarm the owner cannot see is not possible.

Tools: `AgentEnv::workflows_offered(ctx)` gates `run_workflow`, `workflow_status`, `cancel_workflow` in
`agent_tool_defs_for`. The daemon answers `pragma::is_on || a workflow of this agent is running` (A completes the second
half in `workflow::offered`), so an agent taken off Pragma can still look at and stop what it started. Before, every agent
that may spawn was offered three tools that always failed; those are gone from its list, its system prompt is unchanged.
B rewrites the tool texts: `model` ("Not used: the owner chooses the workers' model."), `effort` ("Set it for every task:
…"), the last paragraph, `workflow_status` prints `waiting` and `notes`, and `render_started` prints the notes.

## 4. The engine (A, `mlc-daemon`)

### 4.1 Shape

`crates/mlc-daemon/src/workflow.rs` (entry points, registry, record) and `workflow/*.rs` (the loop, the merges between phases). One tokio task per
running workflow; the registry is a field of `Core`. The loop is **evaluate, act, wait**: `evaluate(record, world)` is a
pure step over the record and what the daemon knows (agent states, holds, pending merges, branch heads) and answers the
next actions; the loop does them and waits on one `select!`: the event bus, a `Notify` (`poke`, cancel) and the earliest
deadline. No polling; a safety re-evaluation every 30 s and after `RecvError::Lagged` only repairs missed events.

Record: setting `workflow.<id>` (JSON), written **before** each action that must not happen twice. The plan (`spec`) never
changes and is stored once, as `workflow_spec.<id>`:

```text
{ "v": 1, "status": WorkflowStatus, "owner": <orchestrator>, "room": <its room>, "provider", "model", "cancelling": bool,
  "runs": { "<task>": { "agent", "branch", "message": <task message>, "nudges", "retries", "merged": bool,
                        "merged_head": <change>, "unrecorded": [<path>], "released": bool } },
  "merge": { "task", "id", "nudges", "told_decided", "head", "again" } | null,
  "left_merges": [{ "task", "id" }], "late": [<task>], "report_message": <id>|null, "reported": bool }
```

Every save publishes `Event::WorkflowChanged(status)`. The last 50 finished records of a project are kept.

### 4.2 Starting (in this order; each refusal is a sentence the model can act on)

1. quiesced: "mlcd is restarting for an update".
2. not on Pragma: "workflows are for agents on Pragma, and you are not on it: do the work yourself, or start single helpers with spawn_agent. Only the owner can turn Pragma on".
3. `WorkflowSpec::validate`.
4. one at a time: "your workflow `{name}` ({id}) is still running: wait for its report, or stop it with cancel_workflow".
5. worker model (§2).
6. uncommitted work: "you have {n} uncommitted file(s) ({up to 8 names}): workers start from your last commit and would not see them. Commit them, then call run_workflow again".
7. a merge into the orchestrator's branch already waits: "merge {id} into your branch waits for decisions: finish it first (merge_conflicts), so that the workers' results can land".

`Request::StartWorkflow` from a person needs `owner` (an agent on Pragma): without it `BadRequest` "say which agent runs
the workflow (it must be on Pragma)". With it, the same checks. `ListWorkflows` reads the records; `CancelWorkflow` by a
person always works, by an agent only on its own.

### 4.3 States

```text
workflow  Running ──► Done | Failed | Cancelled          (Running + `waiting` = visible wait)
phase     Waiting ─► Running (workers, then merging) ─► Done | Failed
task      Waiting ─► Running ─► Done | Failed | Cancelled;  Waiting ─► Skipped | Cancelled
```

**Run a phase.** Start waiting tasks in order while fewer than `min(max_parallel setting, spec.max_parallel)` workers of
this workflow run and nothing refuses. Order of a start: write `meta {parent, depth, workflow: {id, task}}` → store and
start the agent from the orchestrator's branch head → save `runs[task]` → post and deliver the task message. A crash in
between leaves a worker the next mlcd finds by its `meta`, never an agent that belongs to nothing. A worker gets the
orchestrator's permission mode, `tuning.spawn = Some(false)`, the task's `effort` (through `normalize_effort`) and
`guardrails`.

`spawn.rs` gets `spawn_worker(core, &orchestrator, WorkerSpec) -> Result<AgentInfo, NoWorker>` sharing `spawn_child`'s code;
`NoWorker::Room(why)` (project live limit, online cap, orchestrator would be evicted, quiesced, spawning turned off) is
waited out, `NoWorker::Failed(why)` fails the task. Workers are **not** counted against `agents.spawn.max_children`
(`max_parallel` is their limit) but count against `max_live` and the online cap. An agent with `meta.workflow` may never
spawn or start workflows, whatever its tuning says. While `agents.max_online` is not set, the orchestrators of running
workflows do not count against its default (8), so that the 8 workers of the default `max_parallel` fit; a number the owner
set counts everybody. While tasks wait for a place although fewer run than may, `notes` says so and why ("7 of 16 agents
run at once: …"), and `max_parallel` follows the setting.

Task message:

```text
Task from @{orchestrator} (workflow "{name}", phase {i}/{n} "{phase}", task "{task}").
Goal: {goal}

{task}

Done when: {acceptance}

What the phase before produced:                       (pass_results; each summary ≤ 2,000 characters, all ≤ 16,000)
- {task}: {summary}   |   - {task} FAILED: {error}

You work on your own branch, made from @{orchestrator}'s last commit with everything the earlier phases produced. Other
agents of this phase work at the same time: edit only the files your task names. You cannot start agents or workflows.
When you are done, call finish_task: which files you changed, how you verified it, what is left or uncertain. If it
cannot be done, call finish_task with a summary that starts with "FAILED:" and says why.
```

**A worker's end.** The watcher in `spawn.rs` asks `workflow::takes(core, &child, &summary) -> bool` before it relays a
finish: true while the task is Running, and then nothing is posted to or wakes the orchestrator. Later finishes of that
agent (the owner or `ask_child` gave it more to do) are relayed as for any child.

| what happened to a Running task | outcome |
|---|---|
| finish summary | Done (Failed when it starts with `FAILED:`, any case) |
| idle without a finish for 3 s (the finish message is posted just after the turn ends), nothing queued, no hold, no open card of its own | nudge: "You ended your turn without finish_task. Go on with your task, or call finish_task (start with "FAILED:" if it cannot be done)."; after 2 nudges Failed "stopped twice without reporting; its last words: …" |
| `AgentState::Failed` | once: bring it back (`agent_on`) and tell it to go on; the second time Failed "{error}" |
| fired / removed / turned off by a person (also while it waits for a limit) | Failed "was let go: {reason}" / "was removed" / "was turned off before it finished" |
| busy with no event of its own for 60 min | its turn is cancelled; Failed "was silent for 60 minutes" |
| waits for the owner (permission, question or plan card, a hold with no `until`) | `waiting: owner`; after 24 h Failed "waited 24 hours for the owner" |
| on a provider's limit or a spend cap that resets | `waiting: limit`; goes on by itself (`usage::park`, `spawn_resumes`); if the online cap turned it off meanwhile (`Activity::was_evicted`), `agent_on` at the reset. No new worker starts while the limit is the account's; a pause of one agent alone (its own cap, a dropped connection) holds nobody else up |
| its turn was cut by a stop or crash of mlcd | goes on; it does not count as a nudge, and never as "stopped by the owner" |

A worker whose task ended is turned off once its turn is over and its mailbox empty (room, history, branch stay), so it no
longer counts as live. One that is still at something somebody asked it besides its task is not waited for: the workflow
goes on and may end, and the worker is turned off when it is done. What a stopped worker (cancelled, failed, let go, turned
off) had not committed is committed on its own branch, unmerged.

**Barrier and merging.** When every task of the phase has ended: for each Done task in spec order, merge its branch into
the orchestrator's branch with `merges::integrate(core, category, from, into, Author::Agent(orchestrator), message)`
(message: "{phase}: {task} (workflow {name})"). It shares `merge`'s code, publishes `Committed`, moves an idle
orchestrator's clean working copy to the new head, and posts **no** notice to the orchestrator (`arrived` would wake it).

* Landed or up to date: `runs[task].merged = true`, next task. What a worker commits after its task (it was asked for more)
  is merged at the next barrier at which it is at rest; what is left at the end is named in the report.
* Files a worker wrote with its file tools that the project's ignore files leave out are on no branch: `notes`, the report
  and the next phase's task messages name them.
* A file needs a decision: `record.merge`, `waiting: merge` "Merging @{worker} into your branch needs a decision on {n}
  file(s)." `merges::opened` tells the orchestrator (the engine brings it online first when it is off). Merging goes on
  when the pending merge is gone: worker's head is an ancestor of the branch → merged; another pending merge of the same
  branches → keep waiting on that one; else the merge was abandoned → task Failed "its merge was abandoned", §"Failure".
  Decide from the repository, not from the event, so a restart ends in the same place.
* The orchestrator goes idle with files undecided: remind it, twice; then `waiting: owner`; 24 h → Failed. When the last file is decided it is told once more to finish the
  merge, however often it was reminded.
* Uncommitted edits of the orchestrator are never touched: a merge moves the branch only, and its next commit merges with
  it (the VCS's own rule).

The next phase's workers branch from the orchestrator's branch head after the merges.

**Failure** (`on_failure: stop_all`, the default): the phase's running workers are cancelled and turned off, waiting tasks
become Cancelled, later phases' tasks Skipped; the Done tasks of the phase are still merged (they are finished work); then
Failed. `continue`: failed branches are not merged, the next phase is told what failed; the workflow ends Done if at least
one task of every phase is Done, else Failed. A phase without a single Done task therefore ends it at once: later phases
would be paid for to build on nothing.

**Cancel** (agent, owner, or the orchestrator is fired or removed): `cancelling` is saved first; workers' turns are
cancelled and they are turned off; nothing starts, nothing more is merged; the current phase's open tasks are Cancelled,
later ones Skipped. Branches stay. A merge that waits stays with the normal merge flow; the report names it, because no new
workflow can start before it is settled (§4.2, 7).
Taking the orchestrator off Pragma does not stop a running workflow; turning it off does not either (the report brings it
back).

**The report.** Exactly one message, author System, in the orchestrator's room (also when the agent was removed and its
room is still there), that wakes it (`deliver`, after `agent_on` when it is off; while quiesced it waits for `Resume`).
`report_message` is saved before it is posted. `reported` is saved when a turn that began on it has ended, not when it is in
the mailbox: that is lost when the orchestrator is turned off or mlcd stops, and then the same message is handed over again.
`agent.<id>.notices` (`resume.rs`) records which system messages an agent was given and when; a chat agent's conversation
that is rebuilt from its room contains exactly those (and a report it is still owed, which then counts as read).

```text
Workflow "{name}" ({id}) is done: 9 of 9 tasks in 3 phases, 14m 20s.        | failed in phase 2 "build": … | was cancelled …
Phase 1 "survey": done
- map-routes (@map-routes): {summary, ≤ 1,500 characters}
Phase 2 "build": failed
- api (@api) FAILED: {error}
Not merged into your branch: agent/api-x1y2 (@api). What they did, finished or not, is on these branches; the owner can merge them.
Merging @web into your branch (merge `…`) still waits, and no new workflow can start before that is settled: …
@docs was asked for more besides its task: what it does after its report is only on its own branch, agent/docs-z9.
{done: "Everything is on your branch. Check it, then tell the owner what each phase produced." |
 cancelled by the owner: "The owner stopped it. Do not go on with it, neither with other agents nor by yourself: say in a few words what is there, and wait for the owner." |
 failed, or cancelled otherwise: "Decide what to do next: finish it yourself, start a new workflow for what is missing, or tell the owner."}
Your working copy has 2 uncommitted file(s), so the merged files are not in it yet: commit first, then check.
```

At most 24,000 characters (summaries shrink first; the rooms have them in full).

### 4.4 Limits and waits

`WorkflowStatus::waiting` (`WorkflowWait { kind, text, merge, agent, since_ms }`) is set while running and nothing can move
until it is settled: no worker is busy and no task can start. `WaitKind`: `Merge`, `Owner`, `Limit`, `Room`, `Other` (for a
kind a client does not know; it shows `text`). It is a field, not a state, because an older client cannot read an unknown
state. Bounds: `Limit` ends at the reset; every other wait ends after 24 h as a failure that says what it waited for.
`workflow::poke(core)` re-evaluates at once; call it after `SetSetting` of `agents.pragma.*`, `agents.spawn.*`,
`agents.max_online`, and in `quiesce::resume`.

### 4.5 Restart

`workflow::find` registers the stored workflows **before** `resume::continue_cut_short` in `lib.rs`, so that a worker that
finishes at once reports to its workflow; `workflow::start` runs **after** it, so workers cut mid-turn have their "continue"
before the engine looks. A stop waits for the workflows' current step (`workflow::stopped`), then no agent starts and no
message is handed out, then the agents stop. For each running record: a Waiting task whose worker already exists (an agent of the
project with `meta.workflow == {id, task}`) is adopted, not started again, and gets the task message if its room lacks it;
a Running one whose room has a finish message after the task message is Done; a Running one that is offline is brought
online and told to continue (only here: later, offline means turned off); a waiting merge is looked up in the repository;
a finished record not yet `reported` reports. A finished task is never started twice. An agent that was cut between a
`finish_task` that succeeded and its finish message has that message posted for it.

### 4.6 Wire

`Event::WorkflowChanged` is sent only to connections whose `Hello` lists `pragma.v1` (`server.rs`, like `watch.v1`).
Additive fields: `WorkflowStatus {waiting, worker_model, max_parallel, notes}`, `TaskStatus::effort`,
`AgentMeta::workflow`, `ChildInfo::note`, `EffectiveTuning::pragma`. Logs name ids, tasks and models, never task texts.

## 5. The slider in the composer (D, on C's control)

Stops: `mlc_protocol::pragma::effort_stops(&reasoning_of(model), stored, state.can_pragma())`; what a stop stores:
`pragma::stored_effort(&caps, value)`; `EffortStop::fire("Pragma")` for the last one, `.blocked(state.pragma_block(agent)
.map(Block::reason))`. `AppStore::pragma_block` also knows whether spawning is on (`HarnessServices::spawn`), so the stop is
closed while it is off.

| | |
|---|---|
| Where | the control row, left of the model button (`chat-effort`). The row has room: the slider at `least_width(n)`..200 px. No room: a chip `chat-effort-chip` ("High", a flame and "Pragma") that opens a panel with the roomy slider (`labels(true)`). Which one: from the frame's width, in the same sum as `optional_controls`; it gives way before the model button's least width and before the mode icon, and after the mode's name and the tokens |
| Which agent | `delivery_agent` (like the model button); none: no slider |
| Off | the first stop where the model can be switched off; a switch-only model has Off, On; a model that does not reason has "Standard" |
| Unnamed default | `selected(None)`: a hollow thumb at the start, tooltip "The model's own default" |
| Drag | the thumb jumps from stop to stop; **one** `on_choose` when the button goes up on another stop. Nothing is sent while dragging |
| Keys | left/down, right/up one stop, home/end the ends; the chat stores the last one 400 ms after the last key (Pragma asks at once). A level that was only passed is never stored: any other choice, the question about Pragma included, drops it |
| Click | on a stop or its label |
| Screen reader | role slider, "Effort, High", value text; the reason of a blocked stop is read |
| Store | `AppStore::set_effort(id, stored)`; until it answers the thumb shows the choice; a refusal (a busy agent) puts it back and shows the message where the picker's refusals go (`self.error`). Never dropped silently |
| Busy agent | stays usable, like the picker: mlcd's sentence says to wait or stop the turn |
| Disabled | not connected ("Not connected"), an mlcd without `UpdateAgent` ("Update mlcd to change this"), an ADK agent is changeable |
| No `pragma.v1` | no Pragma stop |
| Picker | its effort list gets "Pragma" as the last row (same question first); `EffortSection` keeps `"pragma"`; a new model never changes it (§7); `effort_text` says "Pragma" |
| Busy line | "thinking on Pragma" |

## 6. The fire (C)

`crates/mlc-ui-kit/src/effort_fire.rs`, used by the slider when the fire stop is selected and not `asking`.

* Draw with **inline vector shapes in the retained scene**: `gpui::svg().data(BYTES).with_timed_transformation(
  TimedTransformation::new(period).from(..).to(..))` (`gpui/crates/gpui/src/elements/svg.rs`, example `svg_animation.rs`).
  It is painted once and moved by the window without rendering any view again, which is the only way here: an animation
  frame requested inside the chat (`with_animation`, `request_animation_frame`) marks the chat and all its parents dirty and
  renders the transcript every frame. No image file, no emoji, no icon-font glyph.
* Three to five layers of tongues over the track (deep red, orange, yellow, a pale core), scaling, swaying and fading
  around their foot; embers that rise and fade; a glow behind the thumb. `TimedTransformation` has no phase: vary the
  periods (0.5 to 1.3 s, no common multiple), use `alternate()` for tongues, and swap `from` and `to` in every other one.
  It scales around the centre (add a translation to keep the foot still) and a shape stays clipped and ordered by the bounds
  of its `from` pose: make `from` the larger pose or keep the motion inside it.
  Colours chosen per appearance (dark: bright on the surface; light: deeper, with a thin dark edge) so that the thumb, the
  track and the word "Pragma" stay readable. Cap with `with_max_fps(30)`.
* It runs only while painted on Pragma and the window is active: the control observes window activation and draws the
  static form in an inactive window. Static form (also for `cx.reduce_motion()` and `ReduceEffects(true)`): the same
  layers at rest, no animated sprite in the scene.
* `asking`: embers and glow only, no tongues.
* Flames never change the control's size, never take the pointer, are clipped to the control's band plus 10 px above.

## 7. The terms (D shows them; the words are `StoreState::pragma_terms`)

Choosing Pragma stores nothing. With `settings.ask` a panel opens at the slider (or the chip): `title`, `lines`, a checkbox
`PragmaTerms::DONT_ASK`, buttons `CANCEL` and `ACCEPT`. The slider is `asking`. Accept: `set_effort(id, "pragma")`, and
`set_pragma_ask(false)` when ticked. Cancel, Escape, a press outside, another room or the agent going away: the thumb goes
back, nothing is stored (the tick neither). Focus starts on Cancel; Tab cycles; Return presses the focused button. The panel
uses the composer's `popover` and scrolls in a small window. With `ask` off Pragma is stored at once.

> **Turn on Pragma for @atlas?**
> For real work @atlas plans in phases and starts a swarm of agents for each one: up to 8 at a time and up to 40 in one workflow. Every agent has a context of its own and uses tokens of its own.
> The agents run on Opus 5.6 (Claude Code), a copy of @atlas's own model. Their work counts against the plan you are signed in with.
> A swarm can use up a plan's limits or cost a lot. Your spend caps and usage limits still apply.
> To stop: Cancel on the running workflow in the chat. Moving the slider back starts no new swarms.

(Line 2 by case: a preset says "the model chosen in Settings"; "It costs $0.6 in and $2.2 out per million tokens, billed
to your API key."; "That model is free to use."; "Its price is not known here." Line 3 on an API key: nothing is counted for
a model without a price, unless OpenRouter says what each request cost. Then it does not promise a pause but says "What it
costs on that model cannot be counted, so neither a budget nor a spend cap stops it.")

The picker changes only the model of an agent on Pragma. mlcd keeps Pragma, or turns it off for a model that cannot call
tools and says so in the room.

Every other GUI place that can set Pragma (the picker, the dialogs that create and edit agents) shows the same terms before
it stores it, unless `ask` is off or the agent already is on Pragma.

## 8. Seeing it: the workflow strip (D)

In the orchestrator's chat, first among the notes above the composer, while `StoreState::running_workflow(agent)` is some,
and until dismissed for one that finished while the chat was open. Data: `Event::WorkflowChanged` and `ListWorkflows` on
every (re)connect (done in the store).

* Collapsed, one line: name, "Phase 2 of 3: build", "5 of 9 tasks", elapsed time, Cancel (`chat-workflow-cancel`, asks once:
  "Stop the workflow? Its agents stop; what they committed stays."), a chevron. `waiting` replaces the phase text, in
  warning colour, with its `text`; a wait for a `merge` keeps the ordinary colour, because an agent settles it.
* Open: the phases with their tasks, each with a state glyph, name, effort, time, a one-line summary or error, and the
  worker's room one click away (`TaskStatus::agent` → `StoreState::agents[..].room` → `select_room`).
* The clock ticks at most once a second, and only while running and visible. The list scrolls through `mlc_ui_kit::scroll`.
* A worker's own chat shows "Works for @{orchestrator}: {workflow}, {task}" as one line with a link back.

## 9. Packages

| | owns (nobody else edits these) | must test |
|---|---|---|
| **A engine** | `mlc-daemon/src/{workflow.rs, workflow/**, spawn.rs, merges.rs, fire.rs, quiesce.rs, resume.rs, lib.rs, core.rs, server.rs}`, `tests/workflows*.rs` | §4 with `custom:mock` and scripted backends: two phases where phase 2's worker sees phase 1's file; at most `max_parallel` at once; one report, no relay per worker; a conflict waits, is decided, goes on; abandoned merge; `FAILED:`; no finish → nudges → failed; stop_all and continue; cancel mid-phase; fired, removed, turned off worker and orchestrator; live limit, online cap and quiesce waited out; hold and resume; restart mid-phase, mid-merge, before the report (nothing twice); refusals of §4.2; nothing lost with uncommitted edits; `WorkflowChanged` only to `pragma.v1`; preset model used, unusable preset refused |
| **B effort, prompt** | `mlc-agent/**`, `mlc-claude-code/**`, `mlc-adk/**`, `mlc-providers/**`, `mlc-daemon/src/{pragma.rs, tuning.rs, manage.rs, agents.rs, handlers.rs, env.rs, fork.rs}`, `mlc-daemon/tests/pragma.rs` | §1–§3: per provider and dialect the body never contains "pragma" and carries the strongest level; `claude` argv has `--effort max`, ADK env `high`; model change, fork, restart keep Pragma; each `Block`; notice texts; prompt block chat / Claude / ADK, byte-identical without; session restart on on/off; tool list on/off; tool texts; child never on Pragma |
| **C slider** | `mlc-ui-kit/src/{effort_slider.rs, effort_fire.rs}`, `mlc-ui-kit/tests/effort_slider.rs`, the kit's gallery example | drag = one choice, keys, blocked and disabled stops, `asking`, thumb goes back when `selected` does not change, bounds with 1..9 stops, no re-render of the parent view while burning (render counter), static when inactive or reduced |
| **D chat** | `mlc-ui-chat/**`, `mlc-ui-state/src/{workflows.rs, mock/workflows.rs}` | §5, §7, §8 on the mock: every row of the table; the question's four ways out; refusal puts the thumb back; chip and slider through `sweep`; strip follows events, survives a reconnect, cancel, room link; `perf.rs` stays green on Pragma |
| **E settings, dialogs, CLI** | `mlc-ui-app/**`, `mlc-ui-nav/**`, `mlc-cli/**`, `mlc-ui-state/src/{pragma.rs, agent_settings.rs, mock/manage.rs, mock/seed*, mock/capabilities.rs}`, `mlc-ui-state/tests/pragma.rs` | below |

`mlc-protocol` and this file are frozen; a needed change is a request to the architect. A and B meet in
`pragma::worker_model` / `is_on` (B owns, A calls) and `workflow::offered` (A owns, B's `env.rs` calls).

**E in detail.** Settings, page "Agents & context", section "Pragma": *Agents' model* ("Same as the agent" or a chosen model,
with the list the helper rows of the Models page use, only models that can call tools; a stored model that is not usable
now shows a warning), *Agents at once* (1 to 16, slider), *Ask before turning Pragma on* (switch), and the line "The agent on
Pragma chooses how hard each of its agents thinks." An mlcd without `pragma.v1`: no section. Dialogs (`forms.rs`):
`effort_view` lists Pragma last where the daemon has it, disabled with the block's reason; `retarget_effort` and
`resolved_effort` keep it; saving it asks with the same terms. Agent rows, status and tree say "Pragma". The mock's
`update_agent` refuses a blocked Pragma like mlcd. CLI: `mlc agent set @x --effort pragma` (after checking `pragma.v1` and
`pragma::block`; prints the terms' facts in two lines, no prompt, because it was typed), `--effort` help and `choices_text`
list it, a switch of the model keeps it; `mlc workflow start <file> [project] --agent @x` (without it: the one agent of the
project that is on Pragma, else an error that names the flag; a field the contract does not know, `workflow::fields`, is
refused with its place, like in `run_workflow`); `workflow show` / `ls` print `waiting`, the worker model and
the notes. No banned word in a command name (`tests/porcelain_terms.rs`).

After all five: decisions for `docs/DECISIONS.md` and the crate sections of `docs/ARCHITECTURE.md` are the integrator's.
