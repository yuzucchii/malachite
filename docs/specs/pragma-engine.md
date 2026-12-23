# Pragma's engine: big swarms, complex plans, proved results

**Built and in use:** everything up to §14. **Planned, no code yet:** §15.

Who may be on Pragma, the settings of the model, the slider and starting a workflow are in `docs/specs/pragma.md`. The code cites the
section numbers.

## 1. Five decisions

1. **"Done" means proved and merged.** A task is done when its agent has reported, its check has passed, its review holds
   and its work is on the orchestrator's branch. Until then it runs, and says how far it is.
2. **Nobody's "done" counts until an agent that did not do the work has tried to prove it wrong.** Agents that look report
   findings with evidence, never a verdict. Who did the work claims, the next fresh agent rules.
3. **What is mechanical the engine tries again, what passes by itself it waits for, what needs a brain it asks.** One
   failed agent never ends a swarm, and nothing runs out while people sleep.
4. **The orchestrator stays in the loop and is woken only when it is needed:** a phase it has to write, a task to decide, a
   plan an agent calls wrong, a merge nobody else could settle, the end.
5. **The number of agents is a ceiling.** How many really run follows this Mac's memory, disk and cores and the provider's
   answers, and the owner is told why it is fewer.

Words: the **orchestrator** is the agent on Pragma. A **task** is one agent with one goal; its agent is a **worker**. The
engine adds **checkers** (one task's work), **reviewers** (the whole result) and **fixers**. A **finding** is a defect with
evidence, `F1`…; a **requirement** is one demand of the owner, `R1`….

## 2. The plan

`mlc_protocol::workflow`. A model writes it with `run_workflow`, a person as a file for `mlc workflow start`.

| field | on | meaning | left out |
|---|---|---|---|
| `requirements` | workflow | the owner's words, one demand per entry; every agent gets them, the last review rules on each | none; the report says nobody held the result against them |
| `context` | workflow | what every agent is told before its task | nothing |
| `phases[].tasks` | phase | what runs at the same time | **the orchestrator writes them when everything before has ended** (never the first phase) |
| `review` | phase | fresh agents attack each task before its work is merged | no review of single tasks |
| `review` | workflow | fresh agents attack the whole result after the last phase | the default one, when anything was merged; `rounds: 0` for none |
| `needs` | task | tasks or phases that must have ended, merged | every earlier phase; `[]`: nothing |
| `each` | task | one agent per entry, `{item}` in goal, task, acceptance, writes, check | one agent |
| `each_from` | task | one agent per item another task (all its agents) reports | — |
| `writes` | task | files or folders only this task changes; `[]`: it only reports and is never merged | not said, nothing is concluded |
| `check` | task | a command mlcd runs in the agent's copy; exit code 0 | "not checked" |
| `effort` | task | how hard its agent thinks | `high` |
| `on_failure` | workflow | what a task that failed for good does: `ask`, `continue`, `stop_all` | `run_workflow`: `ask`; a file: `stop_all` |

* `WorkflowSpec::validate` names everything that is wrong at once, with what a good one looks like: thin goals, tasks,
  acceptance; names; limits; `needs` that name nothing, themselves or something later; tasks that wait for each other; two
  tasks that can run at the same time and own the same file; a `check` that would hand a list entry to a shell unquoted.
* `WorkflowSpec::expand` turns `each` into plain tasks named after their entries (`handler-orders`), `of` the task they
  were. The tool does it before the daemon sees the plan; `begin` does it again for files (it changes nothing twice).
* The plan of a running workflow **lives**: items, checkers, reviews, repairs and what the orchestrator changes are added to
  it. Spec and status always hold the same phases and tasks (`graph::follow`). The daemon stores the spec under its own key
  again whenever it changed, before the record.

## 3. The life of a task

`TaskStatus {state, step}`:

```text
                     needs met, room                 reported                 proved            merged
Waiting ───────────► Running/Work ───────────► Running/Check ──► Running/Review ──► Running/Merge ───► Done
   ▲  │ a need is lost      ▲ ▲   ▲                  │ red            │ findings         │ conflict
   │  ▼                     │ │   └── same agent ────┘ (2 times)      │                  │ (2 times)
   │ Skipped                │ └────── same agent ─────────────────────┘ (rounds - 1)     │
   │                        └──────── same agent, on its own branch ─────────────────────┘
   └── a fresh agent (once) ◄── fault ──► Failed + ask ──► retry: Waiting │ accept: Running/Merge │ skip: Skipped + waived
```

| step | what happens | leaves by |
|---|---|---|
| `Work` | its agent works, or repairs | `finish_task` → `Check` (a checker or reviewer: → Done); a fault → §6 |
| `Check` | mlcd compares the branch with where it began and runs `check` | green → `review::after_check` (`Review` or `Merge`); red → `Work` with the output |
| `Review` | checkers look (§7.1) | holds → `Merge`; findings → `Work`; findings stand after the last look → §6 (`Refuted`) |
| `Merge` | waits for its merge, or combines (§5) | merged, or `reports_only` → Done |

`note` says it in words for people. `summary` and `error` in the status hold the first 300 characters (`MAX_STATUS_TEXT`),
because the whole status goes to every client; the full report stays in the record (`Run::report`) and in the room.

**Work that goes back** (a red check, findings, a conflict) waits for a place like a task that starts: `TaskStatus::queued`, shown
as "Waiting" with the note "waits for a place, then repairs its work (1 of 2)". Its agent is told when there is one.
An agent that was stopped in the middle of its work (a pause, a restart, a provider that broke off, a limit that was lowered)
waits the same way, with its conversation kept (`Record::stand`), and is told to go on when there is a place. Of these, who
had a place last goes first: a restart gives nobody the place of another. One that is turned off meanwhile is not brought back.

**The limit of agents at once is never exceeded, whatever wakes them**: `run::start` gives out every place. When the owner
lowers it, agents finish the turn they are in, then those above it wait. A usage limit that ends wakes nobody without a place
(`workflow::stands`): what it owes the agent is handed over when it gets one, and so is the owner's answer to a card of an agent
that waits, or whose workflow is paused. Only a message is answered at once, places or not: with it the agent is told that its
task stands still, that it answers now and goes on when it is told to (`workflow::aside`, `swarm::STANDS_STILL`). That turn
counts as one at work, so nobody else starts for it. When it ends its task in that turn, its report is checked and kept like any
other (`Record::may_report`); a finish that only answered the owner is none, and it reports again when it has a place.

**Settled** = ended and nobody has to decide (`TaskStatus::is_settled`). Whatever waits for a task waits until it is
settled. A **need** is met when all of it is settled and at least one is done, or all of it was waived, or it is a review or a repair the engine added; otherwise it is lost when all
of it is settled and nothing is done. A failure travels only along needs: a task whose need is lost is `Skipped` with the
reason. A phase in which nothing started stays `Waiting`; the phase ends `Done` when something of it is done.

## 4. What starts when

`graph::settle` after every change, then `graph::ready(spec, status, hold)` in this order: checkers, then fixers and
reviewers, then the plan in its order. Before all of them come agents that were stopped in the middle of their work,
2 s apart, then those whose work went back to them (§3). Finishing begun work
comes before starting new work.

* **Lists.** `graph::due_templates`: the task `each_from` names has ended completely. Its agents' `items` go to
  `graph::count_out`: the same thing twice is one item, no item is work done, what finds no room is named in a note. The
  agents take the place of the template; whoever needs the template needs all of them. A list that was never made is not an
  empty one: when no source is done, or none of them gave a list (its result was accepted without one), the template is
  `Skipped` and waived, with the reason. `steer_workflow` refuses new `phases` with an `each_from` on a task that is done without a list.
* **Where a copy starts.** Workers, fixers, reviewers: the orchestrator's branch as it is at that moment. A second agent that
  goes on from the first one's work: that branch, once what the first one had not committed is on it. A checker: the branch of the work it looks at. So a task surely sees what
  it needs, and may see other finished work; it never sees work that still runs.
* **Hold.** Nothing of a phase that has not begun starts while an agent's `replan` is unanswered (`Questions::hold`), or
  while the orchestrator is in a turn (at most 10 minutes): the owner may just have changed the request.
* **How many.** `min(spec, setting)` workers, or the number the owner gave this workflow, and `room()` (§10) says yes. Counted are tasks whose agent works or combines; one that waits
  for its check, its review, its merge or a place takes no slot.

## 5. Merging

A branch is merged as soon as its task holds, one merge at a time per workflow, never in one heap at the end of a phase.
Tasks in `Merge` go in plan order.

1. `reports_only` (a checker, a reviewer, `writes: []`): nothing is merged. If it changed files all the same, a note says so
   and names the branch.
2. The worker's branch into the orchestrator's. Landed or nothing to bring: Done, and what it changed is in `changed`.
3. **Conflict: whoever comes second combines, on its own branch,** because it knows its change and still has its context. The
   waiting merge is given up at once (nobody is asked), the orchestrator's branch is merged into the worker's, and the worker
   gets `swarm::conflict`. It decides the files, finishes that merge, runs its check and reports again; then `Check` runs
   again and the merge is tried again. Other tasks go on merging meanwhile. Two rounds. `Run::bringing` is written before the
   newest state is brought in: when mlcd stops before the outcome is written down, the check runs on both together all the same.
4. After two rounds, or when the worker is gone: the merge waits for the orchestrator (`merge_conflicts`,
   `finish_merge`, two reminders, then the owner). It holds up only what needs this task.
5. Refused (not a conflict): again after 30 s and 2 minutes, then a question (`NotMerged`).

The orchestrator's uncommitted edits are never touched. A late finish of a worker that was given more to do is merged
too. What is on a branch and was not merged is named in the report.

## 6. When something goes wrong

Nothing here costs a try: a provider's limit (the account's hold), a provider that does not answer (§10.4), a
restart, a sleeping Mac, a pause, a turn that ended because its steps were used up while the agent got further.

