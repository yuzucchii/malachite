# Pragma: an effort level that runs groups of agents in phases

**Built and in use:** the effort level "Pragma", its slider with fire, its settings and terms, the workflow card, the CLI. The engine
that runs a workflow is described in `docs/specs/pragma-engine.md`.

**Planned, no code yet:** the list in `pragma-engine.md` §15.

The code cites the section numbers. Words: the **orchestrator** is the agent on Pragma. A **workflow** is one `run_workflow` call:
**phases** in order, each with tasks. A **worker** is an agent with one task.

## 1. The value

* `AgentSpec::reasoning_effort = "pragma"` (`mlc_protocol::PRAGMA`; test with `is_pragma(Option<&str>)`). It is a level of the harness,
  not of a model: `ReasoningCaps` never lists it.
* For the model it means the strongest level it has. `reasoning::request_effort(stored)` turns it into `"max"`, and
  `ReasoningCaps::resolve` maps that to what the model offers. A model with a switch only gets "on", one that cannot reason gets nothing.
* **Every place where a stored effort becomes a request goes through `request_effort`.** No request, argument, environment or
  prompt variable contains the word.
* **It stays stored.** Spawning, changing, copying an agent and changing its model keep it (`tuning::normalize_effort`). It ends when
  the owner chooses another level, or when the new model cannot call tools (§2).
* Capability `pragma.v1`. Without it in mlcd, the app and `mlc` neither offer nor send Pragma.

## 2. Who, and the settings

`mlc_protocol::pragma::block(spec, meta, tools, spawn_on) -> Option<Block>` is the one rule; `Block::reason()` is the one wording:

| `Block` | When | Reason |
|---|---|---|
| `Coordinator` | `@chordinator` | @chordinator hands work to other agents and cannot run a swarm itself: turn Pragma on for a worker agent. |
| `Spawned` | another agent started it | An agent that another agent started cannot be on Pragma. |
| `NoTools` | `ModelCaps::tools == Some(false)` | This model cannot call tools, so it cannot run a swarm. |
| `SpawnOffForAgent` | `tuning.spawn == Some(false)` | This agent may not spawn agents, and Pragma is made of spawned agents: allow it in the agent's settings first. |
| `SpawnOff` | spawning is off for all | Spawning agents is turned off for every agent (agents.spawn.enabled), and Pragma is made of spawned agents. |

In mlcd (`crates/mlc-daemon/src/pragma.rs`):

* Asking for Pragma where it is blocked is refused with the reason; nothing changes. The slider shows the same reason before.
* A new model that cannot call tools goes through, Pragma goes off, and the room says so. The same when spawning is turned off
  for this agent.
* When spawning is turned off for everybody later, the value stays stored. Until spawning is on again the agent runs like any
  other, and the slider's last stop is closed with the reason.
* `spawn_agent` and `run_workflow` cannot ask for `effort: "pragma"`, and no child inherits it.

```sh
mlc agent set @wid --effort pragma
mlc agent set @wid --effort default
```

Settings (Settings → Agents & context → Pragma, or `mlc setting <key> <value>`). The numbers and their limits are in
`pragma-engine.md` §10.1.

| Key | Value | Not set |
|---|---|---|
| `agents.pragma.model` | `null` or `{"provider": …, "model": "<id>"}` | a copy of the orchestrator's model |
| `agents.pragma.max_parallel`, `max_agents`, `budget_usd`, `review_rounds`, `builds` | numbers | 40, 300, 50, 3, from cores and memory |
| `ui.pragma.ask` | `true`, `false` | `true`: ask before turning it on |

```sh
mlc setting agents.pragma.max_parallel 12
mlc setting agents.pragma.budget_usd 20
```

**The workers' model** (`pragma::worker_model`). A chosen model that cannot be used now (no key, unknown, no tools) is an error that names the
setting; no other model is taken instead. With a chosen model a `model` named for a task is not used, and a note says so. An agent
that makes media is started as asked. Key and route are the orchestrator's only on the same provider.

## 3. The prompt block and the tools

The block is `crates/mlc-agent/prompts/pragma.md`. It is added **last**, in every preset, for chat agents and Claude Code. Everything before it
is byte for byte the prompt without Pragma, so the cached part stays valid.

Claude Code and ADK sessions:

* Their prompt is fixed at the start. Turning Pragma on or off restarts the session before the next turn. A session that is resumed
  gets the block once in front of its first message.
* While Pragma is on, and for every worker, Claude Code runs without its own `Task`, `Agent` and `Workflow` tools: there are no agents the owner cannot
  see.

`run_workflow`, `steer_workflow`, `workflow_status` and `cancel_workflow` are offered to an agent on Pragma, and to one whose workflow still
runs.

## 4. Starting and ending a workflow

### 4.1 Where it is

`crates/mlc-daemon/src/workflow.rs` and `workflow/`. One tokio task per running workflow. The record is the setting `workflow.<id>`, the plan
`workflow_spec.<id>`. The last 50 ended records of a project are kept.

### 4.2 Starting: what is refused, in this order

