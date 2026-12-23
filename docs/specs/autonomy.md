# Autonomy: goals, nudges, plain-English schedules, blocked commands, approval timeouts

**Built and in use:** everything here: goals, nudges, watches, times in English, blocked commands with a replacement text,
approval timeouts, approvals ahead of time.

**Planned:** nothing. Limits of today are said in the sections.

The code cites the section numbers.

## 0. What it is

* **Goal:** `/goal @kitsune finish the rig` says what an agent keeps working toward. Each time it stops, @chordinator nudges it, until
  the goal is met, cleared, or its time is over.
* **Nudge:** `/nudge @kitsune every 10 minutes` sends a check-in on a timetable.
* **Watch:** "when this happens to that agent, do this". Goals and nudges are made of it.
* **Time in English:** "every weekday at 9:30 am", "in 2 hours", "tomorrow at 3pm". Cron is accepted, but not shown back.
* **Blocked commands** say what to do instead, and the owner can change the list.
* **Prompts do not stop an agent:** after 2 minutes it goes on with other work. With a timeout (off by default) the harness takes
  the recommended option of a card.

The advice that `crates/mlc-agent/src/guard.rs` adds to tool results is a *tool hint*, not a nudge.

## 1. Human schedules

### 1.1 Where the code lives

* `crates/mlc-when` parses and describes times. It depends on `hron`, `interim` and `jiff` and on no `mlc-*` crate.
  `mlc_protocol::when` re-exports it, because slash commands are parsed in the protocol.
* `CronExpr` (`crates/mlc-protocol/src/cron.rs`) is the only thing that computes the next time of a repeating timetable
  (`next_fire_local`, safe at daylight saving changes). hron only reads and describes.

### 1.2 API (`mlc_when`, re-exported with the glue)

```rust
pub enum When {
    /// A fixed gap, measured from the last fire ("every 10 minutes"). Watches only; schedules compile it to cron.
    Every(jiff::Span),
    /// A calendar timetable ("every weekday at 9:30"). Stored and evaluated as a 5-field cron string.
    Calendar { cron: String },
    /// Once, at an absolute instant ("in 2 hours", "tomorrow at 3pm").
    Once { at_ms: i64 },
}
pub fn parse(text: &str, now: &jiff::Zoned) -> Result<When, WhenError>;    // WhenError(String): a sentence
pub fn parse_duration(text: &str) -> Result<jiff::Span, WhenError>;         // "30 minutes", "1h 30m", "2 hours"
pub fn describe(w: &When, now: &jiff::Zoned) -> String;                     // always English
pub fn describe_cron(cron: &str) -> String;                                 // always English, never the cron
pub fn describe_span(s: jiff::Span) -> String;                              // "1 hour 30 minutes"
pub fn describe_at(at_ms: i64, now: &jiff::Zoned) -> String;                // "today at 4:12 pm", "Mon Dec 21 at 9:30 am"
pub fn relative(at_ms: i64, now: &jiff::Zoned) -> String;                   // "in 7 min", "12 min ago"
impl When { pub fn to_cron(&self, now: &jiff::Zoned) -> Result<String, WhenError>; } // Every → cron if it divides evenly
```

Glue in `mlc_protocol::when`: `parse_local(text, now_ms)` builds `now` from `jiff::tz::TimeZone::system()`.
`When::Calendar` is checked with `CronExpr::parse`, so the two parsers can never disagree.

### 1.3 Time zone

* Times always mean **the Mac's local time zone** (`TimeZone::system()`). 
* `"... in America/New_York"` and other explicit zones are refused with this sentence: "Times are always in your Mac's
  time zone (Eastern Time); leave out 'in …'." The zone name in that sentence is the real local one.
* A one-shot is stored as an absolute instant (`at_ms`), so changing the zone does not move it. A repeating
  timetable follows the clock on the wall.

### 1.4 Phrases that are accepted (case does not matter, extra spaces are ignored)

The front end rewrites the text, then calls hron for repeating timetables and interim or jiff for one-time
moments. The tests are in `crates/mlc-when/src/tests.rs`.