| fault (`TaskFault`) | first | then (`faults::next_step`) |
|---|---|---|
| `CheckFailed`, `NoChange` | the same agent gets the output, twice (`MAX_FIXES`) | a fresh agent from the orchestrator's branch, one effort level higher, told why |
| `Crashed` | the same agent is brought back after 20 s | a fresh agent on the same branch, told why |
| `NoReport` | two reminders while nothing moves; "go on" as often as it gets further, 40 turns at most | the same |
| `Silent` (20 min awake without a sign of life; 45 min in `delegate`), `Looping` (6 equal calls, no edit between; or 6 reports that `finish_task` refused, in whatever words) | its turn is cut and it is told what was seen | the same |
| `GaveUp` ("FAILED:"), `Refuted` (findings stand) | — | a question: a second agent would not know better |
| `NotStarted` | again after 30 s, 2 min, 10 min | a question |
| `NotMerged` | §5 | a question |
| `Stopped` (the owner stopped it or turned it off) | — | that task waits for the owner; the others go on |

A task gets two agents by itself (`AUTO_AGENTS`), a workflow `max(3, tasks / 3)` second agents in all (`spare_agents`).
Three tasks of a phase that fail alike while nothing of it is done have one cause (`faults::shared_failure`): no more second
agents, no more starts in that phase, one question about the cause. After that `on_failure` decides: `ask` asks, `continue`
gives up (and merges what only findings stand against), `stop_all` ends the rest. Checkers, reviewers and fixers never ask:
what they did not do is said in the report. What a repair claimed that was given up is void: those defects are open.

