# Autonomy: goals, nudges, plain-English schedules, blocked commands, approval timeouts

Status: built 2026-12-20 (DECISIONS 282–317); per-kind timeouts in Settings → Permissions, the shared deadline text and
the sub-zero test fix followed (DECISIONS 351–352). Code and reports cite sections as `autonomy.md §N`. Decisions are in
§7. They get the numbers 282 to 305 when they are copied to `docs/DECISIONS.md`.

## 0. What the owner gets

Today agents stop. They stop when they finish, when they stall, and when a card waits for an answer
(kitsune sat from 6:30 waiting on one command). This spec keeps them going and keeps the rules easy to read.

* **Goals.** `/goal @kitsune finish the Live2D rig` says what the agent should keep working toward. Each time
  kitsune stops, @chordinator nudges it straight away. This goes on until the goal is met, the owner clears it, or
  the time set with `until` runs out.
* **Nudges.** `/nudge @kitsune every 10 minutes` sends a check-in on a timetable.
* **Watches.** Goals and nudges are both built on one small mechanism: *when this happens to that agent, do this*.
  The things that can happen are: went idle, quiet for N minutes, waiting for the owner, failed, out of credit.
* **Plain-English time.** Every time is typed and shown in English: "every weekday at 9:30 am", "in 2 hours",
  "tomorrow at 3pm". Cron is still accepted as input, but it is never shown back to the owner.
* **Blocked commands, with the way around.** The owner can see the blocked commands, add their own, and write
  what to do instead. An agent that hits a blocked command gets one line telling it what to use instead.
* **Prompts that never go stale.** An agent that asks for approval stops waiting after 2 minutes and works on
  something else. The owner can also set a timeout (off by default; 30 minutes is the suggested value when turned
  on). When the time runs out, the harness takes the recommended option. Every card shows that option and the time
  left before it is taken. The owner can approve things ahead of time.

The name **nudge** now means the new feature. The old guard advice added to tool results (`mlc-agent/src/guard.rs`)
is renamed **tool hint** in docs and comments. Its code identifiers do not change (§7.17).

## 1. Human schedules

### 1.1 Where the code lives

* There is a new leaf crate, **`crates/mlc-when`**. It depends only on `hron 2.2`, `interim 0.2` (feature
  `jiff_0_2`) and `jiff 0.2`, and on no `mlc-*` crate. All three are added to the root `[workspace.dependencies]`.
  jiff 0.2 is already in Cargo.lock, so no new jiff major comes in.
* `mlc-protocol` depends on `mlc-when` and re-exports it as `mlc_protocol::when`, adding the `CronExpr` glue. Slash
  parsing lives in the protocol and has to check times when a command is parsed, so the protocol needs the parser.
  Keeping it in its own crate keeps the three outside libraries in one place, behind one small API. The layering
  rule is unchanged: protocol stays the contract, and `mlc-when` sits under it like serde.
* `CronExpr` (mlc-protocol `cron.rs`) is still **the only evaluator** for repeating timetables. hron is used only to
  parse and to describe, never to compute the next time, because its `next_from` answers in UTC.
* `ScheduleClock::next_fire` (the daylight-saving-safe local-offset logic, subzero `schedules.rs:187-230`) moves
  into `mlc_protocol::cron` as `CronExpr::next_fire_local(after_ms) -> Option<Millis>`. Sub-zero keeps a thin
  wrapper that its `ManualClock` tests still use. Moving it lets mlcd evaluate nudge timetables with the same tested
  code.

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

* Times always mean **the Mac's local time zone** (`TimeZone::system()`). That is the same zone `localtime_r` gives
  sub-zero today, so stored schedules keep their meaning.
* `"... in America/New_York"` and other explicit zones are refused with this sentence: "Times are always in your Mac's
  time zone (Eastern Time); leave out 'in …'." The zone name in that sentence is the real local one.
* A one-shot is stored as an absolute instant (`at_ms`), so changing the zone does not move it. A repeating
  timetable follows the clock on the wall, as cron does today.

### 1.4 Phrases that must be accepted (test table; case does not matter, extra spaces are ignored)

The front end rewrites the text, then calls hron for repeating timetables and interim or jiff for one-time
moments. Each row below is a unit test in `mlc-when`.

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

