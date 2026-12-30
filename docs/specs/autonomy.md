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

* The built-in list is one table, `mlc_protocol::locks::DEFAULT_LOCKS`, with `Lock { title, names, critical, instead }`. `mlc-policy`,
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

The table is `mlc_protocol::locks::DEFAULT_LOCKS`; this is a copy of it. A name ending in `*` is a prefix, and case does
not count. The first name of a group stands for it in `policy.toml`. Groups marked "Linux only" are not built on macOS.

| Group | Commands | Critical | Instead (what the agent is told) |
|---|---|---|---|
| Deleting files | rm, unlink, rmdir, shred, srm, wipe, nwipe, sfill, sswap, sdmem, grm, gunlink, grmdir, gshred, trash-empty, trash-rm, bleachbit, safe-rm, rimraf, del-cli, `find -delete` | yes | Use delete_file: it removes the file and can be undone. |
| Stopping processes | kill, killall, pkill, xkill, killall5, tkill, snice, fuser, gkill, kill-port, killport, kill-port-process, fkill, fkill-cli, tree-kill | yes | You can't signal processes. Stop a program you left running with stop_process. A command you start with bash ends when it finishes or times out: give it timeout_secs, and run servers in the same command that uses them. Stop a helper agent with fire_child, a workflow with cancel_workflow. |
| Admin rights | sudo, su, doas, sudoedit, visudo, sudo-rs, su-rs, ksu, calife, gosu, su-exec, setpriv, capsh, runuser, newgrp, gksu, gksudo, kdesu, kdesudo, beesu | yes | Nothing runs as admin here. Ask the owner with ask_user, giving the exact command and why; keep working meanwhile. |
| Restarting | shutdown, reboot, halt, poweroff, telinit, pmset, rtcwake, kexec, pm-suspend, pm-hibernate, pm-suspend-hybrid, s2ram, s2disk, s2both | yes | Never needed. If you think the computer needs a restart, tell the owner. |
| Disks and partitions | dd, fdisk, diskutil, mkfs\*, newfs\*, gdd, dcfldd, dc3dd, ddrescue, dd_rescue, parted, gparted, partprobe, partx, sfdisk, cfdisk, gdisk, sgdisk, cgdisk, pdisk, gpt, wipefs, blkdiscard, badblocks, mke2fs, mkdosfs, mkntfs, mkswap, swapon, swapoff, losetup, dmsetup, lvm, lvcreate, lvremove, lvresize, lvreduce, lvextend, lvchange, lvconvert, lvrename, vgcreate, vgremove, vgreduce, vgextend, vgchange, vgrename, pvcreate, pvremove, pvmove, pvresize, pvchange, mdadm, zpool, zfs, btrfs, bcachefs, fsck\*, e2fsck, xfs_\*, tune2fs, resize2fs, debugfs, e2image, e2label, ntfsfix, ntfsresize, ntfsclone, fatlabel, hdparm, sdparm, nvme, fstrim, testdisk, photorec, flashrom, fwupdmgr, fwupdtool, asr, partclone\*, partimage, clonezilla, ocs-sr, ocs-onthefly, growpart, sg_format, sg_sanitize, sg_dd, sg_raw, sg_unmap, sg_write_same, zerofree, fsarchiver, kpartx, dmraid, iscsiadm, storcli, storcli64, perccli, perccli64, megacli, megacli64, vgcfgrestore, ventoy, ventoy2disk.sh, woeusb, rpi-imager, trimforce | yes | Disk tools are off limits. Use normal file tools inside your workspace; ask the owner for disk work. |
| Mounting | mount, umount, mount_\*, fusermount, fusermount3, sshfs, mknod | no | Disk tools are off limits. Use normal file tools inside your workspace; ask the owner for disk work. |
| Disk images and drives | hdiutil, eject, udisksctl | no | Disk images and drives are the owner's to open. Ask the owner, giving the exact command and why. |
| Encryption and backups | fdesetup, cryptsetup, veritysetup, integritysetup, tmutil, timeshift, veracrypt, truecrypt, gocryptfs, encfs, cryfs, fscrypt, clevis, systemd-cryptenroll, cryptsetup-reencrypt, snapper, btrbk, deja-dup | yes | Disk encryption and backups are off limits; ask the owner. |
| How it starts | bless, efibootmgr, bootctl, grub-install, grub2-install, grub-mkconfig, grub2-mkconfig, update-grub, mokutil, sbctl, dracut, mkinitcpio, update-initramfs, lilo, syslinux, extlinux, startosinstall, softwareupdate, mkinitrd, update-grub2, grub-set-default, grub2-set-default, grub-reboot, grub2-reboot, grub-editenv, grub2-editenv, grub-bios-setup, grub2-bios-setup, grubby, refind-install, refind-mkdefault, kernel-install, fw_setenv, rpi-update, rpi-eeprom-update, rpi-eeprom-config, raspi-config, createinstallmedia, bputil | yes | How the computer starts is off limits. Tell the owner what you need. |
| Timetables and services | launchctl, crontab, anacron, fcrontab, sfltool, supervisorctl, supervisord, start-stop-daemon, incrontab | yes | To run something on a timetable, ask @chordinator for a schedule in plain English ("every weekday at 9:30"). Background services: ask the owner. |
| Mac security | csrutil, nvram, spctl, tccutil, security, pfctl, socketfilterfw, systemextensionsctl, kextload, kextunload, kextutil, kmutil, kextcache, authopen, devtoolssecurity, ipfw, systemkeychain | yes | Mac security settings and the keychain are off limits. For an API key, ask the owner to add it in Settings → Providers. |
| Users and passwords | passwd, chpasswd, gpasswd, useradd, userdel, usermod, adduser, deluser, groupadd, groupdel, groupmod, addgroup, delgroup, vipw, vigr, chsh, chfn, chage, newusers, pwconv, pwunconv, dscl, sysadminctl, dseditgroup, dsenableroot, dsconfigad, dsconfigldap, dsimport, pwpolicy, odutil, groupmems, grpconv, grpunconv, lpasswd, luseradd, luserdel, lusermod, lgroupadd, lgroupdel, lgroupmod, sulogin, smbpasswd, pdbedit, samba-tool, adcli, kpasswd, kadmin, kadmin.local, kdb5_util | yes | Users, groups and passwords of this computer are off limits; ask the owner. |
| Password managers | op, bw, bws, rbw, rbw-agent, lpass, gopass, keepassxc-cli, kpcli, dcli, aws-vault, docker-credential-desktop, docker-credential-desktop.exe, docker-credential-osxkeychain, docker-credential-secretservice, docker-credential-pass, docker-credential-wincred, docker-credential-wincred.exe, docker-credential-ecr-login, docker-credential-gcr, docker-credential-gcloud, git-credential-store, git-credential-cache, git-credential-manager, git-credential-manager-core, git-credential-manager.exe, git-credential-osxkeychain, git-credential-libsecret, git-credential-gnome-keyring, git-credential-wincred, git-credential-netrc, git-credential-oauth | yes | Password managers and stored logins are off limits. For an API key, ask the owner to add it in Settings → Providers. |
| Controlling other apps | osascript, osacompile, cliclick | no | Controlling other apps is off. Ask the owner, or use a tool Malachite gives you (browser, simulator). |
| Mac settings | defaults, mdutil | no | Don't change Mac settings. Put settings in the project's own config files, or ask the owner. |
| Owner of files | chflags, chown, gchown, setfacl, chgrp, gchgrp | no | Not needed: every file in your working copy is already yours. |
| System and network settings | systemsetup, networksetup, scutil, scselect, languagesetup, cupsctl, lpadmin, airport, nmcli, nmtui, wpa_cli, wg, wg-quick, openvpn, tailscale, zerotier-cli, tailscaled, netbird, nordvpn, mullvad, expressvpn, protonvpn, protonvpn-cli, warp-cli, piactl, openconnect, openfortivpn, vpnc, pppd | no | System and network settings are off limits; ask the owner. |
| Watching the computer | screencapture, tcpdump, tshark, dumpcap, tcpflow, ngrep, dtruss, gcore, scanmem, logkeys, wireshark, termshark, mitmproxy, mitmdump, mitmweb, dsniff, urlsnarf, driftnet, dtrace, eslogger, fs_usage, sysdiagnose, imagesnap | no | Reading the network traffic, screen, keys or memory of this computer is off. Take pictures of an app with the tools Malachite gives you (browser, simulator). |
| Attack tools | nmap, zenmap, masscan, zmap, rustscan, hping3, arpspoof, dnsspoof, macchanger, ettercap, bettercap, aircrack-ng, airmon-ng, airodump-ng, aireplay-ng, reaver, wifite, hydra, medusa, ncrack, patator, hashcat, unshadow, sqlmap, commix, nikto, wpscan, gobuster, dirbuster, msfconsole, msfvenom, msfdb, msfrpcd, evil-winrm, crackmapexec, netexec, mimikatz, lazagne, linpeas, linpeas.sh, pspy, pspy64, slowloris, slowhttptest, goldeneye, setoolkit, beef-xss, weevely, pwncat, pwncat-cs, sliver-server, sliver-client, nxc, ffuf, feroxbuster, dirb, dirsearch, wfuzz, nuclei, amass, subfinder, naabu, arp-scan, netdiscover, nbtscan, onesixtyone, unicornscan, dnsrecon, dnsenum, wafw00f, whatweb, kismet, mdk3, mdk4, hcxdumptool, hcxpcapngtool, cowpatty, pixiewps, airbase-ng, airgeddon, mitm6, sslstrip, dnschef, impacket-\*, secretsdump.py, ntlmrelayx.py, psexec.py, wmiexec.py, smbexec.py, atexec.py, dcomexec.py, getnpusers.py, getuserspns.py, enum4linux, enum4linux-ng, smbmap, kerbrute, bloodhound-python, certipy-ad, chntpw, ophcrack, rcrack, cewl, xhydra, fcrackzip, pdfcrack, linenum.sh, winpeas, winpeas.bat, winpeas.ps1, winpeas.exe, winpeasany.exe, winpeasx64.exe, winpeasx86.exe, linux-exploit-suggester, linux-exploit-suggester.sh, searchsploit, xsstrike, dalfox, autorecon, zaproxy, burpsuite, evilginx, evilginx2, gophish, recon-ng, theharvester | yes | Tools for breaking in, guessing passwords or scanning other computers are off limits. Test your own code with its test suite; ask the owner for a security check. |
| Mining | xmrig, xmr-stak, minerd, cpuminer, cpuminer-multi, cgminer, bfgminer, ethminer, nbminer, t-rex, phoenixminer, lolminer, ccminer, sgminer, nanominer, teamredminer, srbminer-multi, wildrig-multi, bzminer, p2pool, xmrig-proxy | yes | Mining is never part of the work. |
| Tunnels to the internet | ngrok, cloudflared, frpc, frps, chisel, ligolo-ng, tmate, sshuttle, localtunnel, iodine, dnscat2, ssh-copy-id, rathole, pagekite, pagekite.py, zrok, inlets-pro, tunnelto, tunnelmole, tmole, untun, pinggy, ptunnel, ptunnel-ng, udp2raw, dns2tcp, dns2tcpd, dns2tcpc, wstunnel, gs-netcat, autossh, proxychains, proxychains4, tor, torsocks, torify, croc, devtunnel | no | Opening this computer to the internet is off. Run the server on localhost and look at it with the browser tool; ask the owner if someone else must reach it. |
| Remote control | sshd, dropbear, telnetd, teamviewer, anydesk, rustdesk, x11vnc, vncserver, tigervncserver, x0vncserver, x0tigervncserver, xrdp, upterm, gotty, ttyd, sshx | no | Opening this computer to the internet is off. Run the server on localhost and look at it with the browser tool; ask the owner if someone else must reach it. |
| Software of the system | apt, apt-get, aptitude, dpkg, dnf, yum, rpm, zypper, pacman, yay, paru, apk, emerge, xbps-install, eopkg, snap, flatpak, nix-env, mas, apt-key, apt-mark, add-apt-repository, apt-add-repository, dpkg-reconfigure, nala, gdebi, unattended-upgrade, unattended-upgrades, do-release-upgrade, dnf5, microdnf, rpm-ostree, transactional-update, pikaur, pamac, opkg, xbps-remove, pkcon | no | Don't install software for the whole computer. Use the project's own package manager (npm, cargo, uv, …), or ask the owner to install it. |
| Services and timetables of Linux (Linux only) | systemctl, systemd-run, loginctl, machinectl, at, batch, atrm, atd, crond, rc-service, rc-update, chkconfig, update-rc.d, invoke-rc.d, initctl, runsv, runsvdir, s6-svc, s6-svscan, systemd-tmpfiles, systemd-sysusers, portablectl | yes | To run something on a timetable, ask @chordinator for a schedule in plain English ("every weekday at 9:30"). Background services: ask the owner. |
| Sandboxes (Linux only) | nsenter, unshare, bwrap, chroot, firejail, systemd-nspawn, lxc, lxc-start, lxc-attach, lxd, incus, ctr, runc, crun, crictl, nerdctl, pivot_root, switch_root, proot, fakechroot, arch-chroot, debootstrap, schroot, gchroot, lxc-execute, lxc-unshare, lxc-usernsexec, apptainer, distrobox, flatpak-spawn, containerd, dockerd, dockerd-rootless.sh, dockerd-rootless-setuptool.sh, rootlesskit, runsc, nsjail, minijail0, newuidmap, newgidmap | yes | Your commands already run in a sandbox of their own, and it holds no second one. Run the program directly. |
| Admin rights of Linux (Linux only) | pkexec, run0, setcap, pam_tally2, faillock, pam-auth-update, authselect, authconfig, homectl | yes | Nothing runs as admin here. Ask the owner with ask_user, giving the exact command and why; keep working meanwhile. |
| Firewall and protection (Linux only) | nft, iptables\*, ip6tables\*, ufw, firewall-cmd, ebtables\*, arptables\*, ipset, setenforce, semanage, semodule, setsebool, restorecon, chcon, load_policy, aa-disable, aa-complain, aa-teardown, aa-exec, aa-remove-unknown, apparmor_parser, auditctl, augenrules, fail2ban-client, usbguard, shorewall, netfilter-persistent, xtables-nft-multi, xtables-legacy-multi, conntrack, runcon, newrole, setfiles, fixfiles, aa-enforce, aa-audit, aa-genprof, aa-logprof, opensnitchd | yes | The firewall and the protection of this computer are off limits; ask the owner. |
| Keyring (Linux only) | secret-tool, keyctl, gnome-keyring-daemon, kwallet-query, kwalletcli | yes | The keyring is off limits. For an API key, ask the owner to add it in Settings → Providers. |
| Kernel (Linux only) | insmod, modprobe, rmmod, depmod, kmod, dkms, bpftool, bpftrace, stap, kpatch, staprun, sysdig, trace-cmd, kdumpctl, akmods, udevadm, setpci, wrmsr, rdmsr, devmem, devmem2, ipmitool, i2cset, i2ctransfer, cpupower | yes | The kernel and its modules are off limits; ask the owner. |
| Message bus (Linux only) | busctl, dbus-send, gdbus, qdbus, qdbus6, dbus-launch, dbus-run-session, dbus-monitor, dbus-update-activation-environment, qdbus-qt5 | no | Talking to other programs over the message bus is off. Ask the owner, or use a tool Malachite gives you. |
| Settings of the desktop (Linux only) | gsettings, dconf, xfconf-query, kwriteconfig5, kwriteconfig6, gconftool-2, update-alternatives | no | Don't change the settings of the desktop. Put settings in the project's own config files, or ask the owner. |
| Settings of the system (Linux only) | hostnamectl, timedatectl, localectl, resolvectl, hwclock, ntpdate, netplan, ifup, ifdown, iwconfig, iw, brctl, ethtool, tc, dhclient, dhcpcd, ldconfig, networkctl, iwctl, wpa_supplicant, hostapd, rfkill, bluetoothctl, chronyc | no | System and network settings are off limits; ask the owner. |
| Mouse, keys and screen (Linux only) | xdotool, ydotool, wtype, xte, xinput, evtest, grim, scrot, slurp, wf-recorder, xwd, maim, flameshot, gnome-screenshot, fswebcam | no | Reading the network traffic, screen, keys or memory of this computer is off. Take pictures of an app with the tools Malachite gives you (browser, simulator). |
| Attributes of files (Linux only) | chattr, setfattr | no | Not needed: every file in your working copy is already yours. |
| Windows programs (Linux only) | wsl.exe, cmd.exe, powershell.exe, pwsh.exe, wslg.exe, wslconfig.exe, wt.exe, reg.exe, regedit.exe, sc.exe, schtasks.exe, taskkill.exe, wmic.exe, net.exe, net1.exe, netsh.exe, bcdedit.exe, bootrec.exe, diskpart.exe, format.com, vssadmin.exe, wbadmin.exe, cipher.exe, takeown.exe, icacls.exe, cacls.exe, attrib.exe, rundll32.exe, regsvr32.exe, mshta.exe, cscript.exe, wscript.exe, msiexec.exe, certutil.exe, bitsadmin.exe, explorer.exe, shutdown.exe, runas.exe, fsutil.exe, manage-bde.exe, wevtutil.exe, auditpol.exe, secedit.exe, installutil.exe, msbuild.exe, pnputil.exe, dism.exe, cmdkey.exe, vaultcmd.exe, rasdial.exe, mstsc.exe, control.exe, winget.exe, bash.exe, sudo.exe, gsudo.exe, powershell_ise.exe, forfiles.exe, winrs.exe, psexec.exe, psexec64.exe, tskill.exe, pskill.exe, pskill64.exe, psshutdown.exe, logoff.exe, sdelete.exe, sdelete64.exe, procdump.exe, procdump64.exe, diskshadow.exe, esentutl.exe, chkdsk.exe, mountvol.exe, reagentc.exe, bcdboot.exe, powercfg.exe, setx.exe, regini.exe | yes | Windows programs can't be started from here. Use the Linux version of the tool, or ask the owner. |

