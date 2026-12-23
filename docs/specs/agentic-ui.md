# Agents in rooms: lifecycle, coordinator, mentions, schedules, files

**Built and in use:** all five parts and "Files between agents".

**Not built:** see "What is missing" at the end.

Agents live in rooms of a project like people in a chat. This document says how they are turned on and off, who gets a
message, what runs on a timetable, and how files are sent and shown. Goals, nudges and watches build on it:
`docs/specs/autonomy.md`. Several agents working on one job: `docs/specs/pragma.md`.

## Part 1: Lifecycle

| State | Means | From `AgentState` |
|---|---|---|
| online | ready; the next message starts a turn | `Idle` |
| busy | thinking, running a tool, waiting for an approval | the working states |
| error | the last turn failed; the next message is the retry | `Failed` |
| offline | turned off; record, room, branch and working copy stay | `Stopped` |

* **Finishing a task does not end an agent.** `finish_task` brings it back to online. Its working copy, branch and builds stay;
  only the temporary folder of the sandbox goes. What becomes of builds: `docs/specs/build-store.md`.
* **Limit.** At most `agents.max_online` agents are online at once (8 when not set; the Chordinator does not count, and with the
  default an agent that only waits for its workflow does not count either). One more turns off the agent that has been idle the
  longest. A busy agent, or one with a message waiting, is never turned off for it. When all are busy, the request is refused.
* **Idle process.** After 10 minutes without work the backend process of an agent ends (`claude -p` for example). The agent stays
  online, and the next message resumes the conversation.
* **Restart.** When mlcd starts, the agents that were online come back, the most recently active first, up to the limit.
* **Turning off a busy agent** asks first (`--confirm`). Its turn is cancelled cleanly.
* **An agent in error** takes messages: the next one is the retry. If its process is gone, it is started for the message; if that fails,
  a line in the room says why and the message waits. An agent that was fired takes nothing.

In the message box: `/agent on @name`, `/agent off @name [--confirm]`, `/agent status`. In a terminal:

```sh
mlc agent spawn Malachite --name wid --provider custom:mock --model mock --mode workspace-write
mlc agent status
mlc agent off @wid
mlc agent on @wid
```

Code: `crates/mlc-daemon/src/lifecycle.rs`, `crates/mlc-protocol/src/lifecycle.rs`.

## Part 2: The Chordinator

Every project has a built-in agent `@chordinator` in its own channel `#chordinator`. It cannot be turned off or removed.

* **It coordinates and does no work itself.** It has no file tools and no shell. Its tools: `agent_status`, `agent_on`, `assign_task`,
  `schedule_add|list|remove`, `goal_set|clear`, `nudge_set|off|agent`, `watch_add|rm|list`, `list_channels`, `read_channel`,
  `post_message`, `memory_search|get|write`, and `spawn_agent`, `ask_child`, `list_children`, `fire_child` when spawning is on.
* **It looks into the memory first.** `assign_task` is refused until it has called `memory_search` in the same turn. It passes the ids of the
  records that matter to the worker.
* **Nobody gets a message twice.** `assign_task` is refused for an agent the message already reached.
* **Its prompt is a file:** `agents/chordinator.md` in the data folder. Edits stay; a new default of a release is merged into it, or put
  beside it as `chordinator.md.new`.

**The rule for a message that names no agent**, in this order:

1. The channel has a default agent in `routing.toml`: that agent.
2. Agents live in the room: they get it.
3. It looks like a request (first word or beginning, lists in the file): the Chordinator.
4. Otherwise it stays chat.

`routing.toml` in the data folder is read for every message, so an edit works at once. When it cannot be read, steps 1 and 3 are left
out and the room says why.

Code: `crates/mlc-daemon/src/chordinator.rs`, `crates/mlc-agent/src/tools/coordinator.rs`, `crates/mlc-daemon/src/routing.rs`.

## Part 3: Mentions

* `@name` anywhere in a message hands it to that agent of the project, several names to each of them. Then the rule of Part 2 and the
  room's own agents are left out.
* The agent gets the text without the mentions, and who mentioned it (`mentioned_by`).
* `@` in the message box opens a list: online agents first, `@chordinator` always.
* **Workers and `@chordinator` in one message:** the workers do the work, the Chordinator only coordinates.
* **An unknown name** shows an error at that name; the message is kept. If no name in it exists (`@types/node`, a typo), the message is
  routed like one without names.
* **An agent that is off** does not get the message. The app offers "Bring online", which hands it over. In a terminal:

```sh
mlc send @wid "hello" --wait     # posts and shows the answer
mlc send @wid "hello"            # agent off: "not delivered, only kept in Malachite/#wid", exit code 3
mlc send @wid "ask @bob"          # goes to bob alone: says so, and --wait does not wait
```

  A message to an agent that is off is not handed over later by itself: send it again. (Files are different, see below.)

Code: `crates/mlc-protocol/src/mention.rs`, `crates/mlc-daemon/src/routing.rs`.

## Part 4: Schedules