### 1.6 Schedules move to English (sub-zero, mlcd, CLI, chordinator)

* `NewSchedule.cron` keeps its name and is still the source of truth for repeating timetables. Two fields are added,
  both `#[serde(default)]`, on `NewSchedule`, `Schedule` and `RawSchedule`:
  * `when_text: Option<String>`: what the person typed. It is kept only for reference; the shown text is always
    `describe_cron(cron)`, so it cannot drift.
  * `once_at_ms: Option<Millis>`.
* **One-time schedules.** `cron` holds the matching yearly cron (`M H D Mo *`), so an older sub-zero can still parse
  the file. Sub-zero advertises the caps string `schedule.once.v1`, and mlcd and `mlc` refuse a one-shot when it is
  missing ("Update Malachite to use one-time schedules"). A one-shot runs once. After its run is delivered, sub-zero
  removes it, and the run post ends with "This was a one-time schedule; it is now removed." A one-shot that was
  missed while the Mac slept runs at wake-up, marked as catch-up, as repeating schedules do.
* **Migration: none needed.** Existing `schedules.toml` entries have only `cron`, and their display is derived from
  it. `render_store` (toml_edit) keeps unknown keys and comments. Nothing rewrites old entries.
* The entry points switch from `CronExpr::parse` to `when::parse_local`: slash (`/schedule add every weekday at 9:30
  "cmd" …`; the cron no longer needs quotes, see the grammar in §3.6), `mlc schedule add`, the chordinator's
  `schedule_add` tool (its parameter is now `when`, and `cron` is still accepted), `NewSchedule::validate` and
  sub-zero's `parse_store`.
* Every place listed in the schedules map that shows a cron switches to `describe_cron`: the CLI render and help,
  the UI `schedule_line`, chordinator add/list/too-often, the tool description, `prompt.rs:228`, slash usage and
  errors, and sub-zero's store error and log. The agent tool's description teaches English examples only.

## 2. Events and watches

### 2.1 Agent events (computed in mlcd; sub-zero has no agent state)

| Kind | Fires when | Notes |
|---|---|---|
| `agent_idle{finished}` | An agent goes from Busy to OnlineIdle and stays there for 3 s, has no pending input and no current task. `finished` is true if a `FINISH_PREFIX` post from it arrived in that window. | Token-only `AgentUpserted` re-emits are ignored (edge against the previous lifecycle). The 3 s wait covers the finish post, which lands after the Idle state. |
| `agent_silent{minutes}` | No `MessageCreated`/`MessageDelta`/tool event from the agent for N minutes while it is online (Busy or idle). | N ≥ 5. Checked on a 30 s tick. |
| `agent_waiting_approval{minutes}` | The agent has a pending permission row, a pending Decision card, or `AwaitingPermission`, and the oldest has waited N minutes (N may be 0). | This covers Claude Code agents, which never show AwaitingPermission, and held cards that leave the agent Idle. |
| `agent_failed` | The lifecycle goes to Error. | |
| `agent_out_of_credit` | A usage hold parks the agent (`usage::park`), or a provider says the credit or quota ran out. | |

A watch on `agent_idle` never fires while one of these is true: the agent is waiting for the owner (see §3.3), it is
off, mlcd is quiesced, or a usage hold applies.

### 2.2 Watches (`mlc_protocol::watch`, new, caps `watch.v1`)