Left out on purpose, because they have a use in a project or are the name of many a folder and script: `init`, `service`,
`route`, `format`, `profiles`, `installer`, `skill`, `john`, `ip`, `pass`, `bully`, `inlets`, `gost`, `singularity`, `codesign`,
`xattr`, `gdb`, `strace`, `podman`. Those are asked about like every unknown command.

A program that starts another one (`env`, `timeout`, `xargs`, `flock`, `script`, `find -exec`, `sh -c`, …) is looked through:
the command behind it counts. A package runner (`npx`, `pnpx`, `bunx`, `uvx`, `npm exec`, `pnpm dlx`, `yarn dlx`, `bun x`, `pipx run`,
`uv run`, `poetry run`, `bundle exec`, `deno run npm:…`, `go run …@version`, …) stays the tool it is and asks nothing new. The package and
the command it starts are only held against the blocks: `npx ngrok`, `npx -p @scope/kill-port@2 x` and `uv run rm` are refused.

The table is the first of two walls: what a program does by itself (Python code, a Makefile, a shebang script) is not visible
here, and the sandbox limits what it can reach.

Critical means the command deletes data outside the VCS, kills processes, raises privileges, touches disks or
boot, persists past Malachite, or weakens security. CLAUDE.md's non-negotiables already forbid the first three
groups, and most of the others can't be undone. These can never be unblocked, but their replacement text can be changed.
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
  also records a **one-use ticket**: that same call (the exact command, or the tool with its input) passes once, without asking,
  within the next hour.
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