Sub-zero runs shell commands on a timetable and mlcd posts what they print.

```sh
mlc schedule add "*/5 * * * *" "date" --label five      # every 5 minutes; plain English works too
mlc schedule list
mlc schedule pause 1
mlc schedule resume 1
mlc schedule remove 1
```

* **When:** English ("every weekday at 9:30", "in 2 hours", "tomorrow at 3pm") or five cron fields, in the time zone of the Mac. A
  one-time schedule is removed after its run. In the message box: `/schedule add <when> "<command>" [#channel | @agent] "<label>"`.
* **How:** `bash` in the home folder, at most 30 minutes, as a supervised process of its own.
* **Where the output goes** (`--to`): a text channel, an agent, or without a target `#schedules` in the system category. An agent gets the
  output as data, not as instructions. If it is off, the output is only posted in its room.
* **What is posted:** label, command, exit code, duration, the last 16 KiB of output. A failed command stays scheduled.
* **Missed runs** (the Mac was asleep or off): one run afterwards, not one per missed time.
* Bad times and identical schedules are refused with a reason.
* The list is one file, `subzero/schedules.toml` in the data folder. Edits by hand and comments in it are kept.

Runs are delivered at least once: sub-zero keeps up to 200 results until mlcd has posted them.

Code: `crates/mlc-subzero/src/schedules.rs`, `crates/mlc-daemon/src/schedules.rs`, `crates/mlc-protocol/src/{schedule,cron}.rs`.

## Part 5: Copy, attach, show files

* **Copy:** every message and every code block has a copy button. It copies the exact text.
* **Attach:** the button in the message box, drag and drop, or paste. A file may have 25 MiB (setting `attachments.max_bytes`); a bigger one is
  refused with a clear message.
* **Stored** once per name and content in the data folder. Messages hold only the id. The content is checked on every read.

| File | Shown as |
|---|---|
| Image | preview; a click opens it large |
| Text, code | with colours, folded after 40 lines |
| Markdown, CSV, JSON | rendered text, a table, indented |
| Audio, video | a player bar, a card with a picture |
| PDF, zip | a card; a PDF with a picture of its first page |
| HTML and everything else | a link to save; the content is never read or run |

The same rules hold for files of people and of agents. How a model gets to see an attachment: `docs/specs/capabilities.md` §5.

Code: `crates/mlc-daemon/src/attachments.rs`, `crates/mlc-ui-chat/src/attachment.rs`, `crates/mlc-ui-chat/src/chat/{attachments,composer}.rs`.

## Files between agents

The tool `send_files {"to": "@name", "paths": […], "text": "…"}` hands files or whole folders to any agent of the project. No question to
the owner, no commit, no merge. Chat agents and Claude Code agents have it. The Chordinator has no files and cannot send, but it can
receive. Capability `files.send.v1`.

* **What may go.** 1 to 64 paths from the sender's working copy or inbox, at most 10,000 files, 2,000 characters of text. Links are followed
  first, and the place they lead to is judged. A path outside, in `.git`, in the skill shelves or in a credential folder refuses the call.
  Inside a folder such entries are left out and listed in the answer.
* **Where they land.** In a new folder `from-<sender>-<n>` in the receiver's inbox, as copies of its own. On APFS they take no extra space. All
  arrive or none. They stay as long as the agent; removing the agent deletes its inbox.
* **How the receiver learns of it.** A message from the sender with the text, the folder and up to 20 names. A busy agent reads it next, one that
  waits for a limit when the limit ends, one in error is brought back, one that is off finds it when it is turned on. Sending files
  turns nobody on.
* **Receivers that cannot open paths** (an image model, a model without tools, the Chordinator) get the files with the message, at most 8.
* **Too often:** 6 messages in 2 minutes from one agent to another. A folder counts once.
* **In the chat:** one quiet line on both sides, "rigger sent 12 files to painter". A click shows them in Finder.

Code: `crates/mlc-daemon/src/send_files.rs`, `crates/mlc-agent/src/tools/send_files.rs`, `crates/mlc-ui-chat/src/chat/sent_files.rs`.

## Tests

| What | Where |
|---|---|
| On, off, limit, restart | `crates/mlc-daemon/tests/lifecycle.rs` |
| Mentions, routing, Chordinator | `crates/mlc-daemon/tests/mentions.rs`, `crates/mlc-agent/tests/coordinator.rs` |
| Schedules | `crates/mlc-daemon/tests/schedules.rs`, `crates/mlc-subzero/tests/schedules.rs` |
| Attachments | `crates/mlc-daemon/tests/attachments.rs`, `crates/mlc-ui-chat/tests/{composer,render}.rs` |
| Files between agents | `crates/mlc-daemon/tests/send_files.rs` |

## What is missing

* A widget for schedules: they are seen with `/schedule list`, `mlc schedule list` or by asking the Chordinator.
* A message to an agent that is off is not kept for later delivery.
* A default agent for a channel can only be set by editing `routing.toml`.
* Reading a PDF inside the chat: the card opens it in another program.
