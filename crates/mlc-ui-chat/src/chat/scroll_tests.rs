//! The wheel over the chat, on the real widget in the real dock (docs/specs/scroll.md): one event moves one thing. The
//! transcript holds code blocks, tables and cards that scroll themselves, the dock behind it scrolls when the window is
//! too small, and the transcript follows its tail and loads older pages at its top.

use gpui::{TestAppContext, VisualTestContext, point};
use mlc_ui_kit::test_scene::{event, pause, scrolled, swipe, wheel};
use mlc_ui_kit::{CODE_CONTENT_SELECTOR, CODE_VIEWPORT_SELECTOR, MARKDOWN_TABLE_CONTENT_SELECTOR, MARKDOWN_TABLE_SELECTOR, ScrollExt};

use super::*;
use crate::test_stage::{Docked, Stage, at, bounds, channel, click, dock, leak, middle, pump, refresh, start};

const TRANSCRIPT: &str = "chat-transcript";

// ── the stage ──

/// What a test transcript is made of: messages one minute apart, oldest first.
struct Script {
    room: Room,
    category: CategoryId,
    messages: Vec<Message>,
}

impl Script {
    fn new(category: CategoryId, room: Room) -> Self { Self { room, category, messages: Vec::new() } }

    fn say(&mut self, author: Author, parts: Vec<Part>) -> MessageId {
        let created_ms = 1_700_000_000_000 + self.messages.len() as u64 * 60_000;
        let m = Message { id: MessageId::new(), category: self.category, room: self.room, author, created_ms, parts, status: MessageStatus::Complete };
        self.messages.push(m.clone());
        m.id
    }

    /// `n` short messages of a person.
    fn chatter(&mut self, n: usize) {
        for i in 0..n {
            self.say(Author::Human, vec![Part::Text { text: format!("note {i}\n\nwith a second paragraph") }]);
        }
    }
}

/// `n` lines nobody has to read.
fn lines(n: usize) -> String { (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n") }

fn text(text: impl Into<String>) -> Vec<Part> { vec![Part::Text { text: text.into() }] }

/// A tool call with a long output, closed until a test opens it.
fn tool(output: String) -> Vec<Part> {
    vec![
        Part::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({ "command": "cargo test" }) },
        Part::ToolResult { call_id: "c1".into(), output, is_error: false },
    ]
}

fn agent_author() -> Author { Author::Agent(AgentId::new()) }

/// The chat of a fresh room with what `script` says, alone in a dock in a window of `width` by `height`.
fn open<'a>(cx: &'a mut TestAppContext, width: f32, height: f32, script: impl FnOnce(&mut Script)) -> (Docked<'a, ChatWidget>, Arc<Stage>) {
    let (store, stage) = start(cx);
    let (category, room) = channel(&store, &stage, cx);
    let mut s = Script::new(category, room);
    script(&mut s);
    stage.history(room, s.messages);
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": room }), width, height);
    pump(pane.cx, |cx| store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));
    refresh(pane.cx);
    (pane, stage)
}

