//! Selecting and copying text (docs/ARCHITECTURE.md, "mlc-ui-kit"): simulated mouse and keys, the clipboard of the test
//! platform.

use std::{cell::RefCell, rc::Rc};

use gpui::{AnyElement, App, ListAlignment, ListState, Modifiers, MouseButton, TestAppContext, VisualTestContext, Window, div, list, point, prelude::*, px};
use mlc_ui_kit::{
    CODE_CONTENT_SELECTOR, CODE_COPY_SELECTOR, CODE_VIEWPORT_SELECTOR, CodeBlock, Collapsible, ListScrollExt, Markdown, TextArea,
    select::{self, Piece, Rows, UnitKey, area, probe::*, unit},
    test_scene::{open, redraw, scrolled, wheel},
};
use mlc_ui_theme::{Control, ControlMenu};

const DOC: &str = "# Title\n\nThe **quick** brown `fox`, see [the page](https://example.com/page).\n\nSecond paragraph.\n\n\
                   - one\n- two\n  1. inner\n- [x] done\n\n```rust\nfn main() {\n\tlet x = 1;\n\n\tcall(x);\n}\n```\n\n\
                   | Name | Size |\n|---|---|\n| a | 10 |\n| b | 20 |\n\nThe end.\n";

const DOC_TEXT: &str = "Title\n\nThe quick brown fox, see the page.\n\nSecond paragraph.\n\n\
                        • one\n• two\n  1. inner\n[x] done\n\nfn main() {\n\tlet x = 1;\n\n\tcall(x);\n}\n\n\
                        Name\tSize\na\t10\nb\t20\n\nThe end.";

fn doc<'a>(cx: &'a mut TestAppContext, width: f32, text: &str) -> &'a mut VisualTestContext {
    let text = text.to_owned();
    open(cx, move |_, _| div().w(px(width)).p(px(10.)).child(Markdown::new("md", &text)).into_any_element()).1
}

