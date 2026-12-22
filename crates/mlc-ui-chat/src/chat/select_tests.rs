//! Selecting and copying in the transcript, on the real widget in the real dock (the mechanism itself is tested in
//! `mlc-ui-kit/tests/select.rs`).

use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext, point};
use mlc_ui_kit::{
    select::probe::*,
    test_scene::wheel,
};

use super::scroll_tests::{open, set_open, show_row};
use super::*;
use crate::test_stage::{Docked, bounds, pump, refresh, text};

const TRANSCRIPT: &str = "chat-transcript";

fn agent_author() -> Author { Author::Agent(AgentId::new()) }

/// A turn that thinks, runs a tool and answers.
fn turn() -> Vec<Part> {
    vec![
        Part::Reasoning { text: "let me look".into() },
        Part::Text { text: "I ran it:".into() },
        Part::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({ "command": "ls" }) },
        Part::ToolResult { call_id: "c1".into(), output: "a.rs\n\tb.rs".into(), is_error: false },
        Part::Text { text: "Two files, see [the list](https://example.com/list).\n\n```sh\nls -a\n```".into() },
    ]
}

/// The row of the turn's part that `is` says yes to, and the number of that part. (A room is handed out without the
/// reasoning of finished turns.)
fn part_row(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, id: MessageId, is: impl Fn(&Part) -> bool) -> (usize, usize) {
    chat.read_with(cx, |c, cx| {
        let part = c.store.read(cx).message(c.room.unwrap(), id).unwrap().parts.iter().position(is).unwrap();
        (c.rows.iter().position(|r| r.key == model::RowKey::Part(id, part, 0)).unwrap(), part)
    })
}

fn is_call(part: &Part) -> bool { matches!(part, Part::ToolCall { .. }) }

fn wheel_over(cx: &mut VisualTestContext, dy: f32) {
    let c = bounds(cx, TRANSCRIPT).center();
    cx.simulate_event(wheel(f32::from(c.x), f32::from(c.y), dy));
    cx.run_until_parked();
}

#[gpui::test]
fn a_selection_runs_across_messages_and_tool_output(cx: &mut TestAppContext) {
    let (mut turn_id, mut last) = (None, None);
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 900., 1200., |s| {
        s.say(Author::Human, text("Please list **the files**."));
        turn_id = Some(s.say(agent_author(), turn()));
        last = Some(s.say(Author::Human, text("Thank you.")));
    });
    let (from, to) = (before(cx, "Please"), behind(cx, "Thank"));
    drag(cx, from, to);
    // Closed, a tool call is a heading: nothing to read, nothing to copy. Neither are names and times.
    let around = |inside: &str| format!("Please list the files.\n\n{inside}Two files, see the list.\n\nls -a\n\nThank");
    assert_eq!(copied(cx), around("I ran it:\n\n"));
    let (_, call) = part_row(&chat, cx, turn_id.unwrap(), is_call);
    set_open(&chat, cx, turn_id.unwrap(), call, true);
    assert_eq!(copied(cx), around("I ran it:\n\nls\n\na.rs\n\tb.rs\n\n").replace("\n\nls\n\n", &format!("\n\n{}\n\n", serde_json::to_string_pretty(&json!({ "command": "ls" })).unwrap())));
    // In the output alone.
    let (from, to) = (before(cx, "a.rs"), behind(cx, "b.rs"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "a.rs\n\tb.rs");
    // All of it is one message; in a code block it is the block.
    let at = place(cx, "Two files").center();
    clicks(cx, at, 1);
    press(cx, "a");
    let all = copied(cx);
    assert!(all.starts_with("I ran it:") && all.ends_with("ls -a") && !all.contains("Thank"), "{all}");
    let at = place(cx, "ls -a").center();
    clicks(cx, at, 1);
    press(cx, "a");
    assert_eq!(copied(cx), "ls -a");
}