| Typed | Result | Shown back |
|---|---|---|
| `every 10 minutes`, `every 10 min`, `every 10m` | Every 10m (cron `*/10 * * * *`) | every 10 minutes |
| `every minute` | Every 1m | every minute |
| `every hour`, `hourly`, `every 2 hours` | Every 1h / 2h (cron `0 * * * *`, `0 */2 * * *`) | every hour / every 2 hours |
| `every 90 minutes`, `every 1h 30m` | Every 90m (watches only; a schedule refuses it: "a schedule can repeat every 1–30 min that divides an hour, or every 1–12 hours that divides a day") | every 1 hour 30 minutes |
| `every day at 9`, `daily at 9:30`, `every day at 3pm`, `every day at noon` | Calendar | every day at 9:00 am |
| `every weekday at 9:30`, `weekdays at 9:30am` | Calendar `30 9 * * 1-5` | every weekday at 9:30 am |
| `every weekend at 10am` | Calendar `0 10 * * 0,6` | every weekend at 10:00 am |
| `every monday at 9`, `every mon and fri at 5pm` | Calendar | every Monday at 9:00 am |
| `every 2 hours from 9am to 5pm` | Calendar `0 9-17/2 * * *` | every 2 hours from 9:00 am to 5:00 pm |
| `every month on the 1st at 9am` | Calendar `0 9 1 * *` | every month on the 1st at 9:00 am |
| `30 9 * * 1-5` (any 5-field cron) | Calendar | every weekday at 9:30 am |
| `in 10 minutes`, `in 2 hours`, `in 1h 30m`, `in 3 days` | Once now+span | today at 4:12 pm (in 2 hours) |
| `at 3pm`, `3pm`, `15:00`, `today at 6pm` | Once, today; tomorrow if that time has already passed | today at 3:00 pm |
| `tomorrow at 3pm`, `tomorrow 3pm` | Once | tomorrow at 3:00 pm |
| `tomorrow` | Once, tomorrow at 9:00 am | tomorrow at 9:00 am |
| `next friday at 8pm`, `friday at 8pm`, `on friday 8pm` | Once | Fri Dec 25 at 8:00 pm |
| `on dec 24 at 9am`, `2026-12-24 09:00` | Once | Thu Dec 24 at 9:00 am |

These are rewritten before the libraries see them: `am`/`pm`/`noon`/`midnight` become 24-hour times; `daily`,
`hourly` and `weekdays` become their `every …` forms; a single `at` after `tomorrow`/`today`/a weekday is dropped
(interim rejects it); `in <span>` is parsed by jiff `Span` ("1h 30m", "2 hours", "P1D").
`every N minutes|hours` is handled by our own code, because hron demands `from … to`.