fn list_of(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> ListState { chat.read_with(cx, |c, _| c.list.clone()) }

/// The row that draws part `part` of message `msg`.
#[track_caller]
fn row_of(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, msg: MessageId, part: usize) -> usize {
    chat.read_with(cx, |c, _| c.rows.iter().position(|r| r.key == model::RowKey::Part(msg, part))).expect("the message has a row")
}

/// Scrolls the transcript so that row `ix` starts at its top, as a person who scrolled there would leave it.
fn show_row(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, ix: usize) {
    chat.update(cx, |c, cx| {
        c.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
        cx.notify();
    });
    refresh(cx);
}

/// Opens (or closes) a tool call or a reasoning, as its header does.
fn set_open(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, msg: MessageId, part: usize, open: bool) {
    chat.update(cx, |c, cx| c.toggle_part((msg, part), open, cx));
    refresh(cx);
}

fn row_selector(ix: usize) -> &'static str { leak(format!("{ROW_SELECTOR}-{ix}")) }

/// Where row `ix` starts on screen.
#[track_caller]
fn row_y(cx: &mut VisualTestContext, ix: usize) -> f32 { at(cx, row_selector(ix)).1 }

/// The row nearest to the middle of the transcript: how far it moves on screen is how far the transcript scrolls.
#[track_caller]
fn row_in_view(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> usize {
    let middle = f32::from(bounds(cx, TRANSCRIPT).center().y);
    let rows = chat.read_with(cx, |c, _| c.rows.len());
    let drawn: Vec<(usize, f32)> = (0..rows).filter_map(|ix| cx.debug_bounds(row_selector(ix)).map(|b| (ix, (f32::from(b.center().y) - middle).abs()))).collect();
    drawn.into_iter().min_by(|a, b| a.1.total_cmp(&b.1)).expect("a row in view").0
}

/// Whether the transcript holds its end: the last row ends where the transcript ends.
#[track_caller]
fn at_the_end(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> bool {
    refresh(cx);
    let list = list_of(chat, cx);
    let last = bounds(cx, row_selector(list.item_count() - 1));
    list.is_following_tail() && (last.bottom() - bounds(cx, TRANSCRIPT).bottom()).abs() < px(1.)
}

/// How far the code block drawn last is scrolled (0 or negative).
fn block_y(cx: &mut VisualTestContext) -> f32 { scrolled(cx, CODE_VIEWPORT_SELECTOR, CODE_CONTENT_SELECTOR).1 }

/// How far it can scroll.
fn block_range(cx: &mut VisualTestContext) -> f32 {
    f32::from(bounds(cx, CODE_CONTENT_SELECTOR).size.height - bounds(cx, CODE_VIEWPORT_SELECTOR).size.height)
}

/// The owner's complaint, step by step, for the code block in row `ix`: the wheel over it moves it and nothing else, also
/// when a flick runs into its end; the next flick there moves the transcript; and the same on the way back up.
#[track_caller]
fn assert_the_block_moves_alone_then_the_transcript(pane: &mut Docked<ChatWidget>, ix: usize) {
    let chat = pane.widget.clone();
    show_row(&chat, pane.cx, ix);
    let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, TRANSCRIPT);
    let range = block_range(pane.cx);
    assert!(range > 60., "the block has something to scroll ({range})");
    let top = row_y(pane.cx, ix);
    let all = |pane: &mut Docked<ChatWidget>| (block_y(pane.cx), row_y(pane.cx, ix) - top, pane.dock_scroll());

    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(pane), (-30., 0., (0., 0.)), "the block takes the wheel, the transcript and the dock stay");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    assert_eq!(all(pane), (-range, 0., (0., 0.)), "to its end, alone");
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(pane), (-range, 0., (0., 0.)), "the rest of the flick does not leak into the transcript");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(pane), (-range, -30., (0., 0.)), "the next flick scrolls the transcript");

    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 5000.));
    assert_eq!(all(pane), (0., -30., (0., 0.)), "back to its start, alone");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 20.));
    assert_eq!(all(pane), (0., -10., (0., 0.)), "and from there up, the transcript again");
}

// ── the transcript and the dock ──

/// The window is lower than the chat's minimum: the dock scrolls, and so does the transcript in it.
#[gpui::test]
fn the_wheel_over_the_transcript_moves_it_and_not_the_dock_behind_it(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 700., 240., |s| s.chatter(30));
    let chat = pane.widget.clone();
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    // Away from the end first, so that the transcript and the dock can both go down.
    pane.cx.simulate_event(wheel(x, y, 400.));
    pause(pane.cx);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll()), (-30., (0., 0.)), "the transcript moves, the dock does not");

    pane.cx.simulate_event(wheel(x, y, -5000.));
    assert!(list_of(&chat, pane.cx).is_following_tail(), "at the end the transcript follows its tail again");
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(pane.dock_scroll(), (0., 0.), "the rest of the flick stays with the transcript");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(pane.dock_scroll(), (0., -30.), "the next flick at the end scrolls the dock");
}

