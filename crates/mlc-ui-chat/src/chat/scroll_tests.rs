//! The wheel over the chat, on the real widget in the real dock (docs/specs/scroll.md): one event moves one thing. The
//! transcript holds code blocks, tables and cards that scroll themselves, the dock behind it scrolls when the window is
//! too small, and the transcript follows its tail and loads older pages at its top.

use gpui::{TestAppContext, VisualTestContext, point};
use mlc_ui_kit::test_scene::{event, pause, scrolled, swipe, wheel};
use mlc_ui_kit::{CODE_CONTENT_SELECTOR, CODE_VIEWPORT_SELECTOR, MARKDOWN_TABLE_CONTENT_SELECTOR, MARKDOWN_TABLE_SELECTOR, ScrollExt};

use super::*;
use crate::test_stage::{
    Docked, Script, Stage, agent, assert_the_list_or_the_dock, at, bounds, channel, click, click_at, dock, leak, middle, png, pump, refresh, start, text,
};

const TRANSCRIPT: &str = "chat-transcript";

// ── the stage ──

/// `n` lines nobody has to read.
pub(super) fn lines(n: usize) -> String { (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n") }

/// A tool call with a long output, closed until a test opens it.
fn tool(output: String) -> Vec<Part> {
    vec![
        Part::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({ "command": "cargo test" }) },
        Part::ToolResult { call_id: "c1".into(), output, is_error: false },
    ]
}

fn agent_author() -> Author { Author::Agent(AgentId::new()) }

/// The chat of a fresh room with what `script` says, alone in a dock in a window of `width` by `height`.
pub(super) fn open<'a>(cx: &'a mut TestAppContext, width: f32, height: f32, script: impl FnOnce(&mut Script)) -> (Docked<'a, ChatWidget>, Arc<Stage>) {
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
    chat.read_with(cx, |c, _| c.rows.iter().position(|r| r.key == model::RowKey::Part(msg, part, 0))).expect("the message has a row")
}

/// Scrolls the transcript so that row `ix` starts at its top, as a person who scrolled there would leave it.
pub(super) fn show_row(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, ix: usize) {
    chat.update(cx, |c, cx| {
        c.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
        cx.notify();
    });
    refresh(cx);
}

/// Opens (or closes) a tool call or a reasoning, as its header does.
pub(super) fn set_open(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, msg: MessageId, part: usize, open: bool) {
    chat.update(cx, |c, cx| c.toggle_part((msg, part), open, cx));
    refresh(cx);
}

fn row_selector(ix: usize) -> &'static str { leak(format!("{ROW_SELECTOR}-{ix}")) }

/// Where row `ix` starts on screen.
#[track_caller]
fn row_y(cx: &mut VisualTestContext, ix: usize) -> f32 { at(cx, row_selector(ix)).1 }

/// The row nearest to the middle of the transcript: how far it moves on screen is how far the transcript scrolls.
#[track_caller]
pub(super) fn row_in_view(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> usize {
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

/// A press on the wheel scrolls the transcript toward the pointer, and the next click only ends that.
#[gpui::test]
fn a_press_on_the_wheel_scrolls_the_transcript(cx: &mut TestAppContext) {
    let (mut pane, _stage) = open(cx, 900., 700., |s| {
        for i in 0..40 {
            s.say(agent_author(), text(&format!("{i}\n\n{}", lines(12))));
        }
    });
    let chat = pane.widget.clone();
    assert!(at_the_end(&chat, pane.cx));
    let mark = bounds(pane.cx, TRANSCRIPT).center();
    let up = point(mark.x, mark.y - px(150.));
    pane.cx.simulate_mouse_down(mark, gpui::MouseButton::Middle, gpui::Modifiers::none());
    pane.cx.simulate_mouse_up(mark, gpui::MouseButton::Middle, gpui::Modifiers::none());
    pane.cx.simulate_mouse_move(up, None, gpui::Modifiers::none());
    for _ in 0..30 {
        pane.cx.executor().advance_clock(std::time::Duration::from_millis(12));
        pane.cx.run_until_parked();
    }
    let top = list_of(&chat, pane.cx).logical_scroll_top().item_ix;
    assert!(top < list_of(&chat, pane.cx).item_count() - 1 && !list_of(&chat, pane.cx).is_following_tail(), "it went up to row {top}");
    assert!(chat.read_with(pane.cx, |c, _| c.autoscroll.is_on()));
    pane.cx.simulate_click(up, gpui::Modifiers::none());
    assert!(!chat.read_with(pane.cx, |c, _| c.autoscroll.is_on()));
    assert_eq!(pane.dock_scroll(), (0., 0.));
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

/// All three: an output in the transcript in a dock that scrolls. Flick by flick the wheel goes from the innermost out,
/// and on the way back from the innermost out again. Never two at once.
#[gpui::test]
fn an_output_then_the_transcript_then_the_dock(cx: &mut TestAppContext) {
    let mut msg = None;
    let (mut pane, _) = open(cx, 800., 270., |s| {
        s.chatter(12);
        msg = Some(s.say(agent_author(), tool(lines(80))));
        s.chatter(6);
    });
    let (chat, msg) = (pane.widget.clone(), msg.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let row = row_of(&chat, pane.cx, msg, 0);
    let list = list_of(&chat, pane.cx);
    // The output fills the transcript.
    list.scroll_to(ListOffset { item_ix: row, offset_in_item: px(260.) });
    refresh(pane.cx);
    let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, TRANSCRIPT);
    let range = block_range(pane.cx);
    // The transcript's position in pixels: every row is measured once it has been to both ends.
    let position = |_: &mut VisualTestContext| f32::from(list.scroll_px_offset_for_scrollbar().y);
    let home = position(pane.cx);
    let all = |pane: &mut Docked<ChatWidget>| (block_y(pane.cx), position(pane.cx) - home, pane.dock_scroll().1);

    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(&mut pane), (-30., 0., 0.), "the output");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(&mut pane), (-range, 0., 0.), "to its end");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!(all(&mut pane), (-range, -20., 0.), "the transcript");
    while !list.is_following_tail() {
        pane.cx.simulate_event(wheel(x, y, -5000.));
        assert_eq!(pane.dock_scroll().1, 0., "to its end");
    }
    let end = position(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!((position(pane.cx), pane.dock_scroll().1), (end, 0.));
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!((position(pane.cx), pane.dock_scroll().1), (end, -20.), "the dock");
    pane.cx.simulate_event(wheel(x, y, 10.));
    assert_eq!((position(pane.cx), pane.dock_scroll().1), (end, -10.), "and back, in the same gesture");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 30.));
    assert_eq!((position(pane.cx), pane.dock_scroll().1), (end + 30., -10.), "and then what is under the pointer: the transcript");
}