#[gpui::test]
fn everything_that_is_clicked_still_is(cx: &mut TestAppContext) {
    let mut turn_id = None;
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 900., 900., |s| {
        s.say(Author::Human, text("Please list the files."));
        turn_id = Some(s.say(agent_author(), turn()));
    });
    let (row, call) = part_row(&chat, cx, turn_id.unwrap(), is_call);
    let is_open = |cx: &mut VisualTestContext| chat.read_with(cx, |c, _| c.open_parts.contains(&(turn_id.unwrap(), call)));
    // The link: not after a drag, but with a click.
    let (from, to) = (before(cx, "the list"), behind(cx, "the list"));
    drag(cx, from, to);
    assert_eq!((copied(cx).as_str(), cx.opened_url()), ("the list", None));
    clicks(cx, to, 1);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/list"));
    // The heading of a tool call, twice, and its output between the clicks.
    // (A row that opens moves up: the transcript stands on its end.)
    let head = |cx: &mut VisualTestContext| {
        let row = bounds(cx, crate::test_stage::leak(format!("{ROW_SELECTOR}-{row}")));
        point(row.center().x, row.top() + px(24.))
    };
    let at = head(cx);
    clicks(cx, at, 1);
    assert!(is_open(cx));
    let output = place(cx, "a.rs");
    clicks(cx, output.center(), 1);
    drag(cx, output.origin + point(px(1.), px(5.)), output.origin + point(px(20.), px(5.)));
    assert!(is_open(cx), "a click and a drag in the output close nothing");
    let at = head(cx);
    clicks(cx, at, 1);
    assert!(!is_open(cx));
    // A copy button over the text, with a selection under it.
    let (from, to) = (before(cx, "I ran"), behind(cx, "I ran it:"));
    drag(cx, from, to);
    let (row, _) = part_row(&chat, cx, turn_id.unwrap(), |part| matches!(part, Part::Text { .. }));
    let row = bounds(cx, crate::test_stage::leak(format!("{ROW_SELECTOR}-{row}")));
    let button = point(row.right() - px(12.), row.top() + px(12.));
    cx.simulate_mouse_move(button, None, Modifiers::none());
    clicks(cx, button, 1);
    let raw = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert!(raw.contains("[the list](https://example.com/list)"), "the button copies the message as it was written: {raw}");
    assert_eq!(copied(cx), "I ran it:", "and leaves the selection alone");
}

#[gpui::test]
fn a_press_on_jump_to_latest_is_none_on_the_text_behind(cx: &mut TestAppContext) {
    let (Docked { cx, .. }, _) = open(cx, 700., 500., |s| {
        s.say(agent_author(), text((0..200).map(|i| format!("long line number {i} that goes on and on for the whole width of the column")).collect::<Vec<_>>().join("\n\n")));
    });
    for _ in 0..5 {
        wheel_over(cx, 200.);
    }
    refresh(cx);
    let pill = bounds(cx, JUMP_SELECTOR).center();
    cx.simulate_mouse_down(pill, MouseButton::Left, Modifiers::none());
    drag_on(cx, pill, pill - point(px(0.), px(120.)));
    assert!(marked(cx).is_empty());
    cx.simulate_mouse_up(pill, MouseButton::Left, Modifiers::none());
}

#[gpui::test]
fn a_selection_survives_what_streams_in(cx: &mut TestAppContext) {
    let (Docked { widget: chat, cx, .. }, stage) = open(cx, 700., 900., |s| {
        s.say(Author::Human, text("Please begin."));
    });
    let (room, category) = chat.read_with(cx, |c, cx| {
        let room = c.room.unwrap();
        (room, c.store.read(cx).category_of_room(room).unwrap())
    });
    let id = MessageId::new();
    let message = |parts: Vec<Part>, status| Message { id, category, room, author: agent_author(), created_ms: u64::MAX / 4, parts, status, place: Default::default() };
    stage.mock.emit(Event::MessageCreated(message(vec![Part::Reasoning { text: "hm".into() }, Part::Text { text: "It says **bo".into() }], MessageStatus::Streaming)));
    refresh(cx);
    let (from, to) = (before(cx, "begin"), behind(cx, "says"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "begin.\n\nIt says");
    for word in ["ld** and", " goes on\n\n", "```rust\nlet x = 1;\n", "```\n\nend"] {
        stage.mock.emit(Event::MessageDelta { id, category, room, delta: PartDelta::Text { index: 1, text: word.into() } });
        refresh(cx);
        assert_eq!(copied(cx), "begin.\n\nIt says");
        assert_eq!(marked(cx), ["begin.", "It says"]);
    }
    // At the end of the turn its reasoning is dropped, so its text is another part of it.
    stage.mock.emit(Event::MessageCreated(message(vec![Part::Text { text: "It says **bold** and goes on".into() }], MessageStatus::Complete)));
    refresh(cx);
    chat.read_with(cx, |c, cx| assert_eq!(c.store.read(cx).messages(room).last().unwrap().parts.len(), 1));
    assert_eq!(copied(cx), "begin.\n\nIt says");
    // Into the text while it grows: the drag goes on where the pointer is.
    let from = before(cx, "bold");
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    let to = behind(cx, "and");
    drag_on(cx, from, to);
    stage.mock.emit(Event::MessageCreated(message(text("It says **bold** and goes on and on"), MessageStatus::Complete)));
    refresh(cx);
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
    assert_eq!(copied(cx), "bold and");
}

#[gpui::test]
fn rows_that_left_the_screen_are_copied_too(cx: &mut TestAppContext) {
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 420., 500., |s| {
        s.chatter(20);
        s.say(agent_author(), turn());
        s.chatter(20);
    });
    show_row(&chat, cx, 3);
    let first: usize = (0..20).find(|i| try_place(cx, &format!("note {i}")).is_some()).unwrap();
    let from = before(cx, &format!("note {first}"));
    clicks(cx, from, 1);
    let end = chat.read_with(cx, |c, _| c.rows.len());
    show_row(&chat, cx, end - 6);
    assert!(try_place(cx, "Two files").is_none());
    let to = place(cx, "second");
    cx.simulate_click(point(to.right() - px(1.), to.center().y), Modifiers::shift());
    let copied = copied(cx);
    let note = |i: usize| format!("note {i}\n\nwith a second paragraph");
    assert!(copied.starts_with(&[note(first), note(first + 1)].join("\n\n")), "{copied}");
    assert!(copied.contains(&format!("{}\n\nI ran it:\n\nTwo files, see the list.\n\nls -a\n\n{}", note(19), note(0))), "{copied}");
    assert!(copied.ends_with("with a second"), "{copied}");
}