```rust
pub struct WatchId(pub u64);
pub enum WatchOn { AgentIdle, AgentSilent { minutes: u32 }, AgentWaitingApproval { minutes: u32 },
                   AgentFailed, AgentOutOfCredit, Timetable { when: String /* English or cron */ } }
pub enum WatchDo { Nudge { text: Option<String> }, TellCoordinator { text: String }, NotifyOwner { text: String } }
pub enum WatchKind { Goal, Nudge, Custom }          // Goal/Nudge are made by /goal and /nudge (§3)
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
  commands and the UI offer goals and nudges, which is all the owner asked for. The general form is still there for
  later.

### 2.3 Who evaluates, and where it is stored

* **mlcd** runs a new service, `crates/mlc-daemon/src/watch.rs` (`watch::start(&core)` in `lib.rs`). It keeps one
  `core.bus.subscribe()` loop plus a 30 s tick. It tracks, per agent: the previous lifecycle, the last output time,
  the pending cards, and the "progress" marks of §2.4. On `Lagged` it rescans `agent_status`, pending permissions
  and pending decisions.
* Watches never run in sub-zero. Sub-zero runs bash commands with no network, and has no agent state.
* Each watch is stored as JSON under the settings key `watch.<id>`, with the counter in `watch.next_id`, and loaded
  at start. Watches are removed in `Core::forget_agent` and on `AgentRemoved`. No migration is needed.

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
* Slash commands are still parsed on the client (`mlc_protocol::slash`). DECISIONS 209 froze the slash table; that
  is lifted for these words only (§7.13).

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
* New coordinator tools (`COORDINATOR_TOOLS`): `goal_set{agent, goal, until?}`, `goal_clear{agent}`,
  `nudge_set{agent, every, message?}`, `nudge_off{agent}`, `watch_list{agent?}`, and `nudge_agent{agent, text}`
  (a one-off tailored nudge). They need no approval: they only send messages, and they are rate-limited (§2.4).
  Coordinator-made watches use the 5-minute floor. Each one is announced in the room it targets.
* A new worker tool, **`goal_done{evidence}`**, is offered only to an agent that has an active goal. It marks the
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

```
mlc goal set @kitsune "finish the rig" [--until "tomorrow at 6pm"]
mlc goal show @kitsune | mlc goal clear @kitsune | mlc goal ls [--project X]
mlc nudge set @kitsune "every 10 minutes" [--message "…"]
mlc nudge off @kitsune | mlc nudge ls
mlc watch ls | mlc watch add @a --on silent:30 --do notify "…" | mlc watch rm <id> | pause | resume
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

* The default list moves from `matches!` (classify.rs:22) into one table in the contract,
  **`mlc_protocol::locks::DEFAULT_LOCKS: &[Lock]`**, with `Lock { names: &[&str], critical: bool, instead: &str }`.
  `mlc-policy` and `mlc-skills` both read it, so the copy in `mlc-skills/src/rules.rs:191` is deleted and the UI
  mock uses it too.
* The owner's changes live in **`policy.toml`** next to the existing `[[rule]]` tables (TOML stays the format, and
  the UI edits the same file):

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
  `is_blocked(&self, argv0) -> Option<&Block>`, and all three checks use it: the classifier, the cp/ln-of-a-blocked-
  binary check (classify.rs:986) and the path-to-binary check (policy.rs:856). A `[[block]]` is a hard deny. Like
  the defaults, it cannot be approved and is not affected by FullAuto.
* `[[rule]] unlock = true` on a **critical** name is ignored from now on, and a warning is logged at load. It still
  works on non-critical names. Today it can unlock anything (§7.15).

### 4.2 The defaults and their replacements

| Commands | Critical | Instead (what the agent is told) |
|---|---|---|
| rm, unlink, rmdir, shred, srm, `find -delete` | yes | Use `delete_file`: it removes the file and can be undone. |
| kill, killall, pkill, xkill | yes | You can't signal processes. Stop a program you left running with `stop_process`. A command you start with bash ends when it finishes or times out: give it `timeout_secs`, and run servers in the same command that uses them. Stop a helper agent with `fire_child`, a workflow with `cancel_workflow`. |
| sudo, su, doas | yes | Nothing runs as admin here. Ask the owner with `ask_user`, giving the exact command and why; keep working meanwhile. |
| shutdown, reboot, halt, poweroff | yes | Never needed. If you think the Mac needs a restart, tell the owner. |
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

The hardcoded delete_file sentence (tools.rs:545, authorize.rs:76) is replaced by one line, the same on both routes:

> `kill` is blocked here. Instead: You can't signal processes. Stop a program you left running with stop_process. A command you start …

It is built by `mlc_protocol::locks::deny_line(program, instead)`. The wire stays as it is: the line is folded into
`PolicyDecision::Deny{reason}`, so no pattern has to change. The other hard denies (piping into a shell, credential
paths) keep their current reasons, each now with a one-line "Instead:" where there is one.

### 4.4 Editing (RPC caps `policy.edit.v1`)