/// A draft longer than the box (10 rows) scrolls in it, and only then the dock.
#[gpui::test]
fn a_long_draft_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 700., 300., |s| s.chatter(3));
    let draft = pane.widget.read_with(pane.cx, |c, _| c.composer.clone());
    draft.update(pane.cx, |c, cx| {
        c.set_text(lines(40), cx);
        c.set_cursor(0, cx);
    });
    refresh(pane.cx);
    let home = first_character(&draft, pane.cx);
    let (x, y) = (300., home + 10.);
    assert!(y < 295., "the first line of the draft is in the window ({home})");
    let all = |pane: &mut Docked<ChatWidget>| (first_character(&draft, pane.cx) - home, pane.dock_scroll().1);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(&mut pane), (-30., 0.));
    pane.cx.simulate_event(wheel(x, y, -5000.));
    pane.cx.simulate_event(wheel(x, y, -5.));
    let (end, dock) = all(&mut pane);
    assert!(end < -300. && dock == 0., "to the end of the draft ({end}), the dock stays ({dock})");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -5.));
    assert_eq!(all(&mut pane), (end - 5., -5.), "then the dock, with the draft in it");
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

pub(super) fn request(agent: AgentId, category: CategoryId, command: String) -> PermissionRequest {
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

/// Whatever a hand does over the chat: a flick that turns around, one that drifts to the side, a wheel click in the middle
/// of it, a pointer that wanders from the output to the table, the transcript, the draft and the header. After every single
/// event at most one of the five has moved, and after a pause something under the pointer always moves again if it can.
#[gpui::test]
fn no_event_over_the_chat_ever_moves_two_things(cx: &mut TestAppContext) {
    let cells = |f: &dyn Fn(usize) -> String| format!("| {} |", (0..14).map(f).collect::<Vec<_>>().join(" | "));
    let table = [cells(&|c| format!("column {c}")), cells(&|_| "---".into()), cells(&|c| format!("value {c}"))].join("\n");
    let (mut msg, mut wide) = (None, None);
    // Smaller than the chat needs in both directions, so that the dock scrolls both ways.
    let (mut pane, _) = open(cx, 330., 300., |s| {
        s.chatter(4);
        msg = Some(s.say(agent_author(), tool(lines(60))));
        wide = Some(s.say(agent_author(), text(table)));
        s.chatter(4);
    });
    let (chat, msg, wide) = (pane.widget.clone(), msg.unwrap(), wide.unwrap());
    set_open(&chat, pane.cx, msg, 0, true);
    let draft = chat.read_with(pane.cx, |c, _| c.composer.clone());
    draft.update(pane.cx, |c, cx| {
        c.set_text(lines(16), cx);
        c.set_cursor(0, cx);
    });
    refresh(pane.cx);
    let list = list_of(&chat, pane.cx);
    // Every row measured: from here on the position in pixels changes only when the transcript scrolls.
    for ix in (0..list.item_count()).rev() {
        show_row(&chat, pane.cx, ix);
    }
    let (output, wide) = (row_of(&chat, pane.cx, msg, 0), row_of(&chat, pane.cx, wide, 0));

    // Where each of them is scrolled to, `None` for one that is not on screen.
    let draft_box = |cx: &mut VisualTestContext| at(cx, "chat-composer").1;
    let read = |pane: &mut Docked<ChatWidget>| -> [Option<(f32, f32)>; 5] {
        let inner = |cx: &mut VisualTestContext, viewport: &'static str, content: &'static str| {
            (cx.debug_bounds(viewport).is_some() && cx.debug_bounds(content).is_some()).then(|| scrolled(cx, viewport, content))
        };
        let block = inner(pane.cx, CODE_VIEWPORT_SELECTOR, CODE_CONTENT_SELECTOR);
        let table = inner(pane.cx, MARKDOWN_TABLE_SELECTOR, MARKDOWN_TABLE_CONTENT_SELECTOR);
        // Within a pixel of its end the transcript holds the end, and is there from the next frame on.
        let position = if list.is_following_tail() { -list.max_offset_for_scrollbar().y } else { list.scroll_px_offset_for_scrollbar().y };
        let transcript = Some((0., f32::from(position)));
        let text = Some((0., first_character(&draft, pane.cx) - draft_box(pane.cx)));
        [block, table, transcript, text, Some(pane.dock_scroll())]
    };
    const NAMES: [&str; 5] = ["the output", "the table", "the transcript", "the draft", "the dock"];
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    // Mostly on with the same gesture; now and then another place, another direction, a rest.
    let window = Bounds::new(point(px(0.), px(0.)), gpui::size(px(330.), px(300.)));
    let (mut x, mut y, mut dx, mut dy) = (160_f32, 150_f32, 0_f32, -20_f32);
    let mut moves = [0usize; 5];
    for step in 0..4000 {
        let fresh = match random(20) {
            0 => {
                // Anywhere, or at one of the small ones, brought into view as "Show in chat" does (a click: the gesture
                // before it is over).
                let aim = [None, Some(CODE_VIEWPORT_SELECTOR), Some(MARKDOWN_TABLE_SELECTOR), Some("chat-composer")][random(4) as usize];
                match aim {
                    // The output starts under the head of its call and the input.
                    Some(CODE_VIEWPORT_SELECTOR) => list.scroll_to(ListOffset { item_ix: output, offset_in_item: px(200.) }),
                    Some(MARKDOWN_TABLE_SELECTOR) => list.scroll_to(ListOffset { item_ix: wide, offset_in_item: px(0.) }),
                    _ => {}
                }
                pause(pane.cx);
                refresh(pane.cx);
                let seen = aim.and_then(|s| pane.cx.debug_bounds(s)).map(|b| b.intersect(&window)).filter(|b| b.size.width > px(8.) && b.size.height > px(8.));
                (x, y) = match seen {
                    Some(b) => (f32::from(b.center().x), f32::from(b.center().y)),
                    None => (5. + random(320) as f32, 5. + random(290) as f32),
                };
                false
            }
            1 | 2 => {
                (dx, dy) = [(0., -20.), (0., 25.), (-30., 0.), (30., 0.), (-25., 4.), (12., -14.), (0., -400.), (0., 400.), (-400., 3.)][random(9) as usize];
                false
            }
            3 | 4 => {
                pause(pane.cx);
                true
            }
            _ => false,
        };
        let phase = if random(30) == 0 { gpui::TouchPhase::Started } else if random(30) == 0 { gpui::TouchPhase::Ended } else { gpui::TouchPhase::Moved };
        let before = read(&mut pane);
        if random(8) == 0 {
            pane.cx.simulate_event(mlc_ui_kit::test_scene::notch(x, y, if dy < 0. { -1. } else { 1. }));
        } else {
            // The jitter of a hand.
            let jitter = random(3) as f32 - 1.;
            pane.cx.simulate_event(event(x, y, dx + if dx == 0. { jitter } else { 0. }, dy + if dy.abs() < 5. { jitter } else { 0. }, phase));
        }
        let after = read(&mut pane);
        let moved: Vec<usize> = (0..5)
            .filter(|&i| matches!((before[i], after[i]), (Some(b), Some(a)) if (a.0 - b.0).abs() > 0.01 || (a.1 - b.1).abs() > 0.01))
            .collect();
        let names: Vec<&str> = moved.iter().map(|&i| NAMES[i]).collect();
        assert!(moved.len() <= 1, "step {step}: one event ({dx}, {dy}) at ({x}, {y}) moved {names:?}: {before:?} -> {after:?}");
        for i in moved {
            moves[i] += 1;
        }
        // Over the transcript, a new flick up or down with room for it is never lost.
        let over_transcript = bounds(pane.cx, TRANSCRIPT).contains(&point(px(x), px(y)));
        if fresh && over_transcript && dx == 0. && names.is_empty() {
            let (at, max) = (after[2].unwrap().1, f32::from(list.max_offset_for_scrollbar().y));
            assert!(if dy < 0. { at <= -max + 0.01 } else { at >= -0.01 }, "step {step}: a new flick ({dy}) at ({x}, {y}) was lost at {at} of {max}");
        }
    }
    assert!(moves.iter().all(|&n| n > 20), "the run moved each of them many times: {moves:?} for {NAMES:?}");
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
        place: Default::default(),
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

/// A swipe to the side has the vertical jitter of a hand in it, a pixel or two per event. The transcript has no use for the
/// swipe, so the jitter does nothing to it: it holds its end and shows the next message, and away from the end it stays put.
#[gpui::test]
fn the_jitter_of_a_sideways_swipe_does_not_move_the_transcript(cx: &mut TestAppContext) {
    let (mut pane, stage) = open(cx, 300., 600., |s| s.chatter(30));
    let chat = pane.widget.clone();
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    let swipe_with_jitter = |cx: &mut VisualTestContext| {
        for dy in [1., 0., 2., -1., 1., 2., 0., 3.] {
            cx.simulate_event(event(x, y, -20., dy, gpui::TouchPhase::Moved));
        }
    };
    swipe_with_jitter(pane.cx);
    assert_eq!(pane.dock_scroll(), (-52., 0.), "the swipe pans the dock to its edge");
    assert!(at_the_end(&chat, pane.cx), "the transcript still holds its end");
    let (room, category) = chat.read_with(pane.cx, |c, cx| (c.room.unwrap(), c.store.read(cx).category_of_room(c.room.unwrap()).unwrap()));
    let message = Message { id: MessageId::new(), category, room, author: agent_author(), created_ms: now_ms(), parts: text("The next one."), status: MessageStatus::Complete, place: Default::default() };
    stage.mock.emit(Event::MessageCreated(message));
    pane.cx.run_until_parked();
    assert!(at_the_end(&chat, pane.cx), "and shows the next message");

    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 200.));
    pause(pane.cx);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    swipe_with_jitter(pane.cx);
    assert_eq!(row_y(pane.cx, row), top, "away from the end it stays where it was scrolled to");
    // A flick of the transcript that drifts to the side is still the transcript's.
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -30.));
    pane.cx.simulate_event(event(x, y, -12., -10., gpui::TouchPhase::Moved));
    assert_eq!(row_y(pane.cx, row) - top, -40.);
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
    stage.mock.emit(Event::MessageCreated(Message { id, category, room, author: agent_author(), created_ms: now_ms(), parts: text("Done."), status: MessageStatus::Complete, place: Default::default() }));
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
    let older = |stage: &Stage| stage.count(|r| matches!(r, Request::RoomPage { room: asked, before: Some(_), .. } if *asked == room));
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