/// Down past the end of the transcript and back up in one go: the dock took the gesture, so the dock takes it back. The
/// transcript, which could go up, does not move along with it, and keeps its hold on the end.
#[gpui::test]
fn the_transcript_does_not_move_along_with_the_dock(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 700., 240., |s| s.chatter(30));
    let chat = pane.widget.clone();
    let list = list_of(&chat, pane.cx);
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    let home = f32::from(list.scroll_px_offset_for_scrollbar().y);
    let read = |pane: &mut Docked<ChatWidget>| (f32::from(list.scroll_px_offset_for_scrollbar().y) - home, list.is_following_tail(), pane.dock_scroll().1);
    assert_eq!(read(&mut pane), (0., true, 0.));

    pane.cx.simulate_event(wheel(x, y, -40.));
    assert_eq!(read(&mut pane), (0., true, -40.), "at the end of the transcript the dock scrolls");
    pane.cx.simulate_event(wheel(x, y, 25.));
    assert_eq!(read(&mut pane), (0., true, -15.), "and back, the dock alone");
    pane.cx.simulate_event(wheel(x, y, 500.));
    assert_eq!(read(&mut pane), (0., true, 0.), "to its start");
    pane.cx.simulate_event(wheel(x, y, 60.));
    assert_eq!(read(&mut pane), (0., true, 0.), "where the rest of the gesture ends");
    pause(pane.cx);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(wheel(x, y, 60.));
    assert_eq!((row_y(pane.cx, row) - top, list.is_following_tail(), pane.dock_scroll().1), (60., false, 0.), "the next one is the transcript's");

    // The same away from the end: the position that is put back is the one it had.
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 200.));
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(event(x, y, 0., 0., gpui::TouchPhase::Started));
    // Over the header of the pane, which does not scroll: the dock's gesture. It brings the transcript under the pointer.
    let header = (x, 10.);
    pane.cx.simulate_event(wheel(header.0, header.1, -60.));
    assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll().1), (-60., -60.));
    for _ in 0..3 {
        pane.cx.simulate_event(wheel(header.0, header.1, -10.));
    }
    assert_eq!((row_y(pane.cx, row) - top, list.is_following_tail()), (pane.dock_scroll().1, false), "the row moved with the dock and not by itself");
}

/// The window is narrower than the chat's minimum: a swipe to the side is the dock's, the transcript goes up and down only.
#[gpui::test]
fn a_sideways_swipe_over_the_transcript_pans_the_dock(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 300., 600., |s| s.chatter(30));
    let chat = pane.widget.clone();
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    pane.cx.simulate_event(wheel(x, y, 200.));
    pause(pane.cx);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(swipe(x, y, -20.));
    assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll()), (0., (-20., 0.)));
    // With the jitter of a hand it is still a swipe to the side.
    pane.cx.simulate_event(event(x, y, -20., -1., gpui::TouchPhase::Moved));
    assert_eq!(pane.dock_scroll(), (-40., 0.));
}

// ── what scrolls inside the transcript ──

#[gpui::test]
fn a_tool_output_in_the_transcript_moves_alone(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), tool(lines(80))));
        s.chatter(12);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let row = row_of(&chat, pane.cx, msg, 0);
    assert_the_block_moves_alone_then_the_transcript(&mut pane, row);
}

/// The input of a tool call has its own cap (220 px).
#[gpui::test]
fn a_long_tool_input_in_the_transcript_moves_alone(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        let input = json!({ "files": (0..60).map(|i| format!("src/file_{i}.rs")).collect::<Vec<_>>() });
        msg = Some(s.say(agent_author(), vec![Part::ToolCall { call_id: "c1".into(), name: "read_file".into(), input }]));
        s.chatter(12);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let row = row_of(&chat, pane.cx, msg, 0);
    assert_the_block_moves_alone_then_the_transcript(&mut pane, row);
}

/// A result whose call is on another page.
#[gpui::test]
fn an_orphan_tool_result_in_the_transcript_moves_alone(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), vec![Part::ToolResult { call_id: "gone".into(), output: lines(80), is_error: true }]));
        s.chatter(12);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let row = row_of(&chat, pane.cx, msg, 0);
    assert_the_block_moves_alone_then_the_transcript(&mut pane, row);
}

/// A command that needs permission, long as a heredoc, in a card in the transcript.
#[gpui::test]
fn the_command_of_a_permission_card_in_the_transcript_moves_alone(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        let request = request(AgentId::new(), s.category, lines(60));
        msg = Some(s.say(agent_author(), vec![Part::Permission { request }]));
        s.chatter(12);
    });
    let chat = pane.widget.clone();
    let row = row_of(&chat, pane.cx, msg.unwrap(), 0);
    assert_the_block_moves_alone_then_the_transcript(&mut pane, row);
}