What was seen of an agent counts only while it still has the task (`Record::has`): a Retry meanwhile is not undone by it. An agent
that is replaced and cannot be turned off is tried again every 30 s; the next one starts after that, and `waiting` names it.

Before an agent is turned off for any reason but Done, what it had not committed is committed to its own branch.

## 7. Reviews

`workflow::review`, all pure: `step` for the tasks in `Review`, `close` when everything has ended, `Ledger` for the findings.

**What an agent reports** is data in `finish_task` (`TaskForm`, fixed for the agent's life because Claude Code reads its
tools once): `findings` {title, where, evidence, severity}, `answers` {id, status, evidence}, `items`, `replan`. mlcd checks it
while the call runs (`TaskForm::check`): evidence of at least 20 characters, every given id answered, no second refutation of
what a fresh agent confirmed. A refusal says what is missing, in the same turn. An agent that looks and has made no other call
in this turn is refused: "You have not opened a file or run a command: what you report is what you saw yourself."

**The ledger.** open → claimed (its author says fixed or not real) → fixed | refuted (a fresh agent says so) | open again; or left
out, when the task it is about is skipped, stopped or given up: it is no defect of the result, and nobody rules on it or repairs it. A
blocker stands while it is open. A claim settles nothing: a blocker that is only claimed is never merged as proved. When
another agent takes the task, the claims of the one before it are void, and who repairs in the place of another gets the same
findings. The same defect in the same file is one finding, of one task: two tasks that fail alike have one each, and only who looks
at the whole result finds one of a task again. One that is found again after it was
settled is open again. One that was still there twice after a repair gets no more agents. 20 findings per report, 200 per
workflow. A requirement is an item that is open until a fresh agent has seen it met.

