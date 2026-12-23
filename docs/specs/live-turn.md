# Running turns stay the newest entry of their room

**Built and in use** in mlcd, the app, `mlc` and the mock (`malachite --mock`, channel `#live-turn`).

**Missing:** §7.

The code cites the section numbers. The types are in `crates/mlc-protocol/src/timeline.rs`.

## 1. What one sees

While an agent works, others may talk in the same room. Their messages show where they were posted, and the working turn
comes back below them as the newest entry: under a "14:32 · continued" header it goes on where it was interrupted. What
it had shown until then stays above as plain history, without a spinner or busy line. A tool, permission or question
that is still open moves down with the turn. When the turn ends, its last block stays where it is.

## 2. The model

* A turn is **one message with one id**, always. It is never split; others only *cut* it. Copy, delete, stop, forks and
  the model's own history work on the whole message.
* `Message::place` = `seq` (the store's insertion order; 0 = not known) and `cuts`. A `Cut` says where the turn goes on
  (`at`), when (`ms`), and how far it had come: `part`, `offset` (bytes of a text), `open` (parts that move down).
* `Pos` orders a room: messages stand at `(seq, 0)`, later segments of turns behind them at `(seq, 1)`, `(seq, 2)`, …
  No clock is involved.
* `project(messages, floor)` gives the `Segment`s in the order they are drawn. It is the only place that decides what is
  shown where; the app, `mlc`, `read_channel` and the mock all use it. The result depends on the messages alone, so live
  events and a reload give the same picture.
* **Running turns stand below everything that is finished**, several of them in the order they already had.
* **What was shown is still shown, once and in the same order**, whatever arrives, ends or is deleted (only thinking goes
  when its turn ends, and work that is still open moves down). It need not stay in the same segment: two segments of a turn
  with nothing left between them are drawn as one, the upper one's content first.

## 3. Who cuts, and when

Only mlcd (`Core::publish`) and the mock, both through `timeline::sink`:

* **A message lands** (also one that starts a turn): the turns running in that room go below it. The message, the moved
  turns and their cuts are saved in one transaction. Then `MessageCut` per moved turn, then `MessageCreated` with its
  `place`.
* **A turn ends**: the turns still running above its last segment go below it. Running turns that stood below it already
  make room, so that nobody changes places: only the position of their last cut moves. `MessageFinished`, then the
  `MessageCut`s of both.

A turn that has shown nothing new since its last cut gets no new one: its last cut moves down (`keep` in the event says
how many cuts stay). Thinking, context chips and token counts do not count as shown. An agent's own post leaves the tool
call that posted it above, and only that one (`sink_below`): mlcd knows it for Claude Code and ADK agents (`InvokeTool`),
and `mlc-agent` runs the calls of one answer one after the other, so there it is the first open one. The lock on the running messages is held until the events are on the bus, so clients get
them in the order they were applied. Reasoning is dropped when a turn ends, and the cuts are renumbered with it
(`Message::drop_reasoning`, the same on both sides).

Storage: side table `message_cuts`, made when the database is opened. The schema version does not change: an older mlcd
opens the same file, ignores the table and shows each turn where it began.

## 4. Where a text is divided

A text cut in mid-sentence finishes the sentence above. `settle(text, offset)` finds the first place at or after the cut
where another block can begin: a sentence of plain prose, a paragraph, a list item, or what follows a table, quote or
code fence. It never divides a word, link, emphasis, code, table, quote, HTML, brackets or words in quotation marks
(double, single, `„…”`, `«…»`, `「…」` …). In doubt it waits for the next paragraph: an apostrophe that may or may not end a
quotation in single marks (`'the dogs' bowl'`) does not end it. Nor does it divide before a character that would be a
mark at the start of a block (`# > - 1` …): that sentence stays above too. So does the first item of a numbered list right
under a line of text, without a blank line: the `1` may as well begin `10.` or `1986.`. A list that is not numbered as the
renderer counts (1. 1. 1.) stays whole. A break depends only on the text up to the first character after it, so once found
it never moves. `mlc-ui-chat/tests/settle.rs` cuts thousands of texts and compares what the chat's own parser draws.

## 5. History

`Request::RoomPage { room, before, limit }` answers a page of messages and `reaching_in`: turns that began earlier but
have a segment in the page, and on the newest page every running turn. `RoomPage::floor()` is the `floor` for `project`
and the `before` of the next older page. One message is read again with `before: seq + 1, limit: 1`. `Request::History`
is unchanged.

## 6. Clients

* Capability `live-turn.v1`. mlcd sends `MessageCut` only to clients whose `Hello` lists it (`caps` or `wants`). Without
  it on either side everything reads as before: whole messages, in the order they were posted.
* **App** (`mlc-ui-state`): `store.segments(room)`; keep the result while `RoomHistory::layout` is the same (growing text
  moves `revision` only). `messages(room)` is in `seq` order, so a running turn may be far from its end.
* **Chat**: rows are keyed `(message, part, piece)`, without the segment, so an open tool that moves down keeps its
  height and state, and a reader who scrolled up stays put.
* **`mlc tail` / `chat`**: the newcomer ends the line; the turn's next visible output starts under "(continued)".
* `malachite --mock`, channel `#live-turn`: one agent works while two others talk.

## 7. What is missing

* The Trajectory tab lists a running turn's steps where the turn began.
* What a model gets as its history, and the context of a forked external agent, are whole messages in posted order.