fn request(agent: AgentId, category: CategoryId, command: String) -> PermissionRequest {
    PermissionRequest {
        id: PermissionId::new(),
        agent,
        category,
        subject: PermissionSubject::Command { command, cwd: "/work".into() },
        reason: "it writes".into(),
        signature: "bash".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    }
}

/// Code and diffs in a message are as tall as they are: the wheel over them is the transcript's.
#[gpui::test]
fn the_wheel_over_code_and_diffs_in_a_message_scrolls_the_transcript(cx: &mut TestAppContext) {
    let code = format!("```rust\n{}\n```", (0..30).map(|i| format!("let line_{i} = {i};")).collect::<Vec<_>>().join("\n"));
    let diff = format!("```diff\n@@ -1,30 +1,30 @@\n{}\n```", (0..30).map(|i| format!("-old {i}\n+new {i}")).collect::<Vec<_>>().join("\n"));
    for fence in [code, diff] {
        let mut msg = None;
        let (mut pane, _) = open(cx, 800., 700., |s| {
            s.chatter(12);
            msg = Some(s.say(agent_author(), text(fence)));
            s.chatter(12);
        });
        let chat = pane.widget.clone();
        let row = row_of(&chat, pane.cx, msg.unwrap(), 0);
        show_row(&chat, pane.cx, row);
        let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, TRANSCRIPT);
        let top = row_y(pane.cx, row);
        pane.cx.simulate_event(wheel(x, y, -30.));
        assert_eq!((row_y(pane.cx, row) - top, block_y(pane.cx), pane.dock_scroll()), (-30., 0., (0., 0.)));
        pane.cx.simulate_event(wheel(x, y, 10.));
        assert_eq!(row_y(pane.cx, row) - top, -20., "and back up");
    }
}

/// A table wider than the prose: it pans for a swipe to the side, and a vertical wheel over it scrolls the transcript.
#[gpui::test]
fn a_wide_table_pans_sideways_and_leaves_the_vertical_wheel_to_the_transcript(cx: &mut TestAppContext) {
    let cells = |f: &dyn Fn(usize) -> String| format!("| {} |", (0..14).map(f).collect::<Vec<_>>().join(" | "));
    let table = std::iter::once(cells(&|c| format!("column {c}")))
        .chain(std::iter::once(cells(&|_| "---".into())))
        .chain((0..12).map(|r| cells(&move |c| format!("r{r}c{c}"))))
        .collect::<Vec<_>>()
        .join("\n");
    let mut msg = None;
    let (pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), text(table)));
        s.chatter(12);
    });
    let chat = pane.widget.clone();
    let row = row_of(&chat, pane.cx, msg.unwrap(), 0);
    show_row(&chat, pane.cx, row);
    let (x, y) = middle(pane.cx, MARKDOWN_TABLE_SELECTOR, TRANSCRIPT);
    let range = f32::from(bounds(pane.cx, MARKDOWN_TABLE_CONTENT_SELECTOR).size.width - bounds(pane.cx, MARKDOWN_TABLE_SELECTOR).size.width);
    assert!(range > 200., "the table is wider than the prose ({range})");
    let top = row_y(pane.cx, row);
    // The border of the table is between the two rectangles.
    let table_x = |cx: &mut VisualTestContext| scrolled(cx, MARKDOWN_TABLE_SELECTOR, MARKDOWN_TABLE_CONTENT_SELECTOR).0 - 1.;

    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top), (0., -30.), "a vertical wheel over the table scrolls the transcript");
    pause(pane.cx);
    pane.cx.simulate_event(swipe(x, y, -40.));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top), (-40., -30.), "a swipe to the side pans the table");
    // The jitter of the hand does not move the transcript, nor unpin it from its tail.
    pane.cx.simulate_event(event(x, y, -40., 3., gpui::TouchPhase::Moved));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top), (-80., -30.));
}