/// A flick up that is longer than what GPUI has measured above the view. Messages nobody has drawn yet are not 0 px high:
/// the flick goes about as far as it pushes, and not over everything at once to the top, where the next page is asked for.
/// First from the end of a room that was just opened, then on the page that has just arrived.
#[gpui::test]
fn a_hard_flick_up_does_not_skip_the_messages_nobody_has_drawn(cx: &mut TestAppContext) {
    let (pane, stage) = open(cx, 700., 600., |s| s.chatter(125));
    let chat = pane.widget.clone();
    let room = chat.read_with(pane.cx, |c, _| c.room.unwrap());
    let older = |stage: &Stage| stage.count(|r| matches!(r, Request::RoomPage { room: asked, before: Some(_), .. } if *asked == room));
    let top = |cx: &mut VisualTestContext| chat.read_with(cx, |c, _| c.list.logical_scroll_top().item_ix);
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    let start = chat.read_with(pane.cx, |c, _| c.rows.len());
    pane.cx.simulate_event(wheel(x, y, 1500.));
    assert!(top(pane.cx) > start / 4, "1,500 px up from the end of {start} rows, now at row {}", top(pane.cx));
    assert_eq!(older(&stage), 0, "the oldest message of the page is far away");

    show_row(&chat, pane.cx, 0);
    pane.cx.simulate_event(wheel(x, y, 1.));
    pump(pane.cx, |cx| chat.read_with(cx, |c, cx| c.store.read(cx).messages(room).len() == 100));
    refresh(pane.cx);
    let before = top(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 900.));
    pane.cx.simulate_event(wheel(x, y, 1.));
    assert!(top(pane.cx) > before / 4, "900 px up from row {before}, now at row {}", top(pane.cx));
    assert_eq!(older(&stage), 1, "the page that has just arrived is not at its top");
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
    let older = |stage: &Stage| stage.count(|r| matches!(r, Request::RoomPage { room: asked, before: Some(_), .. } if *asked == room));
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

// ── what scrolls between the transcript and the composer ──