### 7.1 One task (a phase with `review`)

Look 1: one checker per angle (default `TASK_ANGLE`), on the worker's branch, with the task, its report and the diff as
`WORKFLOW_CHANGES.diff`. No blocker: merged. Else the **same worker** gets the evidence (`View::send_back`) and answers each
finding; then fresh checkers of the angles that found something look again. At most `rounds` looks (3), and never an unseen
repair at the end. A checker failed that had to rule on a proved blocker: others look again while there are rounds and
agents, and then it stands (§6, `Refuted`). Every checker failed and nothing was proved: merged and marked "nobody could look at
it"; only some of them: it holds, and a note says so. A task that is retried or skipped ends the looks at its old work.

### 7.2 The whole result

When every phase has ended well and something was merged, `close` adds the phase `review`: one reviewer per angle (default
`RESULT_ANGLES`: use it like the owner; break it) and one that rules on every requirement not yet shown to be met. What stands
goes to the phase `repair`: at most 8 fixers, grouped so that no two share a file, unmet requirements on their own. Their work
is checked and merged like any other. Then `review-2` with new agents, until nothing stands or the rounds are used up. When who
had to look at a repair failed, new ones look, as long as there are rounds. What
still stands heads the report as OPEN; what is only said to be fixed is named as that.

Efforts: checkers `xhigh`, reviewers `max`, fixers `high`, or `max` for what came back. The owner's `review_rounds` caps both;
0 turns them off, and a note that starts with `review::REVIEWS_OFF` says so. When `max_agents` is reached the rest is marked "not looked at", never "passed".

## 8. The orchestrator and the owner

**Questions** (`steer::Questions::of`): tasks to decide, the phase to write, plans called wrong. One message
(`swarm::View::ask`) for all of them: sent when the orchestrator is at rest and 20 s have passed since the first new one, or at
once when nothing else runs. Its id is saved before it is posted, like the report's. It says what was done since the last
one, what failed and why with the output, what stands, what is still planned, and how to answer. Everybody else goes on.

**The answer** is `steer_workflow` (`Steer::apply`, which changes the plan or nothing): `decide` (retry with words, accept,
skip), `phases` (replaces every phase of which nothing has started; `[]` ends the plan), `context` (for everybody who starts
later), `review`. It works at any time, not only when asked. Words of a retry go into the task, so the next agent and a restart
have them. The orchestrator's uncommitted edits or a merge that waits refuse a call that starts agents, like `run_workflow`
(not a decision of the owner: he may not know of them). An answer covers what the question named: a `replan` that an agent
called meanwhile stays, and is asked next. A task can be decided while a phase is still to be written; the tool's answer then
says that the phase is still due.

No answer when its turn has ended: two reminders, then the owner is asked (`TaskAsk::owner`, `waiting: owner`). It never runs
out. A turn that its provider did not answer is no turn without an answer: the same message (also the reminder of a merge
that waits) is handed over again at the pace of §10.4, and `waiting: provider` says so. A goal on the orchestrator does not nudge it while its workflow runs.

**The owner** (`Request::SteerWorkflow {id, action}`, `WorkflowAction`): pause, resume, how many at once, the budget, the same
three decisions for a task, and Cancel. A decision by the owner counts like one of the orchestrator, for
that task: a phase that is to be written and a plan called wrong stay the orchestrator's to answer. The workflow does not end while a
`replan` is unanswered, also one of the last agent; when the orchestrator does not answer it, the plan goes on as it was and a note says so.

* **Pause** cuts every turn, starts, merges and asks nothing, keeps everything, survives a restart. **Resume** has
  everybody who worked wait for a place (§3), and they go on 2 s apart. Paused by itself: over the budget (`Budget`; raise it or remove it, then it goes on),
  a key or sign-in that does not work (`Setup`), less than 5 GB of disk (`Disk`, goes on by itself above 10 GB).
* **One reason at a time.** The owner's pause takes the place of `Disk` only: the others wait for him anyway, and say what
  they need. A Resume that is refused leaves what refused it as the reason. A budget that is raised while the disk is full is
  raised, and the workflow waits for the disk.
* What agents without a known price cost (`usage::unpriced`: a key, no price in the catalog, none in the answers) is not in the
  sum: a budget cannot stop them, and a note says so. The terms say it before Pragma is turned on.