/// A chat with an attached CSV file of `cols` columns, scrolled to it. The file is read once its row is drawn.
fn open_csv(cx: &mut TestAppContext, cols: usize) -> (Docked<'_, ChatWidget>, usize) {
    let csv = (0..20).map(|r| (0..cols).map(|c| format!("value {r} {c}")).collect::<Vec<_>>().join(",")).collect::<Vec<_>>().join("\n");
    let (store, stage) = start(cx);
    let (category, room) = channel(&store, &stage, cx);
    let source = attachment::AttachmentSource::Bytes { name: "table.csv".into(), data: csv.into_bytes() };
    let Ok(Response::Attachment(attachment)) = stage.mock.handle(Request::AddAttachment { category, source }) else { panic!("no attachment") };
    let mut s = Script::new(category, room);
    s.chatter(12);
    let msg = s.say(Author::Human, vec![Part::Attachment { attachment }]);
    s.chatter(12);
    stage.history(room, s.messages);
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": room }), 800., 700.);
    pump(pane.cx, |cx| store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));
    let row = row_of(&pane.widget, pane.cx, msg, 0);
    show_row(&pane.widget, pane.cx, row);
    for _ in 0..500 {
        refresh(pane.cx);
        if pane.cx.debug_bounds(media::CSV_CONTENT_SELECTOR).is_some() {
            return (pane, row);
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("the CSV preview was never drawn");
}

/// The same for the table of an attached CSV file.
#[gpui::test]
fn a_wide_csv_pans_sideways_and_leaves_the_vertical_wheel_to_the_transcript(cx: &mut TestAppContext) {
    let (mut pane, row) = open_csv(cx, 12);
    let (x, y) = middle(pane.cx, media::CSV_SELECTOR, TRANSCRIPT);
    let top = row_y(pane.cx, row);
    // The border of the table is between the two rectangles.
    let table_x = |cx: &mut VisualTestContext| scrolled(cx, media::CSV_SELECTOR, media::CSV_CONTENT_SELECTOR).0 - 1.;
    let (frame, table) = (bounds(pane.cx, media::CSV_SELECTOR), bounds(pane.cx, media::CSV_CONTENT_SELECTOR));
    let range = f32::from(table.size.width - frame.size.width);
    assert!(range > 200., "twelve columns are wider than the message ({range})");
    assert_eq!(table_x(pane.cx), 0.);

    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top), (0., -30.), "a vertical wheel over the table scrolls the transcript");
    pause(pane.cx);
    pane.cx.simulate_event(swipe(x, y, -40.));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top, pane.dock_scroll()), (-40., -30., (0., 0.)), "a swipe to the side pans the table");
    pane.cx.simulate_event(swipe(x, y, -5000.));
    assert_eq!((table_x(pane.cx), row_y(pane.cx, row) - top), (-range, -30.), "to its last column");
    let end = bounds(pane.cx, media::CSV_CONTENT_SELECTOR).right() - bounds(pane.cx, media::CSV_SELECTOR).right();
    assert!(end.abs() < px(3.), "whose edge is at the edge of the frame ({end:?})");
}

/// A table that fits is as wide as its frame and has nothing to pan.
#[gpui::test]
fn a_narrow_csv_fills_its_frame(cx: &mut TestAppContext) {
    let (pane, _) = open_csv(cx, 2);
    let (frame, table) = (bounds(pane.cx, media::CSV_SELECTOR), bounds(pane.cx, media::CSV_CONTENT_SELECTOR));
    assert_eq!((table.size.width + px(2.), table.size.height + px(2.)), (frame.size.width, frame.size.height));
    let (x, y) = middle(pane.cx, media::CSV_SELECTOR, TRANSCRIPT);
    pane.cx.simulate_event(swipe(x, y, -40.));
    assert_eq!(bounds(pane.cx, media::CSV_CONTENT_SELECTOR), table);
}