/// The chat of the seeded agent `name`, whose room holds what `script` says. `before` stages what the daemon answers.
fn open_agent<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
    (width, height): (f32, f32),
    before: impl FnOnce(&Stage, &AgentInfo),
    script: impl FnOnce(&mut Script, &AgentInfo),
) -> (Docked<'a, ChatWidget>, Arc<Stage>, AgentInfo) {
    let (store, stage) = start(cx);
    let a = agent(&store, cx, name);
    before(&stage, &a);
    let mut s = Script::new(a.category, a.room);
    script(&mut s, &a);
    stage.history(a.room, s.messages);
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": a.room }), width, height);
    pump(pane.cx, |cx| store.read_with(cx, |s, _| s.history(a.room).is_some_and(|h| h.load == LoadState::Loaded)));
    refresh(pane.cx);
    (pane, stage, a)
}

/// The code block in a panel of cards (`panel`): it moves alone, then the panel does, and the transcript never.
#[track_caller]
fn assert_the_block_moves_alone_then_the_panel(pane: &mut Docked<ChatWidget>, panel: &'static str) {
    let chat = pane.widget.clone();
    let (x, y) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, panel);
    let range = block_range(pane.cx);
    assert!(range > 60., "the block has something to scroll ({range})");
    let row = row_in_view(&chat, pane.cx);
    let home = (at(pane.cx, CODE_VIEWPORT_SELECTOR).1, row_y(pane.cx, row));
    let all = |pane: &mut Docked<ChatWidget>| {
        (block_y(pane.cx), at(pane.cx, CODE_VIEWPORT_SELECTOR).1 - home.0, row_y(pane.cx, row) - home.1, pane.dock_scroll())
    };
    pane.cx.simulate_event(swipe(x, y, -20.));
    assert_eq!(all(pane), (0., 0., 0., (0., 0.)), "a swipe to the side scrolls neither of them down");
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(pane), (-30., 0., 0., (0., 0.)), "the block takes the wheel, its panel and the transcript stay");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(all(pane), (-range, 0., 0., (0., 0.)), "the rest of the flick ends in the block");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(all(pane), (-range, -10., 0., (0., 0.)), "the next flick scrolls the panel");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 5000.));
    pane.cx.simulate_event(wheel(x, y, 30.));
    assert_eq!(all(pane), (0., -10., 0., (0., 0.)), "back to the start of the block, alone");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 5000.));
    assert_eq!(all(pane), (0., 0., 0., (0., 0.)), "and then the panel to its own start, and no further");
}

/// A command that waits for permission and that no message shows.
#[gpui::test]
fn the_command_of_a_loose_permission_moves_alone_then_the_cards(cx: &mut TestAppContext) {
    let (mut pane, stage, atlas) = open_agent(cx, "Atlas", (900., 1000.), |_, _| {}, |s, _| s.chatter(12));
    stage.mock.emit(Event::PermissionRequested(request(atlas.id, atlas.category, lines(60))));
    refresh(pane.cx);
    assert_the_block_moves_alone_then_the_panel(&mut pane, "chat-loose");
}

// ── plans, questions and skill grants ──

pub(super) fn decision(a: &AgentInfo, kind: DecisionKind, created_ms: u64) -> Decision {
    Decision {
        id: DecisionId::new(),
        agent: a.id,
        category: a.category,
        room: a.room,
        created_ms,
        resolved_ms: None,
        kind,
        state: DecisionState::Pending,
        delivered: false,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    }
}

pub(super) fn plan(goal: &str) -> PlanInput {
    PlanInput { skill: None, goal: goal.into(), steps: vec![PlanStep { what: "do it".into(), tools: vec![], files: vec![] }], network: false }
}

/// A skill whose scan found `n` things, each with a long excerpt of the file (72 px at most).
fn grant(n: u32) -> DecisionKind {
    let finding = |line| SkillFinding {
        rule: "shell.rm-recursive".into(),
        risk: SkillRisk::Caution,
        file: "scripts/clean.sh".into(),
        line: Some(line),
        excerpt: lines(14),
        why: "It deletes outside the skill.".into(),
    };
    DecisionKind::SkillGrant {
        card: Box::new(SkillGrantCard {
            skill: "pdf-tools".into(),
            hash: "0123456789ab".into(),
            description: "Extract text from PDFs".into(),
            risk: SkillRisk::Caution,
            findings: (1..=n).map(finding).collect(),
            total_findings: n,
            requested: SkillGrants { network: true, tools: vec!["write_file".into()], paths: vec![] },
            commands: vec![],
            plan: plan("use the skill"),
            overridden: false,
        }),
    }
}

/// A question answered in a multi-line field (4 rows at most).
fn question() -> DecisionKind {
    let questions = json!({ "title": "Setup", "questions": [{ "id": "why", "type": "text", "label": "Why?" }] });
    DecisionKind::Form { form: mlc_protocol::decision::Form::from_tool_input(&questions, mlc_protocol::decision::FormTier::Open).unwrap() }
}

/// Atlas's chat with three plans waiting (above the composer) and then `card`: the fourth is drawn whole in the transcript.
/// With the card's row, which is scrolled to.
fn open_with_card(cx: &mut TestAppContext, card: DecisionKind) -> (Docked<'_, ChatWidget>, DecisionId, usize) {
    let (mut id, mut msg) = (None, None);
    let cards = std::sync::Mutex::new(Vec::new());
    let (pane, ..) = open_agent(
        cx,
        "Atlas",
        (900., 900.),
        |stage, a| {
            let mut all: Vec<Decision> = (0..3).map(|i| decision(a, DecisionKind::Plan { plan: plan("later") }, i)).collect();
            all.push(decision(a, card, 10));
            id = Some(all[3].id);
            *cards.lock().unwrap() = all.clone();
            stage.answer(move |r| matches!(r, Request::ListDecisions { .. }).then(|| Ok(Response::OwnerDecisions(all.clone()))));
        },
        |s, a| {
            s.chatter(12);
            let class = cards.lock().unwrap()[3].kind.class();
            msg = Some(s.say(Author::Agent(a.id), vec![Part::Decision { decision: cards.lock().unwrap()[3].id, class, title: "card".into() }]));
            s.chatter(12);
        },
    );
    let id = id.unwrap();
    pump(pane.cx, |cx| pane.widget.read_with(cx, |c, cx| c.pending_card_count(cx) == 4));
    refresh(pane.cx);
    let row = row_of(&pane.widget, pane.cx, msg.unwrap(), 0);
    show_row(&pane.widget, pane.cx, row);
    (pane, id, row)
}