These are refused, each with one sentence: an instant in the past ("5 hours ago" → "That time has passed"),
`every 0 …`, a gap under 1 minute, a cron date that never happens (existing message), and gibberish ("I couldn't
read 'whenever'. Try 'every 10 minutes', 'every weekday at 9:30' or 'tomorrow at 3pm'.").

### 1.5 Display rules

* A time of day is shown as `9:30 am` (12-hour, lowercase, no leading zero). Days are `Mon Dec 21`.
* `describe_cron` covers the shapes in the table with our own wording. Anything else goes through
  `hron::Schedule::from_cron(..).to_string()`, with its times rewritten to 12-hour. If hron cannot describe it,
  the text is "on a custom timetable" followed by the next two times ("next: Mon Dec 21 at 9:30 am, then Tue …").
  **A raw cron string never reaches a person.** The only exceptions are `mlc schedule ls --cron` and a tooltip on
  the schedule row.
* Next and last runs read "next: tomorrow at 9:30 am (in 7h 40m) · last: 12 min ago, ok".

### 1.6 Schedules (sub-zero, mlcd, CLI, Chordinator)

* `cron` holds a repeating timetable. Two more fields of `NewSchedule`, `Schedule` and `RawSchedule`:
  * `when_text: Option<String>`: what the person typed. It is kept only for reference; the shown text is always
    `describe_cron(cron)`, so it cannot drift.
  * `once_at_ms: Option<Millis>`.
* **One-time schedules.** `cron` holds the matching yearly cron (`M H D Mo *`), so an older sub-zero can still parse
  the file. Sub-zero advertises the caps string `schedule.once.v1`, and mlcd and `mlc` refuse a one-shot when it is
  missing ("Update Malachite to use one-time schedules"). A one-shot runs once. After its run is delivered, sub-zero
  removes it, and the run post ends with "This was a one-time schedule; it is now removed." A one-shot that was
  missed while the Mac slept runs at wake-up, marked as catch-up, as repeating schedules do.
* An entry with only `cron` is complete: what is shown is derived from it. Unknown keys and comments in `schedules.toml` stay.
* `/schedule add`, `mlc schedule add`, the Chordinator's `schedule_add` (parameter `when`; `cron` is accepted too) and
  `schedules.toml` read times the same way. Every place that shows a timetable uses `describe_cron`.
* The slash command and the CLI differ in form: the slash command takes `[#channel|@agent] "<label>"` after the command, the CLI takes
  `--to` and `--label`.

```sh
mlc schedule add every weekday at 9:30 "date" --label clock --to @wid
mlc schedule add in 2 hours "echo done"
mlc schedule ls --cron
```

## 2. Events and watches

### 2.1 Agent events (computed in mlcd; sub-zero has no agent state)

| Kind | Fires when | Notes |
|---|---|---|
| `agent_idle{finished}` | An agent goes from Busy to OnlineIdle and stays there for 3 s, has no pending input and no current task. `finished` is true if a `FINISH_PREFIX` post from it arrived in that window. | Token-only `AgentUpserted` re-emits are ignored (edge against the previous lifecycle). The 3 s wait covers the finish post, which lands after the Idle state. |
| `agent_silent{minutes}` | No `MessageCreated`/`MessageDelta`/tool event from the agent for N minutes while it is online (Busy or idle). | N ≥ 5. Checked on a 30 s tick. |
| `agent_waiting_approval{minutes}` | The agent has a pending permission row, a pending Decision card, or `AwaitingPermission`, and the oldest has waited N minutes (N may be 0). | This covers Claude Code agents, which never show AwaitingPermission, and held cards that leave the agent Idle. |
| `agent_failed` | The lifecycle goes to Error. | |
| `agent_online`, `agent_offline` | The agent was turned on, turned off. | |
| `agent_finished` | A `finish_task` post arrived. | |
| `agent_out_of_credit` | A usage hold parks the agent (`usage::park`), or a provider says the credit or quota ran out. | |

A watch on `agent_idle` never fires while one of these is true: the agent is waiting for the owner (see §3.3), it is
off, mlcd is quiesced, or a usage hold applies.

### 2.2 Watches (`mlc_protocol::watch`, caps `watch.v1`)

```rust
pub struct WatchId(pub u64);
pub enum WatchOn { AgentIdle, AgentSilent { minutes: u32 }, AgentWaitingApproval { minutes: u32 },
                   AgentFailed, AgentOutOfCredit, AgentOnline, AgentOffline, AgentFinished, Timetable { when: String /* English or cron */ } }
pub enum WatchDo { Nudge { text: Option<String> }, TellCoordinator { text: String }, NotifyOwner { text: String } }
pub enum WatchKind { Goal, Nudge, Custom, Subscription } // /goal, /nudge (§3), `mlc watch add`, the coordinator (§8.1)
pub struct Watch {
    pub id: WatchId, pub kind: WatchKind, pub agent: AgentId, pub category: CategoryId,
    pub on: WatchOn, pub action: WatchDo,
    pub goal: Option<String>,                       // the goal text (kind Goal)
    pub until_ms: Option<Millis>,                   // "until tomorrow at 6pm"
    pub made_by: Author, pub created_ms: Millis,
    pub fires: u32, pub last_fired_ms: Option<Millis>, pub next_ms: Option<Millis>, // next_ms for timetables
    pub stalls: u32,                                // nudges in a row without progress (§2.4)
    pub state: WatchState,                          // Active | Paused{why} | Met{evidence} | Ended{why}
}
```

* Requests: `WatchAdd{agent: AgentRef, on, action, kind, goal, until}`, `WatchList{category: Option, agent: Option}`,
  `WatchRemove{id}`, `WatchPause{id}`, `WatchResume{id}`, `GoalSet{agent, text, until}`, `GoalClear{agent}`.
  Responses: `Watch(Watch)`, `Watches(Vec<Watch>)`. Events: `WatchChanged(Watch)`, `WatchRemoved{id}` and
  `WatchFired{id, agent, what: String}`, sent only to clients that asked for `watch.v1`.
* Custom watches (`WatchKind::Custom`) are reachable from the RPC and the CLI only (`mlc watch add`). The slash
  commands and the UI offer goals and nudges, nothing else.

### 2.3 Who evaluates, and where it is stored

* **mlcd** evaluates them (`crates/mlc-daemon/src/watch.rs` and `watch/eval.rs`). It keeps one
  `core.bus.subscribe()` loop plus a 30 s tick. It tracks, per agent: the previous lifecycle, the last output time,
  the pending cards, and the "progress" marks of §2.4. On `Lagged` it rescans `agent_status`, pending permissions
  and pending decisions.
* Watches never run in sub-zero. Sub-zero runs bash commands with no network, and has no agent state.
* Each watch is stored as JSON under the settings key `watch.<id>`, with the counter in `watch.next_id`, and loaded
  at start. Watches are removed in `Core::forget_agent` and on `AgentRemoved`.

### 2.4 Storm limits (all constants in `mlc_protocol::watch`)

* **Cooldown.** A watch fires at most once a minute. A coordinator-made watch fires at most once every 5 minutes.
* **Per-agent cap.** At most **20 nudges an hour** to one agent from all watches together. Past that, the watch
  pauses for the rest of the hour and posts one line to the owner.
* **No-progress stop.** Progress is any of these by the agent since the last nudge: a VCS snapshot or commit with
  changes, `finish_task`, `goal_done`, or a new message longer than 200 characters. After **3 nudges in a row
  without progress**, the coordinator is told (§3.3). After 3 more, the watch pauses as "Paused: no progress after
  6 nudges" and the owner is notified (the approvals inbox plus the agent header).
* **Coalescing.** At most one nudge per watch is queued. A timetable that fires while the agent is busy waits for
  the next idle moment and is not stacked.
* **Hard limits.** 50 active watches per category, one goal per agent, and one `/nudge` per agent. Setting a new one
  replaces the old.
* Every nudge goes through `Core::deliver` (`MentionRole::Routed`). Quiesce, usage holds and dispatch claims
  therefore apply with no extra code, and usage and budget caps are respected: a parked nudge counts as fired once
  and is not repeated.

## 3. `/goal` and `/nudge`

### 3.1 Commands

```
/goal @kitsune finish the Live2D rig and export the model [until tomorrow at 6pm]
/goal @kitsune            show its goal, nudges so far, last nudge
/goal clear @kitsune      end the goal (also: /goal @kitsune clear)
/goals                    every goal in this project
/nudge @kitsune every 10 minutes ["check CI and report"]
/nudge @kitsune off
/nudges                   every nudge in this project
```

* `until <when>`: the last ` until ` whose remainder parses as a one-time `When` ends the goal. Otherwise the words
  stay part of the goal. The goal then ends as "Ended: time ran out", and the owner is told.
* `/nudge` with no time means every 10 minutes. The minimum gap is 5 minutes, and any `When::Every` or `Calendar`
  is accepted ("every weekday at 9:30").
* Slash commands are parsed on the client (`crates/mlc-protocol/src/slash.rs`).

### 3.2 What a goal does

1. Setting a goal stores a `Watch{kind: Goal, on: AgentIdle, action: Nudge}` and delivers the goal to the agent at
   once, as a message from @chordinator:
   > **Goal from the owner:** finish the Live2D rig and export the model. Work toward it until it is met. When it
   > is met, call `goal_done` with the evidence. `finish_task` ends one step, not the goal.
2. If the agent is off, setting the goal turns it on (`agent_on`). A goal is the owner asking for work.
3. Each time `agent_idle` fires, the nudge goes out **at once** (after the 3 s settle), with no wait or polling.
4. The goal ends on `goal_done`, `/goal clear`, `until`, removal of the agent, or a pause (§2.4). The owner
   resumes a paused goal by setting it again, or with **Resume** on the chip.

### 3.3 How the coordinator is involved

The owner asks @chordinator to keep the agent going, and that is what people see. The routine nudge itself is
written by the daemon from a template: it is instant, costs no tokens and cannot be forgotten.

* A nudge is posted in the agent's room as **@chordinator**, with a small "nudge" badge. It is also delivered to the
  agent.
* The coordinator **LLM** is woken only when judgement helps. This happens:
  * after 3 nudges without progress: "@kitsune made no progress after 3 nudges toward '…'. Look at its room and
    either send it a specific next step (`nudge_agent`), reassign the work, or tell the owner.";
  * when an agent says it is blocked;
  * when the owner asks it in words ("keep kitsune on the rig until it's done"). It then calls the new tools.
* Its tools: `goal_set{agent, goal, until?}`, `goal_clear{agent}`,
  `nudge_set{agent, every, message?}`, `nudge_off{agent}`, `watch_list{agent?}`, and `nudge_agent{agent, text}`
  (a one-off tailored nudge). They need no approval: they only send messages, and they are rate-limited (§2.4).
  Coordinator-made watches use the 5-minute floor. Each one is announced in the room it targets.
* The worker's tool **`goal_done{evidence}`** is offered only to an agent that has an active goal. It marks the
  goal Met, posts "**Goal met.** {evidence}", and tells the owner. A goal is never closed by `finish_task` alone.

### 3.4 Nudge texts (templates in `mlc_protocol::watch::text`, one place)

* Idle, not finished: "Keep going on your goal: *{goal}*. You stopped before it was met. Pick the next step and do
  it now. If it is met, call `goal_done` with the evidence. If only the owner can unblock you, ask with `ask_user`
  and keep working on the other parts."
* Idle after `finish_task`: "Step done. Your goal is still open: *{goal}*. Start the next step. If the goal is met,
  call `goal_done` with the evidence."
* Waiting on the owner (sent once per pending card, never more): "You are still waiting for the owner on: *{card
  title}*. Don't ask again; you will get a message when it is answered. Meanwhile keep working on parts of *{goal}*
  that don't need it. If there are none, end your turn."