/// Flicking the page with the pointer at rest: the blocks that slide under it do not take the flick away.
#[gpui::test]
fn a_block_that_slides_under_a_resting_pointer_does_not_stop_the_transcript(cx: &mut TestAppContext) {
    let mut msg = None;
    let (pane, _) = open(cx, 800., 700., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), tool(lines(80))));
        s.chatter(20);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let row = row_of(&chat, pane.cx, msg, 0);
    // The pointer rests on the message above the tool call; the block is below it.
    show_row(&chat, pane.cx, row - 2);
    let view = bounds(pane.cx, TRANSCRIPT);
    let (x, y) = (f32::from(view.center().x), f32::from(view.top()) + 20.);
    let block = |cx: &mut VisualTestContext| f32::from(bounds(cx, CODE_VIEWPORT_SELECTOR).top());
    assert!(block(pane.cx) > y + 50., "the block starts below the pointer");
    let mut under = 0;
    while block(pane.cx) > y - 100. {
        let top = row_y(pane.cx, row);
        pane.cx.simulate_event(wheel(x, y, -25.));
        assert_eq!((row_y(pane.cx, row) - top, block_y(pane.cx)), (-25., 0.), "every step of the flick moves the transcript and not the block");
        under += bounds(pane.cx, CODE_VIEWPORT_SELECTOR).contains(&point(px(x), px(y))) as usize;
    }
    assert!(under >= 3, "the block was under the pointer for a part of the flick ({under})");
    // The next flick, on the block, is the block's.
    pause(pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(wheel(x, y, -25.));
    assert_eq!((row_y(pane.cx, row) - top, block_y(pane.cx)), (0., -25.));
}

// ── following the tail ──

/// Appends to message `id` as a streaming turn does.
fn stream(stage: &Stage, category: CategoryId, room: Room, id: MessageId, text: &str) {
    stage.mock.emit(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 0, text: text.into() } });
}

/// While an answer streams the transcript stays at its end; scrolling up lets go of it, more text does not move what is
/// being read, and scrolling back down to the end takes hold again.
#[gpui::test]
fn the_transcript_follows_a_streaming_answer_until_it_is_scrolled_up(cx: &mut TestAppContext) {
    let (pane, stage) = open(cx, 800., 600., |s| s.chatter(20));
    let chat = pane.widget.clone();
    let (room, category) = chat.read_with(pane.cx, |c, cx| (c.room.unwrap(), c.store.read(cx).category_of_room(c.room.unwrap()).unwrap()));
    let id = MessageId::new();
    stage.mock.emit(Event::MessageCreated(Message {
        id,
        category,
        room,
        author: agent_author(),
        created_ms: now_ms(),
        parts: text("Working on it."),
        status: MessageStatus::Streaming,
    }));
    pane.cx.run_until_parked();
    let list = list_of(&chat, pane.cx);
    assert!(at_the_end(&chat, pane.cx));
    for i in 0..10 {
        stream(&stage, category, room, id, &format!("\n\nparagraph {i}"));
        pane.cx.run_until_parked();
        assert!(at_the_end(&chat, pane.cx), "after paragraph {i} the end is still in view");
    }

    // Up: it lets go, and what is being read stays where it is while more text arrives.
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    pane.cx.simulate_event(wheel(x, y, 150.));
    assert!(!list.is_following_tail());
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    for i in 0..5 {
        stream(&stage, category, room, id, &format!("\n\nmore {i}"));
        pane.cx.run_until_parked();
        refresh(pane.cx);
        assert_eq!(row_y(pane.cx, row), top, "more text below does not move what is being read");
    }
    assert!(pane.cx.debug_bounds(JUMP_SELECTOR).is_some(), "the way back to the end is offered");

    // Down to the end: it follows again.
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -5000.));
    assert!(at_the_end(&chat, pane.cx));
    assert!(pane.cx.debug_bounds(JUMP_SELECTOR).is_none());
    stream(&stage, category, room, id, "\n\nthe last one");
    pane.cx.run_until_parked();
    assert!(at_the_end(&chat, pane.cx));
}

/// Reading a tool output while the turn goes on: the wheel in the output does not take the transcript off its tail.
#[gpui::test]
fn the_wheel_in_a_tool_output_does_not_unpin_the_transcript(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, stage) = open(cx, 800., 700., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), tool(lines(80))));
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let list = list_of(&chat, pane.cx);
    list.set_follow_mode(FollowMode::Tail);
    refresh(pane.cx);
    assert!(list.is_following_tail());
    let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, TRANSCRIPT);
    pane.cx.simulate_event(wheel(x, y, -60.));
    pane.cx.simulate_event(wheel(x, y, 20.));
    assert_eq!((block_y(pane.cx), list.is_following_tail(), pane.dock_scroll()), (-40., true, (0., 0.)));

    // A new message still brings the end into view.
    let (room, category) = chat.read_with(pane.cx, |c, cx| (c.room.unwrap(), c.store.read(cx).category_of_room(c.room.unwrap()).unwrap()));
    let id = MessageId::new();
    stage.mock.emit(Event::MessageCreated(Message { id, category, room, author: agent_author(), created_ms: now_ms(), parts: text("Done."), status: MessageStatus::Complete }));
    pane.cx.run_until_parked();
    assert!(at_the_end(&chat, pane.cx));
}