#[gpui::test]
fn a_drag_selects_and_cmd_c_copies(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    assert_eq!(copied(cx), "", "nothing is selected");
    let (from, to) = (before(cx, "quick"), behind(cx, "brown"));
    drag(cx, from, to);
    assert_eq!(marked(cx), ["quick brown"]);
    assert_eq!(copied(cx), "quick brown");
    // Backwards, and into another paragraph.
    let (from, to) = (behind(cx, "Second"), before(cx, "fox"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "fox, see the page.\n\nSecond");
}

#[gpui::test]
fn a_selection_runs_through_everything_and_copies_what_one_expects(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    let (from, to) = (before(cx, "Title"), behind(cx, "end."));
    drag(cx, from, to);
    assert_eq!(copied(cx), DOC_TEXT);
}

#[gpui::test]
fn a_click_selects_nothing_and_puts_the_selection_away(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    let at = before(cx, "brown");
    clicks(cx, at, 1);
    assert!(marked(cx).is_empty());
    assert_eq!(copied(cx), "");
    // A hand that is not quite still still clicks.
    drag(cx, at, at + point(px(2.), px(1.)));
    assert_eq!(copied(cx), "");
    let to = behind(cx, "Second");
    drag(cx, at, to);
    assert!(!copied(cx).is_empty());
    clicks(cx, at, 1);
    assert_eq!((marked(cx).len(), copied(cx).as_str()), (0, ""));
    // Beside any text too.
    drag(cx, at, to);
    clicks(cx, point(px(700.), px(500.)), 1);
    let far = point(px(300.), px(5.));
    clicks(cx, far, 1);
    assert!(select_is_empty(cx), "a click on the margin");
}

fn select_is_empty(cx: &mut VisualTestContext) -> bool {
    !cx.update(|window, cx| select::has_selection(window, cx))
}

#[gpui::test]
fn two_clicks_take_a_word_three_a_paragraph_and_shift_extends(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    let quick = place(cx, "quick").center();
    clicks(cx, quick, 2);
    assert_eq!(copied(cx), "quick");
    clicks(cx, quick, 3);
    assert_eq!(copied(cx), "The quick brown fox, see the page.");
    // In code a paragraph is a line.
    let call = place(cx, "call").center();
    clicks(cx, call, 3);
    assert_eq!(copied(cx), "\tcall(x);");
    // A double click that drags on selects by words, both ways.
    let brown = place(cx, "brown").center();
    let the = place(cx, "The quick").left() + px(3.);
    cx.simulate_event(gpui::MouseDownEvent { button: MouseButton::Left, position: brown, click_count: 2, ..Default::default() });
    drag_on(cx, brown, point(the, brown.y));
    cx.simulate_mouse_up(point(the, brown.y), MouseButton::Left, Modifiers::none());
    assert_eq!(copied(cx), "The quick brown");
    // Shift moves the end that is not the anchor.
    let (a, b, c) = (before(cx, "quick"), behind(cx, "Second"), behind(cx, "brown"));
    clicks(cx, a, 1);
    cx.simulate_click(b, Modifiers::shift());
    assert_eq!(copied(cx), "quick brown fox, see the page.\n\nSecond");
    cx.simulate_click(c, Modifiers::shift());
    assert_eq!(copied(cx), "quick brown");
}

#[gpui::test]
fn select_all_stays_in_the_thing_clicked(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    press(cx, "a");
    assert_eq!(copied(cx), "", "nothing was clicked yet");
    let at = place(cx, "Second").center();
    clicks(cx, at, 1);
    press(cx, "a");
    assert_eq!(copied(cx), DOC_TEXT);
    let at = place(cx, "call").center();
    clicks(cx, at, 1);
    press(cx, "a");
    assert_eq!(copied(cx), "fn main() {\n\tlet x = 1;\n\n\tcall(x);\n}", "a code block, exactly");
}

#[gpui::test]
fn links_open_on_a_click_and_not_after_a_drag(cx: &mut TestAppContext) {
    let cx = doc(cx, 600., DOC);
    let (from, to) = (before(cx, "the page"), behind(cx, "the page"));
    drag(cx, from, to);
    assert_eq!(cx.opened_url(), None);
    assert_eq!(copied(cx), "the page");
    // Down on the link, up beside it.
    let beside = place(cx, "Second").center();
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(beside, MouseButton::Left, Modifiers::none());
    assert_eq!(cx.opened_url(), None);
    // Right behind the text, where nothing is.
    let end = place(cx, "page.");
    clicks(cx, point(end.right() + px(20.), end.center().y), 1);
    assert_eq!(cx.opened_url(), None);
    clicks(cx, from, 1);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/page"));
}

#[gpui::test]
fn buttons_and_rows_keep_their_click(cx: &mut TestAppContext) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = seen.clone();
    let (_, cx) = open(cx, move |_, _| {
        let (row, fold) = (log.clone(), log.clone());
        let page = div()
            .w(px(500.))
            .child(div().id("row").on_click(move |_, _, _| row.borrow_mut().push("row")).child(Markdown::new("md", "Some words in a row")))
            .child(Collapsible::text("fold", "Details").open(true).on_toggle(move |_, _, _| fold.borrow_mut().push("fold")).child(select::words("w", "inside of it")))
            .child(CodeBlock::new("code", "let a = 1;").lang("rust"));
        area("page", page).into_any_element()
    });
    let (from, to) = (before(cx, "words"), behind(cx, "row"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "words in a row");
    assert!(seen.borrow().is_empty(), "a drag is no click on the row");
    clicks(cx, from, 1);
    assert_eq!(seen.take(), ["row"]);
    // A copy button is no text, and leaves the selection alone.
    drag(cx, from, to);
    let copy = cx.debug_bounds(CODE_COPY_SELECTOR).unwrap().center();
    clicks(cx, copy, 1);
    assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("let a = 1;"));
    assert_eq!(copied(cx), "words in a row");
    let inside = place(cx, "inside");
    clicks(cx, inside.center(), 2);
    assert_eq!(copied(cx), "inside");
    assert!(seen.borrow().is_empty());
    clicks(cx, point(inside.left(), inside.top() - px(20.)), 1);
    assert_eq!(seen.take(), ["fold"]);
}

#[gpui::test]
fn emoji_and_accents_are_never_cut(cx: &mut TestAppContext) {
    let family = "👩\u{200d}👩\u{200d}👧";
    let cx = doc(cx, 600., &format!("ab {family} cafe\u{301}s 日本語 end"));
    let whole = place(cx, family);
    let middle = whole.center();
    // From wherever inside of it: all or nothing.
    for x in 0..=10 {
        let from = point(whole.left() + whole.size.width * (x as f32 / 10.), middle.y);
        let to = behind(cx, "end");
        drag(cx, from, to);
        let text = copied(cx);
        assert!(text == format!("{family} cafe\u{301}s 日本語 end") || text == " cafe\u{301}s 日本語 end", "{text:?}");
    }
    clicks(cx, middle, 2);
    assert_eq!(copied(cx), family);
    let e = place(cx, "e\u{301}");
    let from = before(cx, "caf");
    drag(cx, from, point(e.right() - px(1.), e.center().y));
    assert_eq!(copied(cx), "cafe\u{301}");
    let at = place(cx, "s 日").left() + px(2.);
    clicks(cx, point(at, middle.y), 2);
    assert_eq!(copied(cx), "cafe\u{301}s");
}