/// Where the first character of a text field is on screen: it moves when the field scrolls its text.
fn first_character(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> f32 {
    use gpui::EntityInputHandler as _;
    let b = input.update_in(cx, |i, window, cx| i.bounds_for_range(0..0, Bounds::default(), window, cx)).expect("the field is laid out");
    f32::from(b.top())
}

fn answer_field(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, id: DecisionId) -> Entity<TextInput> {
    let input = chat.read_with(cx, |c, _| match &c.cards.cards.get(&id).expect("the card is drawn").kind {
        decisions::CardKind::Form(f) => f.inputs["why"].clone(),
        _ => panic!("a question"),
    });
    input.update(cx, |i, cx| {
        i.set_text(lines(20), cx);
        i.set_cursor(0, cx);
    });
    refresh(cx);
    input
}

/// A card in the transcript is as tall as it is: the wheel over it is the transcript's, but for the excerpts in it.
#[gpui::test]
fn a_card_in_the_transcript_scrolls_with_it_and_its_excerpts_alone(cx: &mut TestAppContext) {
    let (mut pane, _, row) = open_with_card(cx, grant(1));
    let top = row_y(pane.cx, row);
    // The head of the card: nothing scrolls there but the transcript.
    let head = (at(pane.cx, "decision-card-body").0 + 60., top + 25.);
    pane.cx.simulate_event(wheel(head.0, head.1, -30.));
    assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll()), (-30., (0., 0.)));
    pause(pane.cx);
    assert_the_block_moves_alone_then_the_transcript(&mut pane, row);
}

#[gpui::test]
fn the_text_of_an_answer_in_the_transcript_scrolls_alone(cx: &mut TestAppContext) {
    let (mut pane, id, row) = open_with_card(cx, question());
    let chat = pane.widget.clone();
    let input = answer_field(&chat, pane.cx, id);
    let (top, text) = (row_y(pane.cx, row), first_character(&input, pane.cx));
    let (x, y) = (at(pane.cx, "decision-card-body").0 + 60., text + 20.);
    let all = |pane: &mut Docked<ChatWidget>| (first_character(&input, pane.cx) - text, row_y(pane.cx, row) - top, pane.dock_scroll());

    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!(all(&mut pane), (-20., 0., (0., 0.)), "the text moves in its field, the transcript stays");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    pane.cx.simulate_event(wheel(x, y, -20.));
    let (end, moved, dock) = all(&mut pane);
    assert!(end < -100.);
    assert_eq!((moved, dock), (0., (0., 0.)));
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!(all(&mut pane), (end - 20., -20., (0., 0.)), "at the end of the text the transcript scrolls, the field with it");
}

/// The review panel: one card over the dimmed window. Its body scrolls, the excerpts in it scroll alone, and nothing of it
/// reaches the chat behind.
#[gpui::test]
fn the_review_panel_scrolls_its_card_and_an_excerpt_in_it_alone(cx: &mut TestAppContext) {
    let (mut pane, id, _) = open_with_card(cx, grant(4));
    let chat = pane.widget.clone();
    pane.cx.simulate_resize(gpui::size(px(900.), px(460.)));
    show_row(&chat, pane.cx, 6);
    let row = row_in_view(&chat, pane.cx);
    let top = row_y(pane.cx, row);
    chat.update(pane.cx, |c, cx| c.open_review(id, cx));
    refresh(pane.cx);
    // The card in the panel is drawn last. Bring its last excerpt into view.
    let body = bounds(pane.cx, "decision-card-body");
    let (x, y) = (f32::from(body.left()) + 60., f32::from(body.top()) + 20.);
    let block_top = |cx: &mut VisualTestContext| at(cx, CODE_VIEWPORT_SELECTOR).1;
    let home = block_top(pane.cx);
    pane.cx.simulate_event(swipe(x, y, -20.));
    assert_eq!(block_top(pane.cx), home, "a swipe to the side does not scroll the card down");
    pane.cx.simulate_event(wheel(x, y, -40.));
    assert_eq!((block_top(pane.cx) - home, block_y(pane.cx), row_y(pane.cx, row) - top), (-40., 0., 0.), "the body of the card scrolls, the chat behind does not");
    let to_block = f32::from(body.center().y) - 40. - block_top(pane.cx);
    pane.cx.simulate_event(wheel(x, y, to_block));
    pause(pane.cx);

    let (bx, by) = middle(pane.cx, CODE_VIEWPORT_SELECTOR, "decision-card-body");
    let (home, range) = (block_top(pane.cx), block_range(pane.cx));
    let all = |pane: &mut Docked<ChatWidget>| (block_y(pane.cx), block_top(pane.cx) - home, row_y(pane.cx, row) - top, pane.dock_scroll());
    pane.cx.simulate_event(wheel(bx, by, -20.));
    assert_eq!(all(&mut pane), (-20., 0., 0., (0., 0.)), "the excerpt moves alone");
    pane.cx.simulate_event(wheel(bx, by, -5000.));
    pane.cx.simulate_event(wheel(bx, by, -20.));
    assert_eq!(all(&mut pane), (-range, 0., 0., (0., 0.)));
    pause(pane.cx);
    pane.cx.simulate_event(wheel(bx, by, -20.));
    assert_eq!(all(&mut pane), (-range, -20., 0., (0., 0.)), "at its end the card scrolls");

    // The card at its end, the footer and the dim around the panel: all quiet.
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let end = block_top(pane.cx);
    for (x, y) in [(x, y), (450., f32::from(body.bottom()) + 20.), (10., 200.)] {
        pause(pane.cx);
        pane.cx.simulate_event(wheel(x, y, -30.));
        pane.cx.simulate_event(wheel(x, y, 5.));
        assert_eq!((row_y(pane.cx, row) - top, pane.dock_scroll()), (0., (0., 0.)), "nothing behind the panel moves at ({x}, {y})");
    }
    assert!((block_top(pane.cx) - end).abs() <= 30.);
}

/// An answer typed in the review panel.
#[gpui::test]
fn the_text_of_an_answer_in_the_review_panel_scrolls_alone(cx: &mut TestAppContext) {
    let (pane, id, _) = open_with_card(cx, question());
    let chat = pane.widget.clone();
    // So low that the card with one question has to scroll.
    pane.cx.simulate_resize(gpui::size(px(900.), px(300.)));
    chat.update(pane.cx, |c, cx| c.open_review(id, cx));
    refresh(pane.cx);
    let input = answer_field(&chat, pane.cx, id);
    let body = bounds(pane.cx, "decision-card-body");
    let text = first_character(&input, pane.cx);
    let (x, y) = (f32::from(body.left()) + 60., text + 12.);
    assert!(body.contains(&point(px(x), px(y))), "the field is in view");
    pane.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!(first_character(&input, pane.cx) - text, -20.);
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let end = first_character(&input, pane.cx);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(first_character(&input, pane.cx), end, "the rest of the flick ends in the field");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(first_character(&input, pane.cx), end - 10., "then the card scrolls, with the field in it");
}