* `/nudge` check-in: "{message}" if one was given. Otherwise: "Check-in from @chordinator: keep working on your
  current task. If you are done, say what you finished and what is next."
* Out of credit or failed: the agent is not nudged. The owner gets "@kitsune stopped: out of credit on OpenRouter;
  its goal is paused until credit returns" (it resumes on its own when the hold lifts).

### 3.5 CLI

```sh
mlc goal set @wid finish the rig --until "tomorrow at 6pm"
mlc goal show @wid
mlc goal ls
mlc goal clear @wid
mlc nudge set @wid every 10 minutes
mlc nudge ls
mlc nudge off @wid
mlc watch add @wid --on silent:30 --do notify "wid went quiet"
mlc watch ls
mlc watch pause 2
mlc watch resume 2
mlc watch rm 2
```

### 3.6 Schedule grammar (same parser)

`/schedule add <when> "<command>" [#channel|@agent] "<label>"`. The `<when>` is the words before the first
quoted argument, so cron and English both work without quotes (an old quoted cron still works).

### 3.7 UI

* **Agent header chip.** "Goal: finish the rig · 4 nudges · last 2 min ago". Its states read Active, Paused (no
  progress), Met or Ended. Clicking it opens a popover with the goal text, the nudge history and Pause/Resume/Clear.