* A worker the owner writes to answers him; its task goes on, and a `finish_task` that answers him does not end the task.

## 9. The words

`mlc-agent`: what the orchestrator is taught is `prompts/pragma.md`; what tools say is `tools/workflow.rs` and
`tools/finish.rs`; everything the engine says is `swarm.rs` with `prompts/swarm.md`. mlcd fills a `swarm::View` from the record and
writes no sentences for agents of its own.

| to | text |
|---|---|
| a new agent | `View::brief(task, takes_over)`: requirements, context, its task, who was there before it, what was done before it, how to work, look or repair |
| the same agent | `View::send_back`, `check_failed`, `conflict`, `looped`, `NO_CHANGE`, `CONTINUE`, `NUDGE`, `GO_ON`, `NOT_YOUR_TASK`, `POSTS_OVER` |
| the orchestrator | `View::ask`, the merge reminder, `View::closing` |

Reports are passed on in full (2,000 characters each) up to 8 of them; more are one line each, failures first, 16,000
characters in all, with where to read them whole. An agent of a list gets its item and the report it came from. The closing
report and a question have at most 24,000 characters; summaries shrink first, then lines go from the middle.

## 10. Limits and resources

### 10.1 Numbers

| what | default | range | setting |
|---|---|---|---|
| agents of one workflow at once | 40 | 1–64 | `agents.pragma.max_parallel` |
| agents of one workflow in all, reviews and second tries included | 300 | 10–1000 | `agents.pragma.max_agents` |
| dollars on API keys before it pauses | 50 | above 0; `null`: no limit | `agents.pragma.budget_usd` |
| looks of a review | 3 | 0–5 | `agents.pragma.review_rounds` |
| builds at once | from cores and memory: 2 on this Mac | 1–32 | `agents.pragma.builds` |
| agents a plan may ask for / phases | 200 / 20 | | — |
| agents of all workflows at once | 64 | | — |

The budget field of Settings writes a typed amount a second after the last key. Deleting passes amounts nobody means ("50" and
"5" of "500"): what it leaves is written on Return or when the field is left, and an empty field changes nothing.

`PragmaSettings::read` reads them, `pragma::check_setting` refuses what would not be read as meant. A subscription costs
nothing here: `AgentSpend` books only money the owner pays.

### 10.2 Room: before every start

A workflow of which nothing runs may always start one agent when 3 GB of disk are free. Else, in this order, the first that says no
is the reason in `pace` ("18 of 40 at once: this Mac has no memory for more."):

1. 64 agents of workflows run already.
2. The ramp: 8 at first, 8 more every 10 s without a limit. When an agent runs into a rate limit: half of those working
   (at least 2), and no start for 30 s.
3. Less than 15 GB of disk free. Build dirs of agents whose task is settled go first.
4. Memory: `kern.memorystatus_vm_pressure_level` is not 1, or what is free (`kern.memorystatus_level` percent of the RAM) is
   less than 3 GB + the cost of this agent and of those started in the last 20 s (400 MB for a CLI, 40 MB for an API model).

Readings are kept for 2 s; one that cannot be read says yes. Tests give readings of their own (`DaemonConfig`).

Agents of a running workflow count neither against `agents.max_online` nor `agents.spawn.max_live` nor `max_children`, turn
nobody off and are turned off by nobody but their workflow: `room()` and the settings above are their limits.

### 10.3 Builds and sub-zero

* **Build slots**: `max(1, min(cores / 4, (RAM - 4 GB) / 5 GB))` for heavy commands (cargo, rustc, xcodebuild, swift, make, ninja,
  cmake, go, gradle, mvn, tsc, npm/pnpm/yarn/bun builds, tests and installs) of workflow agents, run by `bash` or `run_code`, their checks included. The
  wait comes before the command's timeout, shows as `note` ("waits for its turn to build") and counts as a sign of life. A chat agent waits in
  `DaemonEnv::exec`, Claude Code in the answer to its permission request. Other agents of the owner never wait.
* Workflow agents build with `CARGO_BUILD_JOBS` = cores / slots, `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_DEV_DEBUG=0` (the last two
  from the Rust preset, build-store.md §1). Never one shared
  target dir. A task keeps its build dir until it is settled, so its check is no cold build.
* **sub-zero** takes an agent's share only as a limit while the whole tree is over 85 % of its budget: a build in a swarm of 40
  is not ended while the Mac has room. A share of the cores that is exceeded lowers priority and never ends a process.