// ── the composer's lists and panels, over the transcript ──

/// Atlas's chat with a transcript that could go either way: whatever the wheel does to it by mistake shows.
fn open_midway(cx: &mut TestAppContext, size: (f32, f32)) -> (Docked<'_, ChatWidget>, Behind) {
    let (mut pane, ..) = open_agent(cx, "Atlas", size, |_, _| {}, |s, _| s.chatter(30));
    let behind = midway(&mut pane);
    let chat = pane.widget.clone();
    pane.cx.update(|window, cx| {
        let composer = chat.read(cx).composer.focus_handle(cx);
        window.focus(&composer, cx)
    });
    pane.cx.run_until_parked();
    (pane, behind)
}

/// Scrolls the transcript to somewhere between its ends.
fn midway(pane: &mut Docked<ChatWidget>) -> Behind {
    let (x, y) = middle(pane.cx, TRANSCRIPT, TRANSCRIPT);
    pane.cx.simulate_event(wheel(x, y, 5000.));
    pane.cx.simulate_event(wheel(x, y, -400.));
    pause(pane.cx);
    let row = row_in_view(&pane.widget.clone(), pane.cx);
    Behind { row, top: row_y(pane.cx, row) }
}

/// The transcript behind a panel: where it was.
struct Behind {
    row: usize,
    top: f32,
}

impl Behind {
    /// How far the transcript and the dock have moved since.
    fn moved(&self, pane: &mut Docked<ChatWidget>) -> (f32, (f32, f32)) { (row_y(pane.cx, self.row) - self.top, pane.dock_scroll()) }
}

const STILL: (f32, (f32, f32)) = (0., (0., 0.));

fn type_text(pane: &mut Docked<ChatWidget>, text: &str) {
    let composer = pane.widget.read_with(pane.cx, |c, _| c.composer.clone());
    composer.update(pane.cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
    pane.cx.run_until_parked();
}

/// The items `prefix-0`, `prefix-1`, ... that are drawn, with their tops.
fn items(cx: &mut VisualTestContext, prefix: &str) -> Vec<(usize, f32)> {
    (0..200).filter_map(|i| cx.debug_bounds(leak(format!("{prefix}-{i}"))).map(|b| (i, f32::from(b.top())))).collect()
}

/// The list of the items `prefix-0`, `prefix-1`, ... scrolls in its panel, to its end and back, and nothing behind the
/// panel moves, not at the ends of the list either.
#[track_caller]
fn assert_the_list_scrolls_in_its_panel(pane: &mut Docked<ChatWidget>, behind: &Behind, prefix: &str) {
    let first = items(pane.cx, prefix)[0].0;
    let b = bounds(pane.cx, leak(format!("{prefix}-{first}")));
    let (x, y, home) = (f32::from(b.center().x), f32::from(b.center().y), f32::from(b.top()));
    let top = |cx: &mut VisualTestContext| items(cx, prefix)[0].1 - home;
    pane.cx.simulate_event(swipe(x, y, -20.));
    assert_eq!((top(pane.cx), behind.moved(pane)), (0., STILL), "a swipe to the side does not scroll it down");
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!((top(pane.cx), behind.moved(pane)), (-10., STILL), "`{prefix}-{first}` moves with its list, the transcript stays");
    pane.cx.simulate_event(wheel(x, y, 40.));
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 30.));
    assert_eq!((top(pane.cx), behind.moved(pane)), (0., STILL), "at its start the panel keeps the wheel");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let end = items(pane.cx, prefix);
    assert!(end.last().unwrap().1 - end[0].1 > 0. && end[0].1 < home, "the list went to its end");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!((items(pane.cx, prefix), behind.moved(pane)), (end, STILL), "and at its end");
    pane.cx.simulate_event(wheel(x, y, 5000.));
    pause(pane.cx);
}

/// What every panel over the dimmed window has to do: the wheel beside it moves nothing, and the press that closes it
/// presses nothing (the fullscreen button of the pane, say).
#[track_caller]
fn assert_the_window_behind_is_out_of_reach(pane: &mut Docked<ChatWidget>, behind: &Behind, open: impl Fn(&ChatWidget) -> bool) {
    let chat = pane.widget.clone();
    let view = bounds(pane.cx, TRANSCRIPT);
    // The upper right corner of the transcript, which no panel reaches, and the gutter to its left.
    for (x, y) in [(f32::from(view.right()) - 6., f32::from(view.top()) + 6.), (6., f32::from(view.top()) + 20.)] {
        pause(pane.cx);
        pane.cx.simulate_event(wheel(x, y, -30.));
        pane.cx.simulate_event(wheel(x, y, 60.));
        assert_eq!(behind.moved(pane), STILL, "the wheel beside the panel ({x}, {y}) moves nothing");
    }
    assert!(chat.read_with(pane.cx, |c, _| open(c)), "and does not close it");
    let (button, full) = (leak(format!("dock-fullscreen:{}", pane.pane)), leak(format!("dock-fullscreen-glyph:{}:exit", pane.pane)));
    click(pane.cx, button);
    assert!(!chat.read_with(pane.cx, |c, _| open(c)), "a press beside the panel closes it");
    assert!(pane.cx.debug_bounds(full).is_none(), "and presses nothing behind it");
    assert_eq!(behind.moved(pane), STILL);
    click(pane.cx, button);
    assert!(pane.cx.debug_bounds(full).is_some(), "the window is back in use");
}