* **Nudge chip.** "Nudged every 10 min · next in 4 min". While the agent is busy it reads "next when idle".
* A nudge message renders as a compact system row (badge "nudge", author @chordinator) so it doesn't crowd the room.
* `/goals` and `/nudges` replies render through `describe_reply` in English. The agent inspector gets an
  **Autonomy** block with the goal, the nudge and any custom watches.
* "Paused: no progress" and "out of credit" go to the approvals inbox as notices, not cards.

## 4. Blocked commands and what to do instead

### 4.1 Data model

* The built-in list is one table, `mlc_protocol::locks::DEFAULT_LOCKS`, with `Lock { names, critical, instead }`. `mlc-policy`,
  `mlc-skills` and the mock read it.
* The owner's changes are in **`policy.toml`** in the data folder, beside the `[[rule]]` tables. The UI and `mlc` edit the same file:

```toml
[[block]]                       # a block the owner added
match = "git push --force*"     # same glob as [[rule]]; a bare word matches the program name
instead = "Push normally; if history must be rewritten, ask the owner with ask_user."

[[block]]                       # an owner text for a default block (same key = override)
match = "rm"
instead = "Use delete_file: it removes the file and can be undone. Never empty folders by hand."

[defaults]
unblocked = ["defaults", "osascript"]   # only non-critical defaults may appear here
```