#[gpui::test]
fn a_drag_to_the_top_scrolls_and_loads_what_is_older(cx: &mut TestAppContext) {
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 700., 500., |s| s.chatter(400));
    let loaded = |cx: &mut VisualTestContext| chat.read_with(cx, |c, cx| c.store.read(cx).messages(c.room.unwrap()).len());
    let before_drag = loaded(cx);
    assert!(before_drag < 400);
    show_row(&chat, cx, 2);
    let from = place(cx, "second paragraph").center();
    let above = point(from.x, bounds(cx, TRANSCRIPT).top() - px(20.));
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    drag_on(cx, from, above);
    pump(cx, |cx| {
        cx.executor().advance_clock(std::time::Duration::from_millis(16));
        chat.read_with(cx, |c, cx| c.store.read(cx).messages(c.room.unwrap()).len()) > before_drag
    });
    for _ in 0..30 {
        cx.executor().advance_clock(std::time::Duration::from_millis(16));
        cx.run_until_parked();
    }
    cx.simulate_mouse_up(above, MouseButton::Left, Modifiers::none());
    let copied = copied(cx);
    let notes: Vec<usize> = copied.lines().filter_map(|l| l.strip_prefix("note ")?.parse().ok()).collect();
    assert!(notes.len() > 3 && notes.windows(2).all(|w| w[1] == w[0] + 1), "{notes:?}");
    assert!(copied.ends_with("with a s") || copied.contains("second"), "{copied}");
}

#[gpui::test]
fn the_message_box_keeps_the_keys(cx: &mut TestAppContext) {
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 700., 600., |s| {
        s.say(Author::Human, text("Some words"));
    });
    cx.update(|window, cx| window.focus(&chat.focus_handle(cx), cx));
    let at = place(cx, "words").center();
    clicks(cx, at, 2);
    assert_eq!(copied(cx), "words");
    cx.simulate_input("typed");
    assert_eq!(chat.read_with(cx, |c, cx| c.composer.read(cx).text().to_owned()), "typed", "a click on text leaves the box ready");
    assert!(marked(cx).is_empty());
    press(cx, "a");
    assert_eq!(copied(cx), "typed");
}

#[gpui::test]
fn errors_can_be_copied(cx: &mut TestAppContext) {
    let (Docked { widget: chat, cx, .. }, _) = open(cx, 700., 700., |s| {
        s.say(agent_author(), text("I tried"));
        s.messages.last_mut().unwrap().status = MessageStatus::Failed { error: "the model said no (429)".into() };
    });
    let (from, to) = (before(cx, "tried"), behind(cx, "(429)"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "tried\n\nthe model said no (429)");
    chat.update(cx, |c, cx| {
        c.error = Some("could not send: no route".into());
        cx.notify();
    });
    let at = place(cx, "route").center();
    clicks(cx, at, 3);
    assert_eq!(copied(cx), "could not send: no route");
}

#[gpui::test]
fn a_right_click_on_a_message_keeps_its_menu(cx: &mut TestAppContext) {
    let asked = std::rc::Rc::new(std::cell::RefCell::new(None));
    let log = asked.clone();
    cx.update(|cx| cx.set_global(mlc_ui_state::ContextMenu(std::rc::Rc::new(move |surface, _, _, _| *log.borrow_mut() = Some(surface)))));
    let mut id = None;
    let (Docked { cx, .. }, _) = open(cx, 700., 600., |s| id = Some(s.say(Author::Human, text("Some words"))));
    let at = place(cx, "words").center();
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
    assert!(matches!(asked.take(), Some(mlc_ui_state::Surface::Message(_, m)) if Some(m) == id));
    assert_eq!(copied(cx), "words");
}