### 10.4 A provider that does not answer

`faults::trouble_of(error)`: `Setup` pauses. `Provider`: the workflow has an outage, shown as `waiting: provider` with the
next try. No try is used up and nothing new starts; agents that still answer go on. One failed agent is brought back when its time has come
(`probe_after_ms`: 30 s, 1, 2, 5, 10, then every 15 minutes). When it answers, the others come back 2 s apart and the ramp
starts again. It never gives up.

## 11. Restart

Everything above is decided from the record, the agents' states and the repository, and doing it twice changes nothing.
The record is written before each action that must not happen twice (agent, message, merge, question, report).

* `restore_agents` starts workflow agents without counting them; `resume::continue_cut_short` leaves them out. Whoever
  had not reported waits for a place (§3), and is told `GO_ON` when it gets one: 64 CLIs never start at once.
* What the owner always allows an orchestrator, its agents may too, for the `check` of a task as well. It is no copy
  (`Policy::act_for`, set when the agent is made and when mlcd starts): taken back from the orchestrator, it is gone for them.
* What an agent is told is in the record (`Helped::words`, with the id in `Run::after`) in the same write as what it follows from,
  and goes into its room after that: mlcd says it once, whenever it stops. A finish counts only after that message.
* A `check` that ran is run again. A merge that had landed is "nothing to bring". A conflict round is found in the repository.
* An agent is written down (`making.<agent>`) before its branch, copy and room are made. What a crash left of one that was
  never stored is removed at the next start (`Core::unmake_left`), a branch only when it is that agent's.
* A paused workflow stays paused, an outage keeps its next try, a question is not sent twice.
* An agent that was replaced is never taken for its task's agent again: `tried` names it.
* A record written by an older version goes on: every newer field has a default.

## 12. What the owner sees

The card in the orchestrator's chat (`pragma.md` §8), for 3 tasks and for 200:

* Head: name, "Phase 2 of 4: build", "23 of 40", time, cost when it costs money, Pause or Resume, Cancel.
* **Needs you** first, when something waits for the owner: what happened, and *Try again* (with an optional line for the next
  agent), *Take it as it is*, *Go on without it*. A task the orchestrator decides shows "@atlas decides" and the same three in
  its menu.
* `pace`, `waiting` and `paused` as one line each, in words, with what can be done ("Raise by $50", "No limit", "Resume").
* A change made elsewhere (`mlc workflow`, another window) is drawn when it comes (`WorkflowsState::revision`), also while the
  workflow is paused and the card's clock stands still.
* Phases; a task with a list is one line ("handler: 23 of 40, 2 failed") that opens; failed and waiting ones come first. A
  task's line: state, name, `note` or first line of the report, "2nd agent", "checked" / "not checked" / "holds", time. Its
  checkers are below it, one click deeper.
* Findings and requirements as two lines that open: "Reviews proved 7 defects, 1 open", "5 of 6 requirements shown to be met".
* Workers of workflows are folded into one row under their orchestrator in the sidebar and the agents list.

## 13. The engine's parts (`mlc-daemon/src/workflow/`)

One look, in this order; each part answers whether it changed something (then look again, after every part up to `start` had its
turn), or when to look next. After 20 looks in a row that changed nothing and say that they did, the next one waits:

```text
closing · finished → report · orchestrator gone / cancelling → stop · paused → pause::hold
hands::watch     tasks in Work (or combining): agents' states → reports, faults, "go on"
judge::step      tasks in Check: changes, the command (3 at once, each in its own tokio task)
reviews::step    review::step → send back / Refuted; the diff file for who looks
land::step       the next task in Merge
graph::settle, count_out; stops → stop_rest
ask::step        questions, reminders → hold
start            who waits for a place, then graph::ready(hold); room::room, spawn, brief (at most 4, then look again)
verdict → reviews::close → finish → report
waiting, pace, sleep
```

| file | holds |
|---|---|
| `workflow.rs` | entry points, registry, record, `begin`, `steer`, `takes` |
| `workflow/run.rs` | the loop, starting, finishing, the report's delivery |
| `workflow/hands.rs` | a running agent watched: states, clocks, nudges, faults → `next_step`, release |
| `workflow/judge.rs` | a report judged: changes, `check` |
| `workflow/changes.rs` | what a branch changed: files, counts, a diff as a file |
| `workflow/reviews.rs` | glue of `review::{step, close}`, `task_form`, `task_report` |
| `workflow/land.rs` | merges |
| `workflow/ask.rs` | questions to the orchestrator, reminders, hold |
| `workflow/room.rs` | room, ramp, outage; `workflow/pause.rs`: pause, budget, disk |
| `build_slots.rs` | heavy commands |