* The effective set is the defaults, minus `unblocked` (non-critical only), plus every `[[block]]`. `Policy` gets
  one check for it, used for the command itself, for copying or linking a blocked program, and for a path to one. A `[[block]]` is a hard deny. Like
  the defaults, it cannot be approved and is not affected by FullAuto.
* `[[rule]] unlock = true` on a **critical** name is ignored, and a warning is logged. It works on
  non-critical names.

### 4.2 The defaults and their replacements

| Commands | Critical | Instead (what the agent is told) |
|---|---|---|
| rm, unlink, rmdir, shred, srm, `find -delete` | yes | Use `delete_file`: it removes the file and can be undone. |
| kill, killall, pkill, xkill | yes | You can't signal processes. Stop a program you left running with `stop_process`. A command you start with bash ends when it finishes or times out: give it `timeout_secs`, and run servers in the same command that uses them. Stop a helper agent with `fire_child`, a workflow with `cancel_workflow`. |
| sudo, su, doas | yes | Nothing runs as admin here. Ask the owner with `ask_user`, giving the exact command and why; keep working meanwhile. |
| shutdown, reboot, halt, poweroff | yes | Never needed. If you think the computer needs a restart, tell the owner. |
| dd, fdisk, diskutil, mkfs*, newfs*, mount, umount | yes (mount/umount: no) | Disk tools are off limits. Use normal file tools inside your workspace; ask the owner for disk work. |
| launchctl, crontab | yes | To run something on a timetable, ask @chordinator for a schedule in plain English ("every weekday at 9:30"). Background services: ask the owner. |
| csrutil, nvram, spctl, tccutil, security, pfctl | yes | Mac security settings and the keychain are off limits. For an API key, ask the owner to add it in Settings → Keys. |
| osascript | no | Controlling other apps is off. Ask the owner, or use a tool Malachite gives you (browser, simulator). |
| defaults | no | Don't change Mac settings. Put settings in the project's own config files, or ask the owner. |
| chflags, chown | no | Not needed: every file in your working copy is already yours. |
| systemsetup, networksetup, scutil | no | System and network settings are off limits; ask the owner. |

Critical means the command deletes data outside the VCS, kills processes, raises privileges, touches disks or
boot, persists past Malachite, or weakens security. CLAUDE.md's non-negotiables already forbid the first three
groups, and the others can't be undone. These can never be unblocked, but their replacement text can be changed.
Tool names are written for the chat-loop route. For Claude Code agents the daemon rewrites `delete_file` and the
other tool names to `mcp__malachite__…`.

### 4.3 What the agent sees

One line, the same for chat agents and Claude Code:

> `kill` is blocked here. Instead: You can't signal processes. Stop a program you left running with stop_process. A command you start …

It is built by `mlc_protocol::locks::deny_line(program, instead)` and sent as the reason of `PolicyDecision::Deny`. The other hard
denies (piping into a shell, credential paths) have reasons of their own, with an "Instead:" where there is one.

### 4.4 Editing (RPC caps `policy.edit.v1`)

* RPCs: `GetPolicy` returns the defaults (with the effective text and `critical`), the owner's blocks, `unblocked`,
  rules and approvals. `SetBlocks{blocks, unblocked}` validates, writes `policy.toml` (toml_edit, so comments
  survive) and calls `Policy::set_rules`, which takes effect at once with no restart. The approval RPCs are
  `ListApprovals`, `AddApproval{scope, agent?, category?, signature}` and `RevokeApproval`. An attempt to unblock a
  critical command is refused with "`rm` can't be unblocked (deleting must stay undoable); you can change what agents
  are told instead."