* RPCs: `GetPolicy` returns the defaults (with the effective text and `critical`), the owner's blocks, `unblocked`,
  rules and approvals. `SetBlocks{blocks, unblocked}` validates, writes `policy.toml` (toml_edit, so comments
  survive) and calls `Policy::set_rules`, which takes effect at once with no restart. The approval RPCs are
  `ListApprovals`, `AddApproval{scope, agent?, category?, signature}` and `RevokeApproval`. An attempt to unblock a
  critical command is refused with "`rm` can't be unblocked (deleting must stay undoable); you can change what agents
  are told instead."
* CLI: `mlc policy blocks` (table), `mlc policy block "<match>" --instead "…"`, `mlc policy unblock <name>`,
  `mlc policy instead <name> "…"`, `mlc policy reset <name>`, and `mlc policy approvals ls|add|revoke`.
* UI: a new **Settings → Permissions** page (template: agents_settings.rs). It has four blocks:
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

These fields are added to `PermissionRequest` and `Decision` (additive, `#[serde(default)]`): `deadline_ms:
Option<Millis>`, `recommended: Option<Recommended>`, and `decided_by_timeout: bool` (on the resolution or state).
The recommended option is filled in even when no timeout is set, because the card shows it as the highlighted
button.

| Prompt | Recommended |
|---|---|
| Command asked in Workspace-write (class Ask) | **Allow once** |
| Strict command (asked even in Full-auto), `schedule_add`, a write outside the workspace, network, an unknown tool | **Deny**, with the "Instead" line when there is one |
| Plan (`submit_plan`) | **Approve as written**. The agent may set `if_no_answer: "reject"` on a risky plan. |
| Question (`ask_user`) | Each question's `recommended` answer (the new name of the existing `default`). For a choice without one, the first option; for free text without one: "No answer: decide yourself and say what you assumed." |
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
  These are the existing `Approval` scopes, now reachable.
* **Plans:** the agent inspector has "Plans from this agent: Ask me / Approve the next one / Always approve"
  (setting `agent.<id>.plans` = `ask|next|always`). It is checked in `general_plan` before a card is made.
  "Approve the next one" turns back to Ask after use. An auto-approved plan is still posted as a card marked
  "pre-approved".

## 6. Build waves and file ownership

Every package keeps to its own files. Contract changes are additive only (no `API_LEVEL` bump; new caps strings:
`watch.v1`, `policy.edit.v1`, `approvals.timeout.v1`, `schedule.once.v1`). Tests set `MLC_HOME` to a temp dir,
use `custom:mock` agents and sub-zero `MLC_SUBZERO=inproc`.

**Wave 1 (alone): P1 contract and scaffolding**
* Files: `crates/mlc-when/**` (new); root `Cargo.toml` (workspace deps and member); `mlc-protocol/{Cargo.toml,
  lib.rs, when.rs, watch.rs, locks.rs, cron.rs (next_fire_local), schedule.rs, model.rs, decision.rs, rpc.rs,
  build.rs, tuning.rs, slash.rs}`; `mlc-agent/src/env.rs` (new `AgentEnv::goal_done` default and the
  `CoordinatorAction` variants); `mlc-daemon/src/{handlers.rs, server.rs, lib.rs}`, which get dispatch arms and
  `start` calls to **stub** modules `watch.rs`, `policy_edit.rs` and `approvals.rs` (they return "not built yet").
* Tests: the whole §1.4 table, round trips (`describe_cron(parse(x).cron)` is English for 30 sample crons, none
  containing `*`); `next_fire_local` passes the moved New York DST test; serde round trips with old JSON (missing
  fields); slash parse of every §3.1 and §3.6 line; `cargo check --workspace` is green.

**Wave 2 (parallel)**
* **P2 Schedules in English.** Files: `mlc-subzero/src/schedules.rs` (+ tests), `mlc-daemon/src/{schedules.rs,
  subzero.rs}`, `mlc-cli/src/schedule.rs`. Tests: an old `schedules.toml` loads unchanged and keeps its comments;
  English add round-trips through the file; a one-shot fires once and is removed (inproc, `ManualClock`); a one-shot
  is refused without `schedule.once.v1`; `mlc schedule ls` output contains no cron.