/// "Jump to latest" goes back to the end and takes hold of it; the wheel works on the pill as on the transcript under it.
#[gpui::test]
fn jump_to_latest_returns_to_the_end_and_the_wheel_works_over_the_pill(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 700., 500., |s| s.chatter(30));
    let chat = pane.widget.clone();
    let list = list_of(&chat, pane.cx);
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    assert!(pane.cx.debug_bounds(JUMP_SELECTOR).is_none());
    pane.cx.simulate_event(wheel(x, y, 600.));
    let pill = middle(pane.cx, JUMP_SELECTOR, TRANSCRIPT);

    pause(pane.cx);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(wheel(pill.0, pill.1, -30.));
    assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll()), (-30., (0., 0.)), "over the pill the transcript scrolls");

    click(pane.cx, JUMP_SELECTOR);
    refresh(pane.cx);
    assert!(list.is_following_tail() && pane.cx.debug_bounds(JUMP_SELECTOR).is_none());
    // At once, in the same breath: the transcript is free to go up again.
    pane.cx.simulate_event(wheel(x, y, 100.));
    assert!(!list.is_following_tail());
    assert!(pane.cx.debug_bounds(JUMP_SELECTOR).is_some());
}

// ── older messages ──

/// Two and a half pages of history: at its top the transcript asks for the page before, once, keeps what is being read
/// where it is when the page arrives, and scrolls on into it.
#[gpui::test]
fn the_top_of_the_transcript_loads_the_page_before_and_stays_where_it_is(cx: &mut TestAppContext) {
    let (pane, stage) = open(cx, 700., 600., |s| s.chatter(125));
    let chat = pane.widget.clone();
    let room = chat.read_with(pane.cx, |c, _| c.room.unwrap());
    let older = |stage: &Stage| stage.count(|r| matches!(r, Request::History { room: asked, before: Some(_), .. } if *asked == room));
    let loaded = |cx: &mut VisualTestContext| chat.read_with(cx, |c, cx| c.store.read(cx).messages(room).len());
    assert_eq!((loaded(pane.cx), older(&stage)), (50, 0));
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);

    let mut steps = 0;
    while older(&stage) == 0 {
        assert!(steps < 200, "the transcript never reached its top");
        let first = chat.read_with(pane.cx, |c, _| c.rows.iter().position(|r| matches!(r.key, model::RowKey::Part(..))).unwrap());
        let first_key = chat.read_with(pane.cx, |c, _| c.rows[first].key);
        let before = list_of(&chat, pane.cx).bounds_for_item(first).map(|b| b.top());
        pane.cx.simulate_event(wheel(x, y, 250.));
        steps += 1;
        if older(&stage) > 0 {
            // The page has arrived (the stage answers at once): the row that was the first is where it was, give or take
            // the last step of the wheel.
            pump(pane.cx, |cx| chat.read_with(cx, |c, cx| c.store.read(cx).messages(room).len() == 100));
            refresh(pane.cx);
            let row = chat.read_with(pane.cx, |c, _| c.rows.iter().position(|r| r.key == first_key).unwrap());
            assert!(row > first, "there are rows above it now");
            let now = row_y(pane.cx, row);
            let view = bounds(pane.cx, TRANSCRIPT);
            assert!(now >= f32::from(view.top()) - 1. && now < f32::from(view.bottom()), "the row that was first is still in view: {before:?} -> {now}");
        }
    }
    assert_eq!((loaded(pane.cx), older(&stage)), (100, 1), "one page, asked for once");

    // On up, in the same flick, into the page that arrived, and on to the last one.
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    pane.cx.simulate_event(wheel(x, y, 40.));
    assert_eq!(row_y(pane.cx, row) - top, 40.);
    for _ in 0..200 {
        pane.cx.simulate_event(wheel(x, y, 250.));
        pane.cx.run_until_parked();
    }
    assert_eq!((loaded(pane.cx), older(&stage)), (125, 2), "the last page is short: nothing more is asked for");
}