* CLI:

```sh
mlc policy blocks
mlc policy block "git push --force*" --instead "Push normally."
mlc policy instead rm "Use delete_file."
mlc policy unblock defaults
mlc policy reset rm
mlc policy approvals add "cargo publish" --project Malachite
mlc policy approvals ls
```

* UI: **Settings → Permissions** (`crates/mlc-ui-app/src/app/permissions_settings.rs`) with four blocks:
  * **Blocked commands.** One row per command, with a lock icon on critical rows and an editable "Instead" text box.
    The toggle is disabled on critical rows. An "Add blocked command" button sits under the list.
  * **Pre-approved.** Signatures with their scope. Added ones are checked through `CheckCommand`, and each can be
    revoked.
  * **Advanced rules**, read-only, with an "Edit policy.toml" button.
  * **Approval timeouts** (§5).

## 5. Approval timeouts

### 5.1 Settings (`tuning::settings`, validated in handlers.rs)

| Key | Default | Values |
|---|---|---|
| `approvals.timeout` | none (wait forever) | a duration ("30 minutes") or `none`; minimum 5 minutes |
| `approvals.timeout.command` / `.plan` / `.question` | same as `approvals.timeout` | a duration, `none` or `default` |
| `approvals.detach_after` | 2 minutes | how long a blocked tool call waits before the agent is told to carry on (§5.4) |

When the timeout is switched on in the UI, the box suggests **30 minutes**. Changing the setting gives pending
prompts a deadline of *now + timeout*, measured from the change and not from `created_ms`, so turning it on never
resolves a pile of prompts at once.

### 5.2 Every prompt carries its recommended option

Fields of `PermissionRequest` and `Decision`: `deadline_ms:
Option<Millis>`, `recommended: Option<Recommended>`, and `decided_by_timeout: bool` (on the resolution or state).
The recommended option is filled in even when no timeout is set, because the card shows it as the highlighted
button.

| Prompt | Recommended |
|---|---|
| Command asked in Workspace-write (class Ask) | **Allow once** |
| Strict command (asked even in Full-auto), `schedule_add`, a write outside the workspace, network, an unknown tool | **Deny**, with the "Instead" line when there is one |
| Plan (`submit_plan`) | **Approve as written**. The agent may set `if_no_answer: "reject"` on a risky plan. |
| Question (`ask_user`) | Each question's `recommended` answer. For a choice without one, the first option; for free text without one: "No answer: decide yourself and say what you assumed." |
| Skill grant | **None.** It is never decided by timeout, because a load can't be undone. It stays pending, and the agent is not blocked (§5.4). |
| Merge conflict | None. An agent settles its own merges without asking; a merge a person started waits for the person. A landing on `main` (workspace-write) that nobody answers is not done: the work stays on its branch. |

### 5.3 On expiry

A sweeper task in mlcd (`approvals.rs`, a 15 s tick) resolves each prompt past its deadline. Commands go through
`resolve_permission_quiet` and are never added to the deny memo. Plans and questions go through `plans::answer`. The
outcome text says plainly: "The owner didn't answer within 30 minutes, so the harness chose: **Allow once**." The
card stays in the history marked "decided by timeout". A restart computes deadlines again from the stored
`deadline_ms`.

### 5.4 Prompts never stall an agent

* Once `approvals.detach_after` (2 minutes) has passed, a tool call that is still waiting returns to the agent
  instead of blocking its turn: "HELD: waiting for the owner to approve `cargo publish` (card #1a2b3c4d). Don't ask again;
  you'll get a message when it is answered. Keep working on other parts." The card stays open. This covers the
  chat-loop route (daemon `env.rs` request_permission) and Claude Code (`authorize_tool` answers deny with that
  text).
* If the owner later allows the call, the agent is given the whole call and told to run it if its task still
  needs it (`timeout_text::allowed_call`; the room says "The owner allowed `cargo publish`; …"). The daemon
  also records a **one-use ticket**: the same agent and signature pass once, without asking, within the next hour.
  If the owner denies it, the existing denial text is delivered. Plans and questions already work this way
  (`deliver_outcome`).
