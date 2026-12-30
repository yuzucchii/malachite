# Performance: what was measured

**What this is:** numbers for the daemon at rest, the socket, the app's store and the chat, and what they led to. **Not measured:** frames
on a real window, the dock and the terminal. The release build is in §6.

The other numbers of our own code are from **dev** builds on a busy machine, so they are too high; compare them with each other. The chat's numbers
come back with:

```sh
cargo test -p mlc-ui-chat --test perf -- --nocapture --test-threads=1
```

The build store has its own measurements (`specs/build-store.md` §7), the skills shelf too (`specs/skills-shelf.md` §7).

## 1. The daemon, idle

Method: copy of `target/debug/mlcd`, a temp `MLC_HOME` and `HOME`, a temp socket, `MLC_NO_AUTOSTART=1`,
`MLC_SUBZERO=inproc`; nothing connected; sampled with `top -l 4 -s 20 -pid` (60 s) and `ps`. Stopped by pid.

| Metric | Value |
|---|---|
| Startup (spawn to socket present) | 0.13 s |
| RSS after 5 s (`ps`) | 33 MB (dev build) |
| Threads | 26 |
| CPU over 60 s | 0.0 % (about 20 ms of CPU in total) |
| Idle wakeups | about 2.5 per second (19 to 166 over 60 s) |
| Context switches | about 8 per second |

The daemon is quiet at rest. What wakes it: the tick every 2 s that saves streaming messages, the update service's tick every 5 s, the cleaning tick
every 60 s, the lease every 30 s, the catalog once a day.

The 2 s tick asks first whether a streaming message changed (`Core::checkpoint_if_dirty`) and does nothing else when none did. The table was measured
before that.

## 2. From the daemon to a client, many events at once

A writer that sends every event frame alone does one `write_all` + `flush` per frame, and wakes the
reader for each. A streaming turn queues hundreds of small delta frames faster than a client drains them.

So (`server.rs`) the connection's writer gathers whatever is already queued (up to 256 frames or 256 KiB)
into one buffer and writes it once. A lone frame is still written at once (nothing waits for company). The bytes on
the wire are identical (`append_frame_is_the_wire_encoding`, `queued_frames_are_written_in_batches` compare them with
`wire::encode` one by one).

Measured (unit-level, a real `UnixStream` pair, 100 000 small `Event::Lagged` frames, 7.2 MB, a reader draining,
2 runs each, busy machine):

| Writer | Time for 100 000 frames |
|---|---|
| one write per frame | 313 ms, 269 ms (about 2.7-3.1 us/frame) |
| batched (what mlcd does) | 145 ms, 142 ms (about 1.4 us/frame) |

That is about 2x on the socket path for a burst; it includes the channel hop and the JSON encoding. Not measured: the reading side in
the app.

## 3. The GUI store and status observers

Method: a small program driving `StoreState` (the gpui-free core of
`AppStore`) in the dev profile: a room with 2000 messages (about 540 characters each), 60 agents. This measures
the state layer only.

| Scenario | Total | Per operation |
|---|---|---|
| Open a room: `finish_history_load` of 2000 messages | 0.07 ms | - |
| Burst of 1000 `MessageDelta` into the streaming message of that room | 0.55 ms | 0.55 us |
| Burst of 1000 `MessageDelta` for a room that is not loaded | 0.25 ms | 0.25 us |
| Burst of 1000 `MessageCreated` into the loaded 2000-message room | 27 ms | 27 us |
| Burst of 1000 `MessageCreated`, room not loaded | 1.1 ms | 1.1 us |
| 60 `AgentUpserted` (each a state change) | 0.04 ms | 0.7 us |
| The status snapshot's scans (permissions, agents x2) x1000, 60 agents | 1.1 ms | 1.1 us |
| `compat_banner` x1000, daemon lacking capabilities (allocates the message) | 1.1 ms | 1.1 us |
| `compat_banner` x1000, daemon fine | 0.06 ms | 0.06 us |

What follows from it:

* The store takes up to 1024 events per notify, and the observers that run per notify first compare a revision. None of them costs enough to change.
* Putting a new message into a loaded room looks through all its messages for the id first (27 us at 2000 messages). There is one per turn, so
  it was left.
* The sampler of the status bar (`status.rs`) reads memory, disk and processes every 5 s in the background and redraws only when a shown
  value changed.

## 4. The chat in a long room

The test platform draws layout and paint without a GPU: a room with 2000 messages (4001 rows). The test fails when the *work* grows (rows built, messages
looked at), not when the time does.

| What | Middle value | Work per step |
|---|---|---|
| A key typed in the composer | 0.22 ms | no row rebuilt, no message looked at |
| A piece of a streamed answer | 0.55 ms | one rebuild of the row list, about 12 rows drawn |
| The pointer moves while text is selected | 0.12 ms | no row rebuilt |
| Building all rows from nothing | 0.15 ms | |

The model picker draws only the rows in view (`uniform_list`).

Code blocks (`cargo test -p mlc-ui-kit --test perf -- --nocapture`, dev build in Docker, a frame with four blocks of 200 lines):

| Block | One element per line | One text per column (`nowrap`) |
|---|---|---|
| Numbered and highlighted | 5.53 ms | 1.89 ms |
| Diff | 4.49 ms | 1.85 ms |
| Highlighted, no numbers | 1.91 ms | 1.66 ms (the highlighting is remembered) |

Blocks that wrap still have one element per line.

## 5. What could still be faster

* A streamed piece still builds the list of all rows again (cheap at 2000 messages, it grows with the room).
* A connection's task copies every event from its first `Subscribe` on, also those of rooms it does not watch (`Core::bus` is a
  `broadcast::Sender<Event>`; an `Arc<Event>` would avoid it). The daemon's own listeners use `Core::signals` and copy no words.
* The update service resolves its settings from the store on every 5 s tick.

## 6. The release build on Windows (2026-12-23)

The app on the computer, `mlcd` in its container with 11 projects and 11 agents online, nothing to do.

| What | Value |
|---|---|
| The window is there | 270 to 320 ms after the start |
| CPU time of the start | 345 to 420 ms |
| The app at rest | 0.3 % of a core, about 80 MB private, 37 threads |
| `mlcd` answers | 0.5 s after the start; it reads the projects for about half a minute after that, at half a core |
| `mlcd` at rest | below 1 % of a core (0.1 % when nothing changes), 250 MB |
| Size | app 40 MB, `mlcd` 56 MB |