/// A tool output as the first thing of the transcript: at its own top it passes the wheel on, and the transcript asks for
/// the page before.
#[gpui::test]
fn a_block_at_the_top_passes_the_wheel_on_and_the_page_before_is_loaded(cx: &mut TestAppContext) {
    let mut msg = None;
    let (pane, stage) = open(cx, 800., 700., |s| {
        s.chatter(50);
        // The first message of the newest page.
        msg = Some(s.say(agent_author(), tool(lines(80))));
        s.chatter(49);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    let room = chat.read_with(pane.cx, |c, _| c.room.unwrap());
    let older = |stage: &Stage| stage.count(|r| matches!(r, Request::History { room: asked, before: Some(_), .. } if *asked == room));
    set_open(&chat, pane.cx, msg, 0, true);
    show_row(&chat, pane.cx, 0);
    let asked = older(&stage);
    let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, TRANSCRIPT);
    pane.cx.simulate_event(wheel(x, y, -60.));
    pane.cx.simulate_event(wheel(x, y, 60.));
    assert_eq!((block_y(pane.cx), older(&stage)), (0., asked), "in the block the transcript hears nothing");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 60.));
    assert_eq!(older(&stage), asked + 1, "at the top of the block, up is the transcript's: it loads the page before");
}

// ── two transcripts ──

/// Two chats beside each other in a page that scrolls.
struct SideBySide {
    chats: [Entity<ChatWidget>; 2],
    page: gpui::ScrollHandle,
}

impl Render for SideBySide {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let half = |chat: &Entity<ChatWidget>| div().w(gpui::relative(0.5)).h_full().child(chat.clone());
        div()
            .size_full()
            .scroll_y("page")
            .track_scroll(&self.page)
            .child(div().h(px(600.)).flex().children(self.chats.iter().map(half)))
            .child(div().h(px(400.)))
    }
}

/// The same room open twice: each transcript is its own container, whatever the other one is doing.
#[gpui::test]
fn the_same_room_open_twice_scrolls_one_transcript_at_a_time(cx: &mut TestAppContext) {
    let (store, stage) = start(cx);
    let (category, room) = channel(&store, &stage, cx);
    let mut s = Script::new(category, room);
    // Few enough that every row is measured from the start: the scroll position in pixels is then exact.
    s.chatter(9);
    stage.history(room, s.messages);
    let page = gpui::ScrollHandle::new();
    let handle = page.clone();
    let (host, cx) = cx.add_window_view(|window, cx| SideBySide {
        chats: [cx.new(|cx| ChatWidget::for_room(room, window, cx)), cx.new(|cx| ChatWidget::for_room(room, window, cx))],
        page: handle,
    });
    cx.simulate_resize(gpui::size(px(1200.), px(600.)));
    pump(cx, |cx| store.read_with(cx, |s, _| s.history(room).is_some_and(|h| h.load == LoadState::Loaded)));
    refresh(cx);
    let lists = host.read_with(cx, |h, cx| h.chats.each_ref().map(|chat| chat.read(cx).list.clone()));
    let read = || (lists.each_ref().map(|l| f32::from(l.scroll_px_offset_for_scrollbar().y)), f32::from(page.offset().y));
    let ([left, right], _) = read();
    assert!(left < -200. && left == right, "both are at their end, scrolled by {left}");

    cx.simulate_event(wheel(300., 200., 100.));
    assert_eq!(read(), ([left + 100., right], 0.));
    // In the same breath over the right one, which is at its end: it does not move, and it does not hold the gesture as if
    // it were the left one. The page behind both gets the wheel.
    cx.simulate_event(wheel(900., 200., -50.));
    assert_eq!(read(), ([left + 100., right], -50.));
    pause(cx);
    cx.simulate_event(wheel(900., 200., 70.));
    assert_eq!(read(), ([left + 100., right + 70.], -50.));
    cx.simulate_event(wheel(300., 200., -100.));
    assert_eq!(read(), ([left, right + 70.], -50.));
}