* Goals send the waiting text once per card (§3.4), and then wait for the answer.

### 5.5 UI

* Each card (permission card in parts.rs, plan and form cards, inbox rows) shows a chip: "If you don't answer by
  4:12 pm (27 min): **Allow once**". It counts down once a minute, and once a second in the last minute. The
  recommended button is highlighted.
* A small **Wait for me** link removes the deadline for that one prompt.
* The status-bar approvals count shows the soonest deadline ("2 waiting · next decides in 4 min").
* Without a timeout, the card shows only "Recommended: Allow once".

### 5.6 Approving ahead of time

* **Commands:** Settings → Permissions → Pre-approved, or `mlc policy approvals add "cargo publish" --project X`.
  They survive a restart and turning the agent off and on. Workers of a workflow get those of their orchestrator; taking one back works at once.
* **Plans:** the agent inspector has "Plans from this agent: Ask me / Approve the next one / Always approve"
  (also `mlc policy plans @wid next`; setting `agent.<id>.plans` = `ask|next|always`). It is checked in `general_plan` before a card is made.
  "Approve the next one" turns back to Ask after use. An auto-approved plan is still posted as a card marked
  "pre-approved".

## 6. Tests

| What | Where |
|---|---|
| Times in English | `crates/mlc-when/src/tests.rs` |
| Goals, nudges, watches | `crates/mlc-daemon/tests/watches.rs`, `crates/mlc-cli/tests/autonomy.rs` |
| Schedules | `crates/mlc-daemon/tests/schedules.rs`, `crates/mlc-subzero/tests/schedules.rs` |
| Blocked commands | `crates/mlc-policy/tests/blocks.rs`, `crates/mlc-daemon/tests/policy_edit.rs` |
| Timeouts, going on after 2 minutes | `crates/mlc-daemon/src/approvals/tests.rs` |
| In the app | `crates/mlc-ui-chat/tests/autonomy.rs`, `crates/mlc-ui-app/tests/permissions_settings.rs` |

## 7. Decisions

They are in `docs/DECISIONS.md` (search for "goal", "nudge", "watch", "timeout").

## 8. The Chordinator drives a group of agents

### 8.1 The coordinator subscribes
* Its tools `watch_add{agent, on, note?}` / `watch_rm{id}`: the coordinator **subscribes itself**
  (`WatchDo::TellCoordinator`) to any §2.1 event of any agent in its project. Coordinator-made subscriptions
  follow §2.4 (5-minute floor, caps).
* **Automatic subscriptions:** when the coordinator hands work out (`assign_task`, `spawn_agent` from the
  coordinator, `goal_set`), it is subscribed to that agent's `agent_finished`, `agent_failed`,
  `agent_out_of_credit` and `agent_waiting_approval{minutes: 10}` until the task or goal ends. No tool call
  needed.
* **Digest wake:** events for the coordinator within 20 s are merged into **one** wake message ("Since 01:40:
  @kitsune finished 'face base'; @layers failed: rate limited; @flandre came online"), so a busy swarm costs one
  turn per burst, not one per event. The digest lines are templates (no LLM).
* `watch_list` shows subscriptions in English ("You are told when @kitsune finishes, fails or waits 10 min for
  the owner").

### 8.2 The coordinator runs on a small model by default
* A new project's @chordinator on the `claude` CLI uses **`haiku`** when no model is chosen; the owner can pick any model in
  the UI. Other providers use their default.
* Its prompt tells it to read the digest, decide the next step,
  use `goal_set`/`nudge_agent`/`assign_task`, and keep messages short. When a worker
  is out of credit or failed twice, it hands the goal to the agent the owner named as fallback (`goal_set` on it,
  with "bring <branch> in with merge_branch first").

### 8.3 Workers fan out
* The worker prompt says: independent pieces of work go out together (several `ask_child` with `wait: false`, or several
  helpers), and on a rate limit wait and retry one at a time.

### 8.4 The owner picks the image maker
* The automatic image maker prefers the direct Google route over OpenRouter, then price.
* Setting `helpers.image_maker` = `auto` | `{provider, model}` | `off`, validated like `helpers.vision`
  (`check_setting`; must make images). Settings → Models shows it next to the vision helper.