/// Commands offered while typing: the list scrolls by itself. It is no dialog: the transcript beside it can still be read,
/// scrolled and clicked, and a click puts the list away.
#[gpui::test]
fn the_suggestions_scroll_alone_and_leave_the_transcript_beside_them_alone(cx: &mut TestAppContext) {
    let (mut pane, behind) = open_midway(cx, (900., 700.));
    type_text(&mut pane, "/");
    assert_the_list_scrolls_in_its_panel(&mut pane, &behind, "chat-suggestion");
    // The head of the panel does not scroll and lets nothing through.
    let first = bounds(pane.cx, "chat-suggestion-0");
    pane.cx.simulate_event(wheel(f32::from(first.left()) + 20., f32::from(first.top()) - 20., -30.));
    assert_eq!((bounds(pane.cx, "chat-suggestion-0"), behind.moved(&mut pane)), (first, STILL));

    let beside = (f32::from(first.right()) + 60., f32::from(first.top()) + 10.);
    pane.cx.simulate_event(wheel(beside.0, beside.1, -30.));
    assert_eq!(behind.moved(&mut pane), (-30., (0., 0.)), "beside the panel the transcript scrolls");
    assert!(pane.cx.debug_bounds("chat-suggestion-0").is_some(), "and the list stays");
    click_at(pane.cx, beside.0, beside.1);
    assert!(pane.cx.debug_bounds("chat-suggestion-0").is_none(), "a click there puts it away");
}

#[gpui::test]
fn the_prompt_library_scrolls_alone_over_a_window_out_of_reach(cx: &mut TestAppContext) {
    // A low window: the panel has room for a few prompts.
    let (mut pane, behind) = open_midway(cx, (900., 460.));
    pane.cx.simulate_keystrokes("secondary-/");
    assert_the_list_scrolls_in_its_panel(&mut pane, &behind, "completion");
    // The pointer still picks: Enter inserts the prompt it is on.
    let prompts = items(pane.cx, "completion");
    assert!(prompts.len() > 3);
    let second = bounds(pane.cx, "completion-1").center();
    pane.cx.simulate_mouse_move(second, None, gpui::Modifiers::none());
    pane.cx.simulate_keystrokes("enter");
    let hovered = pane.widget.read_with(pane.cx, |c, cx| c.composer.read(cx).text().to_string());
    type_text(&mut pane, "");
    pane.cx.simulate_keystrokes("secondary-/");
    click(pane.cx, "completion-1");
    let clicked = pane.widget.read_with(pane.cx, |c, cx| c.composer.read(cx).text().to_string());
    assert!(!hovered.is_empty() && hovered == clicked, "{hovered:?} {clicked:?}");

    // The composer is not dimmed and stays in use: its button puts the library away.
    type_text(&mut pane, "");
    pane.cx.simulate_keystrokes("secondary-/");
    click(pane.cx, "prompt-button");
    assert!(!pane.widget.read_with(pane.cx, |c, _| c.is_prompt_library_open()));
    pane.cx.simulate_keystrokes("secondary-/");
    assert_the_window_behind_is_out_of_reach(&mut pane, &behind, ChatWidget::is_prompt_library_open);
}

#[gpui::test]
fn the_delivery_panel_scrolls_alone_over_a_window_out_of_reach(cx: &mut TestAppContext) {
    let (mut pane, _) = open_midway(cx, (900., 460.));
    pane.cx.simulate_keystrokes("secondary-shift-d");
    // A paused queue with a few drafts: more than the panel has room for.
    click(pane.cx, "queue-toggle");
    click(pane.cx, "queue-close");
    for text in ["one", "two", "three", "four"] {
        type_text(&mut pane, text);
        assert!(pane.widget.update(pane.cx, |c, cx| c.send_from_composer(cx)));
        pane.cx.run_until_parked();
    }
    let behind = midway(&mut pane);
    pane.cx.simulate_keystrokes("secondary-shift-d");
    assert_the_list_scrolls_in_its_panel(&mut pane, &behind, "queue-delete");
    assert_the_window_behind_is_out_of_reach(&mut pane, &behind, ChatWidget::is_delivery_open);
}

#[gpui::test]
fn each_list_of_the_model_picker_scrolls_alone_over_a_window_out_of_reach(cx: &mut TestAppContext) {
    // So low that the dock itself could scroll, and no list of the picker fits.
    let (mut pane, behind) = open_midway(cx, (900., 230.));
    pane.cx.simulate_keystrokes("secondary-shift-m");
    // Once for the favorites, twice for every model.
    click(pane.cx, "favorites");
    click(pane.cx, "favorites");
    let rest = |cx: &mut VisualTestContext, moving: &str| {
        ["choose-model", "model-account", "effort"].iter().filter(|p| **p != moving).map(|p| items(cx, p)).collect::<Vec<_>>()
    };
    for list in ["choose-model", "model-account", "effort"] {
        let others = rest(pane.cx, list);
        assert_the_list_scrolls_in_its_panel(&mut pane, &behind, list);
        assert_eq!(rest(pane.cx, list), others, "the other two lists do not move with `{list}`");
    }
    assert_the_window_behind_is_out_of_reach(&mut pane, &behind, ChatWidget::is_model_picker_open);
}

/// The button that opened the picker is behind the dim like the rest: pressing it again closes the picker, once.
#[gpui::test]
fn the_button_of_the_model_picker_closes_it_again(cx: &mut TestAppContext) {
    let (pane, _) = open_midway(cx, (900., 700.));
    let is_open = |cx: &mut VisualTestContext| pane.widget.read_with(cx, |c, _| c.is_model_picker_open());
    click(pane.cx, "model-picker");
    assert!(is_open(pane.cx));
    click(pane.cx, "model-picker");
    assert!(!is_open(pane.cx), "closed, and not opened anew by the same press");
    click(pane.cx, "model-picker");
    assert!(is_open(pane.cx));
}