* **P3 Watches, goals, nudges.** Files: `mlc-daemon/src/watch.rs` (+ `watch/`), `chordinator.rs`, `agents.rs`
  (forget); `mlc-agent/src/{tools/coordinator.rs, tools/goal.rs (new), prompt.rs}`. Tests (e2e, mock): goal set →
  mock agent goes idle → nudge within 5 s, authored @chordinator; finish then idle → "Step done" text; `goal_done`
  ends it; 3 no-progress nudges wake the coordinator and 6 pause the goal; no idle nudge while a permission or plan
  card is pending (exactly one waiting text); cap of 20 an hour; `/nudge every 10 minutes` with a manual clock;
  usage hold parks and does not repeat; persistence across a daemon restart; `forget_agent` removes the watches.
* **P4 Blocked commands.** Files: `mlc-policy/src/**`, `mlc-skills/src/{rules.rs, scan.rs}`,
  `mlc-daemon/src/{authorize.rs, policy_edit.rs}`. Tests: every default has an "Instead" line; `rm`/`kill`/`sudo`
  deny lines; a custom block denies in FullAuto; `[defaults] unblocked = ["rm"]` is refused while `["defaults"]`
  works; `unlock = true` on a critical name is ignored; cp of a custom-blocked binary is denied; `SetBlocks` writes
  `policy.toml`, keeps comments and takes effect without a restart; the Claude Code route uses `mcp__malachite__`
  names.
* **P5 Approval timeouts and detach.** Files: `mlc-daemon/src/{gate.rs, approvals.rs, plans.rs, env.rs}`,
  `mlc-agent/src/{tools.rs, tools/plan.rs}`. P5 also applies the §4.3 `deny_line` call in tools.rs and registers
  `goal_done`, which is defined in P3's `tools/goal.rs`. Tests: timeout none means waiting more than 1 h (manual
  clock) with no resolution; a 30 min timeout gives Allow once for Ask, Deny for strict, approve for a plan,
  recommended answers for a form, and nothing for a skill grant; turning the timeout on resolves nothing at once;
  "Wait for me" clears the deadline; detach after 2 min returns HELD and a later allow delivers the whole call plus a
  one-use ticket; plan pre-approval `next` is used once.

**Wave 3 (parallel, after wave 2 merges)**
* **P6 CLI.** Files: `mlc-cli/src/{cli.rs, goal.rs, nudge.rs, watch.rs, policy.rs, format.rs}`. Tests: snapshot
  output of `goal`/`nudge`/`watch`/`policy blocks`/`approvals`, all in English.
* **P7 UI state and chat.** Files: `mlc-ui-state/src/{agentic.rs, store.rs, state.rs, mock.rs, mock/**}`,
  `mlc-ui-chat/src/{parts.rs, chat/decisions/**, chat/composer.rs}`, and the agent header chip files. Tests:
  `describe_reply` for every new response; countdown text at 27 min, 59 s and 0 for a fixed clock; slash suggestions
  count updated (`ui-state/tests/agentic.rs`, `ui-chat/tests/composer*.rs`); the offscreen layout check of the
  goal chip and the timeout chip.
* **P8 Settings and inbox.** Files: `mlc-ui-app/src/app/{settings.rs, permissions_settings.rs (new),
  tools/inbox.rs, lib.rs (status bar)}`. Tests: on mock data, a critical row can't be toggled, the replacement
  edit round-trips, the timeout box suggests 30 min, and inbox rows show the deadline.

After wave 3: copy §7 into DECISIONS.md, update ARCHITECTURE.md (mlc-when in the layout, the policy section, the
daemon services list), release build, restart mlcd, relaunch, and check live with an OpenRouter agent (kitsune).

## 7. Decisions taken (to append to docs/DECISIONS.md as 282 onward)

1. Times in English live in a new leaf crate, `mlc-when` (hron, interim and jiff only), re-exported by
   mlc-protocol. Slash parsing in the protocol needs it, and the three libraries stay behind one API.
2. `CronExpr` stays the only evaluator for repeating timetables. hron only parses and describes, because its next
   time is in UTC.
3. Every time means the Mac's local zone. An explicit `in <zone>` is refused, and one-shots are stored as instants.
4. A raw cron string is never shown to a person. The only exceptions are `mlc schedule ls --cron` and a tooltip.
5. Times of day are shown in the 12-hour form ("9:30 am").
6. Schedules gain one-time runs (`once_at_ms`, caps `schedule.once.v1`), which are removed after they run. Existing
   `schedules.toml` files need no migration.