#[gpui::test]
fn a_narrow_pane_wraps_and_selects_the_same_words(cx: &mut TestAppContext) {
    let cx = doc(cx, 160., "The quick brown fox jumps over the lazy dog, again and again.\n\n```\nfn a_long_function_name_that_wraps(argument: u32) {}\n```");
    let (from, to) = (before(cx, "quick"), behind(cx, "dog"));
    assert!(to.y > from.y + px(40.), "it wraps");
    drag(cx, from, to);
    assert_eq!(copied(cx), "quick brown fox jumps over the lazy dog");
    let (from, to) = (before(cx, "fn"), behind(cx, "{}"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "fn a_long_function_name_that_wraps(argument: u32) {}");
    // Right of the text means the end of the line one is on, not of the one below.
    let first = place(cx, "quick");
    drag(cx, first.origin + point(px(1.), px(4.)), point(px(158.), first.top() + px(4.)));
    assert!(["quick brown", "quick brown ", "quick"].contains(&copied(cx).as_str()), "{:?}", copied(cx));
}

#[gpui::test]
fn code_is_copied_without_numbers_and_diffs_without_marks(cx: &mut TestAppContext) {
    let (_, cx) = open(cx, |_, _| {
        div()
            .w(px(500.))
            .child(CodeBlock::new("a", "one\n\n\ttwo\nthree").line_numbers(true))
            .child(CodeBlock::new("b", " same\n-old\n+\tnew").diff(true).line_numbers(true))
            .into_any_element()
    });
    let (from, to) = (before(cx, "one"), behind(cx, "three"));
    // Pressed on the line number: the line it stands for.
    drag(cx, point(px(6.), from.y), to);
    assert_eq!(copied(cx), "one\n\n\ttwo\nthree");
    let (from, to) = (before(cx, "same"), behind(cx, "new"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "same\nold\n\tnew");
}

/// Lines that do not wrap are drawn as one text: the same copies come out of it.
#[gpui::test]
fn code_that_does_not_wrap_is_copied_the_same(cx: &mut TestAppContext) {
    let (_, cx) = open(cx, |_, _| {
        div()
            .w(px(500.))
            .child(CodeBlock::new("a", "one\n\n\ttwo\nthree").line_numbers(true).nowrap())
            .child(CodeBlock::new("b", " same\n-old\n+\tnew").diff(true).line_numbers(true).nowrap())
            .into_any_element()
    });
    let (from, to) = (before(cx, "one"), behind(cx, "three"));
    drag(cx, point(px(6.), from.y), to);
    assert_eq!(copied(cx), "one\n\n\ttwo\nthree");
    let (from, to) = (before(cx, "same"), behind(cx, "new"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "same\nold\n\tnew");
}

#[gpui::test]
fn a_right_click_offers_a_copy_of_the_word_or_the_selection(cx: &mut TestAppContext) {
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    cx.update(|cx| {
        cx.set_global(ControlMenu(Rc::new(move |control, _, _, _| {
            log.borrow_mut().push(match control {
                Control::Text => "text",
                Control::Code(..) => "code",
                _ => "other",
            });
        })))
    });
    let cx = doc(cx, 600., DOC);
    let right = |cx: &mut VisualTestContext, at| {
        cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
    };
    let quick = place(cx, "quick").center();
    right(cx, quick);
    assert_eq!((asked.take(), copied(cx).as_str()), (vec!["text"], "quick"));
    let (from, to) = (before(cx, "The quick"), behind(cx, "brown"));
    drag(cx, from, to);
    right(cx, quick);
    assert_eq!((asked.take(), copied(cx).as_str()), (vec!["text"], "The quick brown"), "the selection stays");
    let call = place(cx, "call").center();
    right(cx, call);
    assert_eq!((asked.take(), copied(cx).as_str()), (vec!["code"], "call"), "a code block keeps its own menu");
}

#[gpui::test]
fn an_input_is_not_disturbed(cx: &mut TestAppContext) {
    cx.update(mlc_ui_kit::init);
    let input = cx.new(TextArea::multi_line);
    let field = input.clone();
    let (_, cx) = open(cx, move |_, _| {
        div().w(px(500.)).child(Markdown::new("md", "Some words to read")).child(div().h(px(100.)).child(field.clone())).into_any_element()
    });
    cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    let words = place(cx, "words").center();
    clicks(cx, words, 2);
    // The input keeps the focus and what is typed, and cmd-C means what was selected last.
    assert_eq!(copied(cx), "words");
    cx.simulate_input("hello");
    assert_eq!(input.read_with(cx, |input, _| input.text().to_owned()), "hello");
    assert!(marked(cx).is_empty(), "typing puts the selection away");
    press(cx, "a");
    assert_eq!(copied(cx), "hello");
    clicks(cx, words, 2);
    assert_eq!(copied(cx), "words");
    clicks(cx, words, 1);
    press(cx, "a");
    assert_eq!(copied(cx), "Some words to read");
    press(cx, "x");
    assert_eq!(input.read_with(cx, |input, _| input.text().to_owned()), "", "the input still had its own");
}

// ── a virtualized, growing list ──────────────────────────────────────────────

struct Messages(Rc<RefCell<Vec<(u128, String)>>>);

fn message(ix: usize, text: &str) -> AnyElement {
    div().w_full().p(px(10.)).child(Markdown::new(("m", ix), text)).into_any_element()
}

impl Rows for Messages {
    fn key(&self, ix: usize, _: &App) -> Option<UnitKey> {
        self.0.borrow().get(ix).map(|(id, _)| UnitKey(*id, 0))
    }
    fn position(&self, key: UnitKey, _: &App) -> Option<usize> {
        self.0.borrow().iter().position(|(id, _)| *id == key.0)
    }
    fn whole(&self, ix: usize, _: &App) -> std::ops::Range<usize> {
        ix..ix + 1
    }
    fn gap(&self) -> &'static str {
        "\n\n"
    }
    fn texts(&self, _: usize, _: &App) -> Option<Vec<Piece>> {
        None
    }
    fn build(&self, ix: usize, _: &mut Window, _: &mut App) -> AnyElement {
        message(ix, &self.0.borrow()[ix].1)
    }
}

type Texts = Rc<RefCell<Vec<(u128, String)>>>;

fn transcript(cx: &mut TestAppContext, count: usize) -> (gpui::Entity<mlc_ui_kit::test_scene::Scene>, Texts, ListState, &mut VisualTestContext) {
    let texts: Texts = Rc::new(RefCell::new((0..count).map(|i| (i as u128 + 100, format!("message {i} here"))).collect()));
    let state = ListState::new(count, ListAlignment::Top, px(100.));
    let (rows, st) = (texts.clone(), state.clone());
    let (scene, cx) = open(cx, move |_, _| {
        let (drawn, scroll) = (rows.clone(), st.clone());
        let body = list(st.clone(), move |ix, _, _| unit(UnitKey(drawn.borrow()[ix].0, 0), ix, message(ix, &drawn.borrow()[ix].1)).into_any_element())
            .guard_scroll(&st, "transcript")
            .size_full();
        div()
            .w(px(400.))
            .h(px(300.))
            .child(area("area", body).rows(Messages(rows.clone())).on_edge(move |by, _, _| select::scroll_list(&scroll, by.y)))
            .into_any_element()
    });
    (scene, texts, state, cx)
}

#[gpui::test]
fn a_selection_survives_rows_that_leave_the_screen(cx: &mut TestAppContext) {
    let (_, _, _, cx) = transcript(cx, 60);
    let from = before(cx, "message 1 here");
    clicks(cx, from, 1);
    for _ in 0..20 {
        cx.simulate_event(wheel(100., 100., -60.));
    }
    assert!(try_place(cx, "message 1 here").is_none() && try_place(cx, "message 20 ").is_none(), "far away");
    let last = (21..60).rev().find(|i| try_place(cx, &format!("message {i} here")).is_some()).unwrap();
    let to = behind(cx, &format!("message {last}"));
    cx.simulate_click(to, Modifiers::shift());
    let expected: Vec<String> = (1..=last).map(|i| if i == last { format!("message {i}") } else { format!("message {i} here") }).collect();
    assert_eq!(copied(cx), expected.join("\n\n"), "the rows in between are not on screen");
    // Neither is any of it now.
    for _ in 0..40 {
        cx.simulate_event(wheel(100., 100., 60.));
    }
    assert_eq!(marked(cx)[0], "message 1 here");
}

#[gpui::test]
fn a_drag_past_the_edge_scrolls_along(cx: &mut TestAppContext) {
    let (_, _, state, cx) = transcript(cx, 60);
    let from = before(cx, "message 1 here");
    let below = point(px(200.), px(330.));
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    drag_on(cx, from, below);
    let at = |s: &ListState| -f32::from(s.scroll_px_offset_for_scrollbar().y);
    let first = at(&state);
    for _ in 0..30 {
        cx.executor().advance_clock(std::time::Duration::from_millis(16));
        cx.run_until_parked();
    }
    assert!(at(&state) > first + 200., "it goes on while the pointer rests: {first} -> {}", at(&state));
    let last = marked(cx).last().cloned().unwrap();
    assert!(!last.contains("message 9 "), "the end follows: {last}");
    cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
    let rest = at(&state);
    cx.executor().advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(at(&state), rest, "and ends with the button");
    let text = copied(cx);
    assert!(text.starts_with("message 1 here\n\nmessage 2 here\n\n"), "{text}");
    assert!(text.ends_with(&last), "{text} / {last}");
}

fn code_scrolls_along(cx: &mut TestAppContext, sideways: bool) {
    let code: String = (0..60).map(|i| format!("line {i} {}\n", "x".repeat(80))).collect();
    let (_, cx) = open(cx, move |_, _| {
        let block = CodeBlock::new("c", code.clone());
        div().w(px(300.)).child(if sideways { block.nowrap() } else { block.max_height(px(150.)) }).into_any_element()
    });
    let from = before(cx, "line 0");
    let view = cx.debug_bounds(CODE_VIEWPORT_SELECTOR).unwrap();
    let out = point(view.right() + px(20.), view.bottom() + px(20.));
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    drag_on(cx, from, out);
    for _ in 0..20 {
        cx.executor().advance_clock(std::time::Duration::from_millis(16));
        cx.run_until_parked();
    }
    let (x, y) = scrolled(cx, CODE_VIEWPORT_SELECTOR, CODE_CONTENT_SELECTOR);
    assert!(if sideways { x < -50. && y == 0. } else { y < -50. && x == 0. }, "{x}, {y}");
    cx.simulate_mouse_up(out, MouseButton::Left, Modifiers::none());
    let text = copied(cx);
    assert!(text.starts_with("line 0 xxx") && (sideways || text.lines().count() > 3), "{text}");
}

#[gpui::test]
fn code_that_scrolls_down_scrolls_along(cx: &mut TestAppContext) {
    code_scrolls_along(cx, false);
}

#[gpui::test]
fn code_that_scrolls_sideways_scrolls_along(cx: &mut TestAppContext) {
    code_scrolls_along(cx, true);
}

#[gpui::test]
fn text_that_streams_in_leaves_the_selection_on_its_words(cx: &mut TestAppContext) {
    let (scene, texts, state, cx) = transcript(cx, 3);
    texts.borrow_mut()[2].1 = "It says [here](htt".into();
    state.splice(2..3, 1);
    redraw(cx, &scene);
    let (from, to) = (before(cx, "here"), behind(cx, "says"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "message 0 here\n\nmessage 1 here\n\nIt says".split_once(' ').unwrap().1.split_once(' ').unwrap().1);
    for text in ["It says [here](https://a.b)", "It says [here](https://a.b) and\n\nmore", "It says [here](https://a.b) and\n\nmore and more"] {
        texts.borrow_mut()[2].1 = text.into();
        state.splice(2..3, 1);
        redraw(cx, &scene);
        assert_eq!(copied(cx), "here\n\nmessage 1 here\n\nIt says");
    }
    // Markup in front of the selection closes: the words are the same, their places are not.
    let show = |cx: &mut VisualTestContext, text: &str| {
        texts.borrow_mut()[2].1 = text.into();
        state.splice(2..3, 1);
        redraw(cx, &scene);
    };
    show(cx, "It is **bold wo");
    let at = place(cx, "bold").center();
    clicks(cx, at, 2);
    assert_eq!(copied(cx), "bold");
    show(cx, "It is **bold words**, yes");
    assert_eq!(copied(cx), "bold");
    let (from, to) = (behind(cx, "It is"), before(cx, "message 1"));
    drag(cx, from, to);
    assert_eq!(copied(cx), "message 1 here\n\nIt is");
    // Rows in front of it move it, a row that is gone ends it.
    texts.borrow_mut().insert(0, (7, "new".into()));
    state.splice(0..0, 1);
    redraw(cx, &scene);
    assert_eq!(copied(cx), "message 1 here\n\nIt is");
    texts.borrow_mut().remove(3);
    state.splice(3..4, 0);
    redraw(cx, &scene);
    assert_eq!(copied(cx), "");
}