/// The arrow keys keep the highlighted item in view, in every list of the composer, and typing sends a list back to its top.
#[gpui::test]
fn the_arrow_keys_scroll_the_highlighted_item_into_view(cx: &mut TestAppContext) {
    let (mut pane, _) = open_midway(cx, (900., 460.));
    // The rows of a list that are in view, from the row it starts with (its top is the top of the list) to `height` below.
    let in_view = |cx: &mut VisualTestContext, prefix: &str, (top, height): (f32, f32)| -> Vec<usize> {
        let rows = (0..200).filter_map(|i| cx.debug_bounds(leak(format!("{prefix}-{i}"))).map(|b| (i, b)));
        rows.filter(|(_, b)| f32::from(b.top()) >= top - 1. && f32::from(b.bottom()) <= top + height + 1.).map(|(i, _)| i).collect()
    };

    type_text(&mut pane, "/");
    let list = (at(pane.cx, "chat-suggestion-0").1, 240.);
    assert!(!in_view(pane.cx, "chat-suggestion", list).contains(&9));
    for _ in 0..9 {
        pane.cx.simulate_keystrokes("down");
    }
    assert!(in_view(pane.cx, "chat-suggestion", list).contains(&9), "nine down: the tenth command is in view");
    type_text(&mut pane, "/a");
    type_text(&mut pane, "/");
    assert_eq!(at(pane.cx, "chat-suggestion-0").1, list.0, "typing starts from the top");
    pane.cx.simulate_keystrokes("up");
    let last = items(pane.cx, "chat-suggestion").last().unwrap().0;
    assert!(in_view(pane.cx, "chat-suggestion", list).contains(&last), "up from the first is the last");

    type_text(&mut pane, "");
    pane.cx.simulate_keystrokes("secondary-/");
    let top = at(pane.cx, "completion-0").1;
    let last = items(pane.cx, "completion").last().unwrap().0;
    // The list ends where the panel's footer starts, above the composer.
    let list = (top, at(pane.cx, "prompt-delivery").1 - top);
    assert!(!in_view(pane.cx, "completion", list).contains(&last));
    pane.cx.simulate_keystrokes("up");
    assert!(in_view(pane.cx, "completion", list).contains(&last), "up from the first prompt is the last");
    type_text(&mut pane, "x");
    assert_eq!(at(pane.cx, "completion-0").1, top, "typing starts from the top here too");
    pane.cx.simulate_keystrokes("escape");

    pane.cx.simulate_keystrokes("secondary-shift-m");
    click(pane.cx, "favorites");
    click(pane.cx, "favorites");
    let top = at(pane.cx, "choose-model-0").1;
    let list = (top, at(pane.cx, "access").1 - top);
    let seen = in_view(pane.cx, "choose-model", list);
    let next = seen.last().unwrap() + 3;
    for _ in 0..next {
        pane.cx.simulate_keystrokes("down");
    }
    assert!(!seen.contains(&next) && in_view(pane.cx, "choose-model", list).contains(&next), "the {next}. model is in view");
}

// ── the trajectory and the image viewer ──

#[gpui::test]
fn the_steps_of_the_trajectory_or_the_dock(cx: &mut TestAppContext) {
    let (mut pane, _) = open(cx, 700., 240., |s| {
        for i in 0..40 {
            s.say(Author::Human, text(format!("do {i}")));
            s.say(agent_author(), tool(format!("done {i}")));
        }
    });
    let chat = pane.widget.clone();
    chat.update(pane.cx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
    refresh(pane.cx);
    let list = chat.read_with(pane.cx, |c, _| c.traj_list.clone());
    let view = list.viewport_bounds();
    let over = (f32::from(view.center().x), f32::from(view.top()) + 10.);
    assert!(over.1 < 235., "the steps are in view: {view:?}");
    assert_the_list_or_the_dock(&mut pane, over, move |_| f32::from(list.scroll_px_offset_for_scrollbar().y));
}

/// The steps of a task are read while the agent works on it: each new one makes the heading count one more, and what is in
/// view does not move.
#[gpui::test]
fn a_new_step_does_not_move_the_trajectory_that_is_read(cx: &mut TestAppContext) {
    let (pane, stage) = open(cx, 700., 500., |s| {
        s.say(Author::Human, text("do it"));
        for i in 0..40 {
            s.say(agent_author(), tool(format!("done {i}")));
        }
    });
    let chat = pane.widget.clone();
    chat.update(pane.cx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
    refresh(pane.cx);
    let (room, category) = chat.read_with(pane.cx, |c, cx| (c.room.unwrap(), c.store.read(cx).category_of_room(c.room.unwrap()).unwrap()));
    let list = chat.read_with(pane.cx, |c, _| c.traj_list.clone());
    let over = list.viewport_bounds().center();
    pane.cx.simulate_event(wheel(over.x.into(), over.y.into(), -333.));
    let place = |list: &ListState| (list.logical_scroll_top().item_ix, list.logical_scroll_top().offset_in_item, list.scroll_px_offset_for_scrollbar().y);
    let reading = place(&list);
    assert_eq!(reading.2, px(-333.));
    for i in 0..3 {
        let before = list.item_count();
        let mut step = Script::new(category, room);
        step.say(agent_author(), tool(format!("more {i}")));
        let mut step = step.messages.remove(0);
        step.created_ms = now_ms() + i;
        step.place.seq = 1000 + i;
        stage.mock.emit(Event::MessageCreated(step));
        pane.cx.run_until_parked();
        refresh(pane.cx);
        assert_eq!(list.item_count(), before + 1, "the step is there");
        assert_eq!(place(&list), reading, "and nothing in view has moved");
    }
}

/// The image viewer covers the window: the wheel zooms the image, and the transcript under it stays.
#[gpui::test]
fn the_wheel_in_the_image_viewer_zooms_and_moves_nothing_behind_it(cx: &mut TestAppContext) {
    let (mut pane, stage, atlas) = open_agent(cx, "Atlas", (800., 600.), |_, _| {}, |s, _| s.chatter(30));
    let behind = midway(&mut pane);
    let source = attachment::AttachmentSource::Bytes { name: "shot.png".into(), data: png(300, 200) };
    let Ok(Response::Attachment(picture)) = stage.mock.handle(Request::AddAttachment { category: atlas.category, source }) else { panic!("no attachment") };
    pane.widget.clone().update_in(pane.cx, |c, window, cx| c.open_lightbox(picture, window, cx));
    // The image is decoded off the main thread.
    let drawn = |cx: &mut VisualTestContext| cx.debug_bounds(LIGHTBOX_IMAGE_SELECTOR);
    for _ in 0..1000 {
        refresh(pane.cx);
        if drawn(pane.cx).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let width = |cx: &mut VisualTestContext| f32::from(drawn(cx).expect("the image is drawn").size.width);
    assert_eq!(width(pane.cx), 300.);
    pane.cx.simulate_event(wheel(400., 300., 60.));
    assert!(width(pane.cx) > 450., "it zooms in ({})", width(pane.cx));
    pane.cx.simulate_event(wheel(400., 300., -60.));
    assert!((width(pane.cx) - 300.).abs() < 1., "and out again");
    pane.cx.simulate_event(swipe(400., 300., -60.));
    assert!((width(pane.cx) - 300.).abs() < 1., "a swipe to the side does nothing to it");
    // The bar over the image and the hint under it do not zoom.
    for y in [10., 592.] {
        pause(pane.cx);
        pane.cx.simulate_event(wheel(400., y, -60.));
        assert!((width(pane.cx) - 300.).abs() < 1.);
    }
    assert_eq!(behind.moved(&mut pane), STILL, "and nothing of all that reached the transcript");
}
