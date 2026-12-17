//! Headless GPUI tests: key bindings → actions → TextInput behavior, and
//! smoke-rendering every component (catches runtime panics in render code).

use gpui::{Context, Entity, IntoElement, Render, TestAppContext, Window, div, prelude::*, px};
use mlc_ui_kit::*;

struct Harness {
    input: Entity<TextInput>,
    events: Vec<InputEvent>,
}

impl Render for Harness {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.input.clone())
    }
}

fn setup(cx: &mut TestAppContext, multiline: bool) -> (Entity<Harness>, &mut gpui::VisualTestContext) {
    cx.update(mlc_ui_kit::init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        let input = cx.new(|cx| {
            if multiline { TextInput::multi_line(cx).placeholder("compose") } else { TextInput::single_line(cx) }
        });
        cx.subscribe(&input, |this: &mut Harness, _, ev: &InputEvent, _| this.events.push(ev.clone())).detach();
        input.update(cx, |i, cx| i.focus(window, cx));
        Harness { input, events: Vec::new() }
    });
    cx.run_until_parked();
    (view, cx)
}

fn text(view: &Entity<Harness>, cx: &mut gpui::VisualTestContext) -> String {
    view.read_with(cx, |h, cx| h.input.read(cx).text().to_string())
}

fn submits(view: &Entity<Harness>, cx: &mut gpui::VisualTestContext) -> Vec<String> {
    view.read_with(cx, |h, _| {
        h.events
            .iter()
            .filter_map(|e| match e {
                InputEvent::Submit(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    })
}

#[gpui::test]
fn composer_enter_submits_shift_enter_newlines(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx, true);
    cx.simulate_input("hello");
    assert_eq!(text(&view, cx), "hello");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("world");
    assert_eq!(text(&view, cx), "hello\nworld");
    cx.simulate_keystrokes("up");
    cx.simulate_input("X");
    assert_eq!(text(&view, cx), "helloX\nworld");
    cx.simulate_keystrokes("enter");
    assert_eq!(submits(&view, cx), vec!["helloX\nworld".to_string()]);
    // Not cleared by default.
    assert_eq!(text(&view, cx), "helloX\nworld");
    view.update(cx, |h, cx| h.input.update(cx, |i, cx| i.clear(cx)));
    assert_eq!(text(&view, cx), "");
}

#[gpui::test]
fn editing_shortcuts(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx, false);
    cx.simulate_input("foo bar");
    cx.simulate_keystrokes("left left backspace");
    assert_eq!(text(&view, cx), "foo ar");
    cx.simulate_keystrokes("alt-backspace");
    assert_eq!(text(&view, cx), "ar");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&view, cx), "foo ar");
    cx.simulate_keystrokes("cmd-a backspace");
    assert_eq!(text(&view, cx), "");
    cx.simulate_input("abc");
    cx.simulate_keystrokes("cmd-a cmd-c right");
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(text(&view, cx), "abcabc");
    cx.simulate_keystrokes("cmd-a cmd-x");
    assert_eq!(text(&view, cx), "");
    cx.simulate_keystrokes("cmd-v");
    assert_eq!(text(&view, cx), "abcabc");
    cx.simulate_keystrokes("home");
    cx.simulate_input(">");
    assert_eq!(text(&view, cx), ">abcabc");
    cx.simulate_keystrokes("enter");
    assert_eq!(submits(&view, cx), vec![">abcabc".to_string()]);
}

#[gpui::test]
fn single_line_ignores_shift_enter_and_changed_events_fire(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx, false);
    cx.simulate_input("a");
    cx.simulate_keystrokes("shift-enter");
    assert_eq!(text(&view, cx), "a");
    let changed = view.read_with(cx, |h, _| h.events.iter().filter(|e| **e == InputEvent::Changed).count());
    assert!(changed >= 1);
}

// ── smoke render ─────────────────────────────────────────────────────────────

struct Showcase {
    input: Entity<TextInput>,
    select: Entity<Select>,
    modal: bool,
}

impl Render for Showcase {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let md = "# T\n\npara *it* **b** `c` [l](https://x)\n\n- a\n- [x] b\n  1. c\n\n> q\n\n```rs\nfn x() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n";
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(self.input.clone())
            .child(self.select.clone())
            .child(Button::primary("b", "Go").icon("+").tooltip("tip"))
            .child(IconButton::new("i", "✕"))
            .child(Chip::new("chip").on_click(|_, _, _| {}))
            .child(Badge::count(7))
            .child(Avatar::new("claude code").status(Some(DotStatus::Busy)))
            .child(StatusDot::new(DotStatus::Waiting).pulse(true))
            .child(Spinner::new("s").label("busy"))
            .child(Kbd::new("⌘K"))
            .child(Divider::horizontal())
            .child(HighlightedLabel::new("general", vec![0, 1, 2]))
            .child(SectionHeader::new("rooms").end_slot(Label::faint("x")))
            .child(ListRow::new("r", "row").icon("#").detail("d").selected(true).end(Badge::count(1)))
            .child(Collapsible::text("c1", "closed").child("hidden"))
            .child(Collapsible::text("c2", "open").default_open(true).bordered(true).child("shown"))
            .child(Tabs::new("t").tab("A").item(TabItem::new("B").badge("2").closable(true)).selected(1))
            .child(Tabs::new("t2").variant(TabsVariant::Segmented).tab("x").tab("y"))
            .child(CodeBlock::new("cb", "+a\n-b\n c").diff(true).line_numbers(true))
            .child(CodeBlock::new("cb2", "\tlet x = 1;").lang("rust").nowrap().max_height(px(100.)))
            .child(Markdown::new("md", md))
            .child(Field::new("f").hint("h").child(Checkbox::new("ck", true).label("c")))
            .child(Switch::new("sw", false))
            .child(Menu::new("m").header("h").item("a", |_, _, _| {}).separator().danger_item("d", |_, _, _| {}))
            .when(self.modal, |d| d.child(Modal::new("modal").title("T").description("d").child("body").footer("f")))
    }
}

#[gpui::test]
fn smoke_render_all_components(cx: &mut TestAppContext) {
    cx.update(mlc_ui_kit::init);
    let (view, cx) = cx.add_window_view(|_, cx| Showcase {
        input: cx.new(|cx| TextInput::single_line(cx).with_text("hello").masked(true)),
        select: cx.new(|cx| Select::new(vec![SelectOption::simple("a"), SelectOption::simple("b")], cx)),
        modal: false,
    });
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        v.modal = true;
        v.select.update(cx, |s, cx| s.set_selected_value("b", cx));
        cx.notify();
    });
    cx.run_until_parked();
    let sel = view.read_with(cx, |v, cx| v.select.read(cx).selected_value());
    assert_eq!(sel.as_deref(), Some("b"));
}
