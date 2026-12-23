//! Headless GPUI tests: key bindings → actions → TextInput behavior, and
//! smoke-rendering every component (catches runtime panics in render code).

use std::{cell::RefCell, rc::Rc};

use gpui::{
    Bounds, Context, Entity, IntoElement, Modifiers, Pixels, Point, Render, TestAppContext, UniformListScrollHandle, VisualTestContext,
    Window, div, point, prelude::*, px, size, uniform_list,
};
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
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "alt-backspace" } else { "ctrl-backspace" });
    assert_eq!(text(&view, cx), "ar");
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&view, cx), "foo ar");
    cx.simulate_keystrokes("secondary-a backspace");
    assert_eq!(text(&view, cx), "");
    cx.simulate_input("abc");
    cx.simulate_keystrokes("secondary-a secondary-c right");
    cx.simulate_keystrokes("secondary-v");
    assert_eq!(text(&view, cx), "abcabc");
    cx.simulate_keystrokes("secondary-a secondary-x");
    assert_eq!(text(&view, cx), "");
    cx.simulate_keystrokes("secondary-v");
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
    field: Entity<TextInput>,
    field_select: Entity<Select>,
    list: UniformListScrollHandle,
    modal: bool,
}

impl Render for Showcase {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            // Highlighted line-number mode, embedded sections, header controls.
            .child(CodeBlock::new("cb3", "fn a() {\n\t/* x\n  y */\n}").syntax("rust").line_numbers(true).nowrap())
            .child(CodeBlock::new("cb4", "out").lang("Output").embedded().header_end(Label::faint("x")))
            .child(CodeBlock::new("cb5", "@@ -1 +1 @@\n-a\n+b").diff(true).lang("src/a.rs").copy_text("patch"))
            .child(Markdown::new("md2", "```diff:src/a.rs\n@@ -1 +1 @@\n-a\n+b\n```\n\n```rust\nfn a() {\n\tlet x = 1;\n}\n// e\n```\n"))
            .child(ListRow::navigation("nav", "Navigate").icon(icons::FOLDER))
            .child(Collapsible::text("c3", "embedded").embedded().accessible_name("Embedded").default_open(true).child("x"))
            .child(Tabs::new("t3").label("Views").tab("a").tab("b"))
            .child(Switch::new("sw2", true).aria_label("Toggle"))
            .child(Field::new("opt").optional().child(self.field.clone()))
            .child(self.field_select.clone())
            .child(
                panel::body(cx)
                    .child(panel::context("Scope", cx).child(IconButton::new("pc", icons::MORE)))
                    .child(panel::search(&self.input, window, cx)),
            )
            .child(
                div().h(px(60.)).child(
                    uniform_list("ul", 50, |range, _, _| range.map(|i| div().h(px(20.)).child(format!("row {i}"))).collect())
                        .track_scroll(&self.list)
                        .with_decoration(ListScrollbar::new(cx.entity_id(), &self.list))
                        .h(px(60.)),
                ),
            )
            .when(self.modal, |d| {
                d.child(
                    Modal::new("modal")
                        .title("T")
                        .description("d")
                        .icon(icons::TRASH)
                        .destructive()
                        .error(Some("e"))
                        .child("body")
                        .child("second field")
                        .footer("f"),
                )
            })
    }
}

#[gpui::test]
fn smoke_render_all_components(cx: &mut TestAppContext) {
    cx.update(mlc_ui_kit::init);
    let (view, cx) = cx.add_window_view(|_, cx| Showcase {
        input: cx.new(|cx| TextInput::single_line(cx).with_text("hello").masked(true)),
        select: cx.new(|cx| Select::new(vec![SelectOption::simple("a"), SelectOption::simple("b")], cx)),
        field: cx.new(|cx| TextInput::single_line(cx).field("Name").placeholder("e.g. atlas")),
        field_select: cx.new(|cx| Select::new(vec![SelectOption::simple("x")], cx).field("Kind")),
        list: UniformListScrollHandle::new(),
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

// ── code blocks: copy, menu, highlighting in line-number mode ───────────────

/// A markdown document drawn in a window.
struct Doc(&'static str);

impl Render for Doc {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().p(px(20.)).child(Markdown::new("doc", self.0))
    }
}

fn open_doc<'a>(cx: &'a mut TestAppContext, source: &'static str) -> &'a mut VisualTestContext {
    cx.update(mlc_ui_kit::init);
    let (_view, vcx) = cx.add_window_view(|_, _| Doc(source));
    vcx.simulate_resize(size(px(900.), px(900.)));
    vcx.run_until_parked();
    vcx
}

fn center(b: Bounds<Pixels>) -> Point<Pixels> {
    point(b.origin.x + b.size.width / 2., b.origin.y + b.size.height / 2.)
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn copy_bounds(cx: &mut VisualTestContext) -> Bounds<Pixels> {
    redraw(cx);
    cx.debug_bounds(CODE_COPY_SELECTOR).expect("the code block's copy button is drawn")
}

fn click_copy(cx: &mut VisualTestContext) -> Option<String> {
    let b = copy_bounds(cx);
    cx.simulate_mouse_move(center(b), None, Modifiers::none());
    cx.simulate_click(center(b), Modifiers::none());
    cx.run_until_parked();
    cx.read_from_clipboard().and_then(|c| c.text())
}

/// Every control menu request, in order.
fn record_menus(cx: &mut VisualTestContext) -> Rc<RefCell<Vec<mlc_ui_theme::Control>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = seen.clone();
    cx.update(|_, cx| cx.set_global(mlc_ui_theme::ControlMenu(Rc::new(move |which, _, _, _| log.borrow_mut().push(which)))));
    seen
}

const NUMBERED: &str = "Here:\n\n```rust\nfn main() {\n\tlet x = 1;   \n\tprintln!(\"{x}\");\n}\n// end\n```\n";
const NUMBERED_CODE: &str = "fn main() {\n\tlet x = 1;   \n\tprintln!(\"{x}\");\n}\n// end";

/// A 5-line fence draws with line numbers; its copy button and its menu still
/// copy the code as written (tabs and trailing spaces kept).
#[gpui::test]
fn numbered_fence_copies_the_code_as_written(cx: &mut TestAppContext) {
    let vcx = open_doc(cx, NUMBERED);
    assert_eq!(click_copy(vcx).as_deref(), Some(NUMBERED_CODE));

    let menus = record_menus(vcx);
    let b = copy_bounds(vcx);
    // Right-click the code body, below the header.
    let body = point(b.origin.x - px(200.), b.origin.y + px(60.));
    vcx.simulate_mouse_move(body, None, Modifiers::none());
    vcx.simulate_event(gpui::MouseDownEvent { button: gpui::MouseButton::Right, position: body, modifiers: Modifiers::none(), click_count: 1, first_mouse: false });
    vcx.simulate_event(gpui::MouseUpEvent { button: gpui::MouseButton::Right, position: body, modifiers: Modifiers::none(), click_count: 1 });
    let seen = menus.borrow();
    assert!(
        matches!(seen.as_slice(), [mlc_ui_theme::Control::Code(text, false)] if text.as_ref() == NUMBERED_CODE),
        "one code menu over the text as written"
    );
}

/// `diff:path` fences render as diffs; copying gives the raw patch.
#[gpui::test]
fn diff_fence_renders_and_copies_the_patch(cx: &mut TestAppContext) {
    let vcx = open_doc(cx, "```diff:src/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n```\n");
    assert_eq!(click_copy(vcx).as_deref(), Some("@@ -1,2 +1,2 @@\n-old\n+new\n same"));
}