7. Watches and nudges run in mlcd, never in sub-zero. They are stored as settings keys `watch.<id>`, with no new
   table.
8. A goal nudge comes from a daemon template, posted as @chordinator, at once and without tokens. The coordinator
   LLM is woken only after 3 nudges without progress, or when asked.
9. Coordinator goal and nudge tools need no owner approval. They only send messages and have a 5-minute floor.
10. `finish_task` never ends a goal. Only `goal_done{evidence}`, the owner, `until`, or a pause does.
11. Storm limits: a 1 min cooldown, 20 nudges an hour per agent, the coordinator told after 3 nudges without
    progress, and a pause after 6.
12. An agent waiting on the owner gets at most one "keep working on other parts" nudge per card, and never a
    retry prompt.
13. The slash table (DECISIONS 209) is unfrozen for `goal`, `goals`, `nudge` and `nudges`. `/schedule add` takes
    English without quotes.
14. The default blocked list moves to `mlc_protocol::locks`, one table shared by policy and skills, each entry with
    a replacement line.
15. Critical defaults (deleting, killing, admin, disks/boot, persistence, security) can't be unblocked, and
    `unlock = true` on them is now ignored. Only their replacement text can change.
16. The agent's deny line is folded into `PolicyDecision::Deny{reason}`, with no new wire field. The delete_file
    sentence is no longer added to every deny.
17. "Nudge" now means the autonomy feature. The guard's after-call advice is called "tool hint" in docs; the code
    names are unchanged.
18. The approval timeout is off by default. The suggested value is 30 minutes and the minimum is 5. Turning it on
    measures pending prompts from that moment.
19. The recommended option for an asked command is Allow once. Strict, outside-the-workspace, network and
    unknown-tool prompts recommend Deny. Plans recommend Approve unless the agent sets `if_no_answer: "reject"`.
20. Skill grants are never decided by timeout, and a landing on `main` is never allowed by one.
21. A tool call still waiting after 2 minutes returns HELD to the agent, so it keeps working. A later allow sends
    the whole call and a one-use ticket valid for 1 hour.
22. Plans can be pre-approved per agent (`ask|next|always`). Pre-approved plans are still posted as cards.
23. Out of credit or failed agents are never nudged. Their goals pause and resume when the hold lifts.
24. Setting a goal turns an offline agent on.

## 8. Owner additions (Dec 20, after the first draft)

The goal is that **@chordinator coordinates a swarm on its own**, driven by subscriptions and schedules. Half of
it is fixed rules (parsers, templates, watches: instant, free, predictable), half is agents' judgement.

### 8.1 More events, and the coordinator subscribes
* Add `agent_online` (lifecycle goes Offline → online) and `agent_offline` to §2.1, plus `agent_finished` (a
  `finish_task` post arrived; today it hides inside `agent_idle{finished}`, which stays).
* New coordinator tools `watch_add{agent, on, note?}` / `watch_rm{id}`: the coordinator **subscribes itself**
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
* A new project's @chordinator on the `claude` CLI uses **`haiku`** (not `sonnet`) when no model is chosen; the
  owner can still pick any model in the UI. (`chordinator.rs` `ensure`; P3.) Other providers keep their default.
* The coordinator's prompt (P3, `prompt.rs`) is rewritten for this job: read the digest, decide the next step,
  use `goal_set`/`nudge_agent`/`assign_task`, keep messages short. A fallback rule from the owner: when a worker
  is out of credit or failed twice, hand its goal to the agent the owner named as fallback (`goal_set` on it,
  with "bring <branch> in with merge_branch first").

### 8.3 Workers fan out
* Kitsune could have run its image requests in parallel (unwaited `ask_child`) but never did. The worker prompt
  (P3) gets two lines: "Independent pieces of work go out together: several `ask_child` with `wait: false`, or
  several helpers, then collect the reports," and "On a rate limit, wait and retry one at a time."

### 8.4 The owner picks the image maker (P3 owns `capabilities.rs` for this one item)
* Done already in main: the automatic image maker prefers the direct Google route over OpenRouter, then price.
* New setting `helpers.image_maker` = `auto` | `{provider, model}` | `off`, validated like `helpers.vision`
  (`check_setting`; must make images). Settings → Models shows it next to the vision helper (P8).
