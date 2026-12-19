# Performance round (PF1): measurements and what changed

The owner asked for "100 times more performant, faster, fewer resources". No such factor is claimed. This
page records what was measured, what was changed, and what remains. Every number is indicative: the machine ran
other jobs (cargo builds of the other packages; load average 3.8 to 11 during the runs), and the builds used are
the **dev** profile (our crates at opt-level 0, dependencies at opt-level 2), because no release `mlcd` existed in
the worktree and a release build on a loaded machine with 24 GB of free disk was not worth the cost. Absolute
numbers of our own code are therefore pessimistic; ratios are what to read.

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

Reading: the daemon is already quiet when idle. Sources of the wakeups, from the code (not separately
sampled): the 2 s checkpoint tick (`lib.rs`, a hop to the blocking pool each tick even with nothing to write:
about two wakeups per tick), the updates scheduler tick every 5 s (`updates.rs`: `watchdog` and `tick` each
resolve every update setting from the store, six reads and JSON parses, twice per tick), the 60 s gc tick, the
30 s lease renewal, the 24 h catalog refresh (a 30 s start delay, then once a day).

Changes:

* `core.rs`: `Core::checkpoint_if_dirty` checks (one short lock, no clone) whether a streaming message changed
  before hopping to the blocking pool. **It is not called yet**: the loop lives in `lib.rs`, which this package does not
  own (contract request 1). Expected effect: about half of the idle wakeups (estimated from the tick rate; not
  measured, because the caller is not wired).
* Not changed, reported: the 5 s update tick (contract request 2).

## 2. The daemon to client path under a burst (changed, measured)

Before: every event frame was written with its own `write_all` + `flush`: one syscall per frame, one wakeup of the
reader per frame. A streaming turn queues hundreds of small delta frames faster than a client drains them.

Change (`server.rs`): the connection writer now gathers whatever is already queued (up to 256 frames or 256 KiB)
into one buffer and writes it once. A lone frame is still written at once (nothing waits for company). The bytes on
the wire are identical (`append_frame_is_the_wire_encoding`, `queued_frames_are_written_in_batches` compare them with
`wire::encode` one by one).

Measured (unit-level, a real `UnixStream` pair, 100 000 small `Event::Lagged` frames, 7.2 MB, a reader draining,
2 runs each, busy machine):

| Writer | Time for 100 000 frames |
|---|---|
| one write per frame (before) | 313 ms, 269 ms (about 2.7-3.1 us/frame) |
| batched (after) | 145 ms, 142 ms (about 1.4 us/frame) |

That is about 2x on the socket path for a burst; it includes the channel hop and the JSON encoding, which did not
change. Not measured: the effect on the GUI's read side (the client still reads two small reads per frame: not
this package's file).

## 3. The GUI store and status observers

Method: a scratch crate (outside the repo, deleted afterwards) driving `StoreState` (the gpui-free core of
`AppStore`) in the dev profile: a room with 2000 messages (about 540 characters each), 60 agents. This measures
the state layer only. The widget rendering (chat transcript, model picker, dock) was **not** measured: those crates
belong to other packages and a HeadlessAppContext harness for them did not fit the budget of this round.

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

Findings:

* The store already batches (up to 1024 events per notify) and the observers that run per notify are gated
  (`meta_revision` in `Usage` and `TitleBar`; the root compares a snapshot). The per-notify cost of the root's
  `StatusSnapshot::of` is about 1 us at 60 agents, the titlebar's key compare is a tuple compare. None is a
  hotspot, so **none was changed** (a change without a measured gain is a risk without a return).
* The only outlier in the state layer: inserting a new message into a loaded room scans all of the room's messages for
  the id before appending (27 us at 2000 messages; a 1000-message burst is 27 ms, under two frames at 60 Hz). Real
  traffic is one creation per turn, so it was left alone; removing the scan needs the invariant that a message's
  `created_ms` never changes between versions, which the protocol does not state.
* The 5 s telemetry sampler (`status.rs`) reads memory, volume and the process tree on the background executor
  and notifies only when the visible value changed (memory per MB, so it can re-render the status bar every 5 s
  while the footprint moves). Left alone: lengthening it changes what the user sees.

What the GUI measurements still need (not done, owned elsewhere; `docs/specs/widgets.md` section 4 lists them):
the chat re-render per keystroke and per streamed delta (`sync` rebuilds rows over every loaded message), the
model picker's 600 rows (not virtualized), the dock's per-notify allocations, the terminal's `widest_row`.
These are the likely top three of the GUI and none of their files is in this package.

## 4. Contract requests raised by this package

1. `crates/mlc-daemon/src/lib.rs`, the checkpoint loop (about line 166): replace
   `let c = ck_core.clone(); let _ = tokio::task::spawn_blocking(move || c.checkpoint_live()).await;` by
   `ck_core.checkpoint_if_dirty().await;` (then drop the `#[allow(dead_code)]` in `core.rs`).
2. `crates/mlc-daemon/src/updates.rs`: the scheduler tick (`Timing::tick`, 5 s) resolves all update settings twice per
   tick. Either resolve once per tick and pass it to `watchdog`, or default the tick to 15-30 s (the idle-apply poll
   has its own `idle_poll`, so a longer tick only delays reacting to a settings change).
3. Event bus (`core.rs` type, many callers): it is a `broadcast::Sender<Event>`: each
   connection's task clones every event even when it is not subscribed to it. An `Arc<Event>` bus would remove those
   clones; it touches every `bus.subscribe()` caller, so it is not done here.

## 5. Not done

No 100x. The daemon was already near zero at idle; the measurable gain here is the 2x on the burst path. No release
build was measured; no GUI frame times were taken.