The most important fields of the record:

```rust
struct Record { /* … */
    ledger: Ledger,                     // Ledger::new(&spec.requirements)
    base: Option<ChangesetId>,          // the orchestrator's head at the start: the last review's diff begins there
    past: Vec<(String, Run)>,           // agents that were replaced
    from: BTreeMap<String, String>,     // task → branch its next agent goes on from
    asked: Option<Asked>,               // the question that was sent
    told_ms: Millis,                    // View::ask's `since`
    outage: Option<Outage>,
    at_once: Option<u8>,                // the owner's number for this workflow: it wins over the plan and the setting
}
struct Asked { message: MessageId, delivered: bool, nudges: u8, since_ms: Millis, tasks: Vec<String>, plan: Option<String>, replan: Vec<String> }
struct Outage { error: String, since_ms: Millis, tries: u32, next_ms: Millis, probe: Option<String> }
struct Run { /* … */
    base: Option<ChangesetId>,          // where its branch began
    takes_over: bool,
    after: Option<MessageId>,           // only a finish after the engine's last message to it counts
    filed: Option<TaskReport>,          // given to finish_task in the turn that still runs
    report: Option<TaskReport>,         // its last finished report, whole
    fixes: u8,                          // sent back by the judge
    head: Option<ChangesetId>,          // at the last "go on": it got further when the head moved
    combining: Option<Combining>,       // { merge: String, rounds: u8, nudges: u8, since_ms: Millis }
    bringing: bool,                     // the orchestrator's newest state is just being merged into its branch (§5)
    helped: hands::Helped,              // go-ons, cuts, posts, refused reports, what it was not told yet, whether the owner stopped it and had it go on
}
```

## 14. Tests

They run a real daemon in the test process with scripted agents; no test calls a model.

| What | File in `crates/mlc-daemon/tests/` |
|---|---|
| The plan, lists, steering (E1) | `workflow_plan.rs` |
| Agents at work, checks, faults (E2) | `workflow_hands.rs`, `workflow_failures.rs` |
| Merging and reviews (E3) | `workflow_land.rs`, `workflow_reviews.rs`, `workflow_conflicts.rs` |
| Questions, pause, budget (E4) | `workflow_ask.rs` |
| Room, ramp, builds, outages (E5) | `workflow_room.rs`, `workflow_places.rs`, `workflow_limits.rs` |
| Approvals of the owner | `workflow_approvals.rs` |
| Restart | `workflow_restart.rs` |
| Many agents | `workflow_scale.rs`, `workflow_attack_big.rs`, `workflow_attack_clever.rs` |
| The card, the CLI (U1) | `crates/mlc-ui-chat/tests/workflow_card.rs`, `crates/mlc-cli/tests/workflow.rs` |

When a part of the engine is taken out, its words have to go too, from the schema and texts in `crates/mlc-agent/src/tools/workflow.rs`,
`crates/mlc-agent/prompts/pragma.md` and `crates/mlc-agent/prompts/swarm.md`: a model must not be promised what does not happen.

## 15. Planned, not built

Several attempts at one task with a judge (until then: a phase of proposals with `writes: []` and an open phase after it); a
model of its own for who looks (the same model has the same blind spots: the next thing to build); a check of the whole phase run by
mlcd (an `integrate` task with a `check` does it); reviews by perspective of single files; a request gate per API key; removing the
working copies of old workers; a dockable view of a swarm.

## 16. Choices the owner can change

1. Reviews of the whole result run by default, 3 looks at most, on the highest effort.
   `review_rounds` turns them down or off.
2. A workflow pauses at $50 of real money unless the owner sets another limit. A subscription never triggers it.
3. 40 agents at once is the default, as a ceiling: this Mac decides how many really run.
4. A failed task asks the orchestrator instead of ending the swarm, and a question never runs out.
5. Conflicts go to the worker that comes second, not to the orchestrator.
6. `finish_task` carries findings and answers as data, and refuses a report without evidence.
7. Agents of a workflow are outside `agents.max_online`: that limit is about the owner's own agents.