1. mlcd restarts for an update.
2. The agent is not on Pragma.
3. The plan is not complete (`WorkflowSpec::validate`): all faults at once, each with what a good one looks like.
4. A workflow of this agent still runs. One at a time.
5. The workers' model cannot be used (§2).
6. The orchestrator has uncommitted files: workers start from its last commit and would not see them.
7. A merge into its branch waits for decisions.

A person starts one from a JSON file. A misspelt field is refused with its place and the right names.

```json
{
  "name": "tidy",
  "goal": "Everything the README leaves out is listed",
  "phases": [
    {"name": "look", "goal": "Every gap in the README is known", "tasks": [
      {"name": "readme", "goal": "It is known what the README leaves out",
       "task": "Read README.md and the folder src. List what a new user must know and does not find there. Change nothing.",
       "acceptance": "A list with the file and line of every gap", "writes": []}
    ]}
  ]
}
```

```sh
mlc workflow start wf.json --agent @wid
mlc workflow ls
mlc workflow show <id>
mlc workflow pause <id>
mlc workflow limit <id> --at-once 4 --budget 20
mlc workflow resume <id>
mlc workflow cancel <id>
```

### 4.3 While it runs

States, starting, checks, reviews, merging and failures: `pragma-engine.md` §3 to §7. A worker has the orchestrator's permission mode and cannot start agents. When its
task is over it is turned off; its room, history and branch stay.

**Cancel** (the owner, the orchestrator, or because the orchestrator was removed): turns are cut, nothing starts or merges any more, open tasks
are cancelled. What a worker had not committed is committed on its own branch. Neither taking the orchestrator off Pragma nor turning
it off ends a workflow.

**The report** is one message in the orchestrator's room at the end, and it wakes the orchestrator, also from off. It names every task, what was not merged and
where it is, open and given-up defects, what nobody checked, and what is not counted in the cost.

### 4.4 Waiting

`WorkflowStatus::waiting` says why nothing moves: a merge, the owner, a limit, no room, the plan, the provider. Nothing runs out while the
owner sleeps (`pragma-engine.md` §8, §10.4).

### 4.5 Restart

Workflows go on where they stopped: `pragma-engine.md` §11.

### 4.6 On the wire

`Event::WorkflowChanged` goes only to connections that know `pragma.v1`. Requests: `StartWorkflow`, `SteerWorkflow`, `CancelWorkflow`,
`ListWorkflows`.

## 5. The slider in the message box

`crates/mlc-ui-kit/src/effort_slider.rs` is the control, `crates/mlc-ui-chat/src/chat/composer/effort.rs` uses it.

| | |
|---|---|
| Stops | `mlc_protocol::pragma::effort_stops`: the levels of the model, then Pragma apart from them. A model that does not reason has "Standard" |
| Where | left of the model button. Without room: a chip that opens a panel with the slider |
| Which agent | the one the message goes to; none: no slider |
| Not named | a hollow thumb: "The model's own default" |
| Drag, click, keys | the thumb jumps from stop to stop. **Only the level it rests on is stored**, once, when the button goes up or 400 ms after the last key |
| Refused | the thumb goes back and mlcd's sentence is shown |
| Not connected, old mlcd | disabled, with the reason |
| Screen reader | a slider "Effort" with the level's name; the reason of a closed stop is read |

The model picker and the dialogs that create and edit agents have "Pragma" as the last level too.

## 6. The fire

`crates/mlc-ui-kit/src/effort_fire.rs` paints it: a picture that depends only on time and strength, about 30 frames a second, no image file.

* It is a view of its own, beside the cached chat (`EffortFire::layer`). A frame of the fire does not build the chat again.
* It ticks only while something burns and the window is active. With reduced motion it stands still.
* While the question of §7 is open it is small.
* Flames reach about 34 px above the track, take no room in the layout and no mouse events.

## 7. The terms

Choosing Pragma opens a question first (unless `ui.pragma.ask` is off). Nothing is stored before "Turn on Pragma". Cancel, Escape, a click
outside or another room put the thumb back. The words are `StoreState::pragma_terms`: how many agents, on which model, who pays, what stops the cost, how to
stop. When the price of the model is not known, it says that neither a budget nor a spend cap can stop it.

`mlc agent set … --effort pragma` prints the terms in two lines and does not ask, because it was typed.

## 8. The workflow card

`crates/mlc-ui-chat/src/chat/workflow_card.rs`: above the message box of the orchestrator's chat while its workflow runs. What it shows: `pragma-engine.md`
§12. A worker's chat has one line that says whom it works for, with a link back.

## 9. Tests

| What | Where |
|---|---|
| The value, who may be on it | `crates/mlc-protocol/src/pragma.rs`, `crates/mlc-daemon/tests/workflow_e2e.rs` |
| Prompt and tools | `crates/mlc-agent/src/preset.rs`, `cargo test -p mlc-agent --lib` |
| Slider, terms | `crates/mlc-ui-chat/src/chat/composer/effort_tests.rs`, `crates/mlc-ui-chat/tests/model_picker.rs` |
| Settings | `crates/mlc-ui-app/tests/pragma_settings.rs`, `crates/mlc-ui-state/tests/pragma.rs` |
| Card | `crates/mlc-ui-chat/tests/workflow_card.rs` |
| CLI | `crates/mlc-cli/tests/workflow.rs` |
| Engine | `pragma-engine.md` §14 |
