//! Diff and symbol inspectors against the seeded MockSource, wrapped to stage
//! what the mock does not produce on its own (a released change, a file
//! outline) and to count requests. No agent turns, no network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{Bounds, Entity, IntoElement as _, Modifiers, MouseButton, Pixels, Point, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::*;
use mlc_ui_chat::{DiffWidget, SymbolSearchWidget};
use mlc_ui_state::{AppStore, BoxFuture, ContextMenu, DataSource, MockOptions, MockSource, SourceEvent, Surface};
use mlc_ui_workspace::{Widget, WidgetRegistry};
use serde_json::{Value, json};

/// Same fixed home as tests/widgets.rs (the mock source never writes there).
fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

/// MockSource with staged answers: `Diff` is "released" when `released`,
/// `Outline` answers `outline`, and `SearchSymbols` calls are counted.
struct Staged {
    inner: MockSource,
    released: bool,
    outline: Vec<SymbolHit>,
    searches: AtomicUsize,
    outlines: AtomicUsize,
}

impl DataSource for Staged {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        match &request {
            Request::Diff { .. } if self.released => return Box::pin(async { Err("NotFound: changeset released".to_string()) }),
            Request::Outline { .. } => {
                self.outlines.fetch_add(1, Ordering::SeqCst);
                let outline = self.outline.clone();
                return Box::pin(async move { Ok(Response::Symbols(outline)) });
            }
            Request::SearchSymbols { .. } => {
                self.searches.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        self.inner.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.inner.events() }
    fn connection_state(&self) -> mlc_ui_state::ConnectionState { self.inner.connection_state() }
    fn name(&self) -> &'static str { "staged" }
}

fn setup(cx: &mut TestAppContext, released: bool, outline: Vec<SymbolHit>) -> (Entity<AppStore>, Arc<Staged>) {
    set_test_home();
    let inner = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let src = Arc::new(Staged { inner, released, outline, searches: AtomicUsize::new(0), outlines: AtomicUsize::new(0) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(src.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| !s.categories.is_empty() && !s.agents.is_empty()) {
            return (store, src);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store did not load");
}

fn wait<V: 'static>(vcx: &mut VisualTestContext, view: &Entity<V>, mut done: impl FnMut(&V, &gpui::App) -> bool) {
    for _ in 0..300 {
        vcx.run_until_parked();
        if view.read_with(vcx, |v, cx| done(v, cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn draw<V: 'static + gpui::Render>(cx: &mut VisualTestContext, view: &Entity<V>) {
    let view = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(640.), px(520.)), move |_, _| gpui::AnyView::from(view).into_any_element());
}

fn hit(name: &str, kind: SymbolKind, path: &str, line: u32, signature: &str) -> SymbolHit {
    SymbolHit { name: name.into(), kind, path: path.into(), line, signature: signature.into(), scope: None, score: 0 }
}

#[gpui::test]
fn inspector_kinds_declare_dock_traits_and_icons(cx: &mut TestAppContext) {
    let _ = setup(cx, false, Vec::new());
    cx.update(|cx| {
        let registry = cx.global::<WidgetRegistry>();
        for (kind, min, icon) in [("diff", (336., 248.), mlc_ui_kit::icons::DIFF), ("symbols", (280., 212.), mlc_ui_kit::icons::SYMBOL)] {
            let traits = registry.traits(kind);
            assert_eq!(traits.min_size, Some(min), "{kind}");
            assert!(traits.tool, "{kind} is a tool");
            assert!(!traits.keywords.is_empty(), "{kind} has launcher keywords");
            assert_eq!(registry.icon(kind).as_deref(), Some(icon), "{kind}");
        }
    });
}

/// A change released by storage upkeep shows a notice, not an error banner.
#[gpui::test]
fn released_changes_show_as_unavailable(cx: &mut TestAppContext) {
    let (store, _) = setup(cx, true, Vec::new());
    let (diff, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(Value::Null, window, cx));
    wait(vcx, &diff, |d, _| d.is_unavailable());
    diff.read_with(vcx, |d, _| {
        assert!(d.diff_rows().is_empty());
        assert_eq!(d.selected_changeset(), d.log().first().map(|c| c.id));
    });
    assert_eq!(store.read_with(vcx, |s, _| s.last_error.clone()), None, "a released change is not an error");
    draw(vcx, &diff);
}

#[gpui::test]
fn diff_state_round_trips_branch_commit_and_changes_only(cx: &mut TestAppContext) {
    let _ = setup(cx, false, Vec::new());
    let (diff, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(Value::Null, window, cx));
    wait(vcx, &diff, |d, _| !d.diff_rows().is_empty() && d.log().len() > 1);
    // The newest commit with defaults saves nothing.
    assert_eq!(diff.read_with(vcx, |d, cx| d.save_state(cx)), Value::Null);
    let second = diff.read_with(vcx, |d, _| d.log()[1].id);
    diff.update(vcx, |d, cx| {
        d.set_changes_only(true, cx);
        d.select(second, cx);
    });
    wait(vcx, &diff, |d, _| d.selected_changeset() == Some(second) && !d.diff_rows().is_empty());
    let state = diff.read_with(vcx, |d, cx| d.save_state(cx));
    assert_eq!(state["changeset"], json!(second.to_string()));
    assert_eq!(state["changes_only"], json!(true));
    draw(vcx, &diff);

    let (restored, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(state.clone(), window, cx));
    wait(vcx, &restored, |d, _| d.selected_changeset() == Some(second) && !d.diff_rows().is_empty());
    restored.read_with(vcx, |d, cx| {
        assert!(d.changes_only());
        assert_eq!(d.save_state(cx), state);
    });
}

/// An empty query asks the index nothing and shows a hint.
#[gpui::test]
fn empty_symbol_queries_send_nothing(cx: &mut TestAppContext) {
    let (_, src) = setup(cx, false, Vec::new());
    let (sym, vcx) = cx.add_window_view(|window, cx| SymbolSearchWidget::new(Value::Null, window, cx));
    vcx.run_until_parked();
    assert_eq!(src.searches.load(Ordering::SeqCst), 0);
    draw(vcx, &sym);
    sym.update(vcx, |s, cx| s.set_query("parse", cx));
    wait(vcx, &sym, |s, _| !s.results().is_empty());
    assert_eq!(src.searches.load(Ordering::SeqCst), 1);
    sym.update(vcx, |s, cx| s.set_query("  ", cx));
    vcx.run_until_parked();
    sym.read_with(vcx, |s, _| {
        assert!(s.results().is_empty() && s.visible().is_empty());
    });
    assert_eq!(src.searches.load(Ordering::SeqCst), 1);
    draw(vcx, &sym);
}

/// Keeping a file lists its outline (filtered by the query), and an empty
/// query then lists the whole file.
#[gpui::test]
fn kept_files_list_their_outline(cx: &mut TestAppContext) {
    let path = "crates/mlc-policy/src/parse.rs";
    let outline = vec![
        hit("parse", SymbolKind::Function, path, 12, "pub fn parse(command: &str) -> Result<Vec<SimpleCommand>>"),
        hit("SimpleCommand", SymbolKind::Struct, path, 3, "pub struct SimpleCommand {"),
        hit("parse_word", SymbolKind::Function, path, 40, "fn parse_word(raw: &str) -> Word"),
    ];
    let (_, src) = setup(cx, false, outline);
    let (sym, vcx) = cx.add_window_view(|window, cx| {
        SymbolSearchWidget::new(json!({ "query": "parse", "filter": "fn", "order": "name" }), window, cx)
    });
    // The saved query is searched on open.
    wait(vcx, &sym, |s, _| !s.results().is_empty());
    sym.update(vcx, |s, cx| s.set_file(Some(path.to_owned()), cx));
    wait(vcx, &sym, |s, _| s.visible().len() == 2);
    sym.read_with(vcx, |s, cx| {
        assert_eq!(s.file(), Some(path));
        let names: Vec<_> = s.visible().iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["parse", "parse_word"], "outline symbols, kind filter and name order applied");
        let state = s.save_state(cx);
        assert_eq!((state["filter"].as_str(), state["order"].as_str()), (Some("fn"), Some("name")));
    });
    assert_eq!(src.outlines.load(Ordering::SeqCst), 1);
    draw(vcx, &sym);

    sym.update(vcx, |s, cx| s.set_query("", cx));
    vcx.run_until_parked();
    sym.read_with(vcx, |s, _| assert_eq!(s.visible().len(), 2, "the whole file's functions"));
    draw(vcx, &sym);

    sym.update(vcx, |s, cx| s.set_file(None, cx));
    vcx.run_until_parked();
    sym.read_with(vcx, |s, _| assert!(s.visible().is_empty(), "no query, no kept file: nothing listed"));
    assert_eq!(src.searches.load(Ordering::SeqCst), 1, "the empty query sent nothing");
}

/// Without an outline, a kept file narrows the search hits to that file.
#[gpui::test]
fn kept_files_fall_back_to_hits_without_an_outline(cx: &mut TestAppContext) {
    let _ = setup(cx, false, Vec::new());
    let (sym, vcx) = cx.add_window_view(|window, cx| SymbolSearchWidget::new(Value::Null, window, cx));
    sym.update(vcx, |s, cx| s.set_query("c", cx));
    wait(vcx, &sym, |s, _| s.results().iter().map(|h| &h.path).collect::<std::collections::HashSet<_>>().len() > 1);
    let path = sym.read_with(vcx, |s, _| s.results()[0].path.clone());
    sym.update(vcx, |s, cx| s.set_file(Some(path.clone()), cx));
    vcx.run_until_parked();
    sym.read_with(vcx, |s, _| {
        assert!(!s.visible().is_empty());
        assert!(s.visible().iter().all(|h| h.path == path));
    });
    draw(vcx, &sym);
}

/// The diff inspector's keys: ⌘F opens the history search, typing filters
/// and selects, Escape clears the query then closes the history, Up/Down
/// step through commits and Enter reopens the history.
#[gpui::test]
fn diff_history_keys_search_step_and_close(cx: &mut TestAppContext) {
    let _ = setup(cx, false, Vec::new());
    let (diff, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(Value::Null, window, cx));
    vcx.simulate_resize(size(px(640.), px(520.)));
    wait(vcx, &diff, |d, _| !d.diff_rows().is_empty() && d.log().len() > 2);
    let log: Vec<_> = diff.read_with(vcx, |d, _| d.log().iter().map(|c| (c.id, c.message.clone())).collect());
    let index = |vcx: &mut VisualTestContext| diff.read_with(vcx, |d, _| log.iter().position(|(id, _)| Some(*id) == d.selected_changeset()));
    assert_eq!(index(vcx), Some(0), "the newest commit is shown first");

    // A click on a file (the first is under the commit's row) gives the inspector the keys; one on code only selects.
    let commit = vcx.debug_bounds("diff-current").expect("the selected commit");
    vcx.simulate_click(point(px(320.), commit.bottom() + px(20.)), Modifiers::default());
    vcx.simulate_keystrokes("secondary-f");
    assert!(diff.read_with(vcx, |d, _| d.history_open()));
    vcx.simulate_input("--json");
    let json = log.iter().position(|(_, m)| m.contains("--json")).unwrap();
    wait(vcx, &diff, |d, _| d.selected_changeset() == Some(log[json].0) && !d.diff_rows().is_empty());

    vcx.simulate_keystrokes("escape");
    assert!(diff.read_with(vcx, |d, _| d.history_open()), "the first Escape clears the query");
    vcx.simulate_keystrokes("escape");
    assert!(!diff.read_with(vcx, |d, _| d.history_open()), "the second closes the history");
    assert_eq!(index(vcx), Some(json), "the selection survives");

    // Up/Down step through every commit again, Enter reopens the history.
    let target = if json + 1 < log.len() { (json + 1, "down") } else { (json - 1, "up") };
    vcx.simulate_keystrokes(target.1);
    assert_eq!(index(vcx), Some(target.0));
    wait(vcx, &diff, |d, _| !d.diff_rows().is_empty() || d.is_unavailable());
    vcx.simulate_keystrokes("pageup");
    assert_eq!(index(vcx), Some(0), "PageUp stops at the newest commit");
    vcx.simulate_keystrokes("enter");
    assert!(diff.read_with(vcx, |d, _| d.history_open()));
    vcx.simulate_keystrokes("escape");
    assert!(!diff.read_with(vcx, |d, _| d.history_open()), "an empty query: Escape closes at once");
}

/// The symbol inspector's keys: Up/Down/PageDown move the highlight, Enter
/// toggles details (or opens the first hit once it arrives), and Escape
/// closes details, then clears the query, then shows every file again.
#[gpui::test]
fn symbol_keys_navigate_open_details_and_escape_in_order(cx: &mut TestAppContext) {
    let (_, src) = setup(cx, false, Vec::new());
    let (sym, vcx) = cx.add_window_view(|window, cx| SymbolSearchWidget::new(Value::Null, window, cx));
    vcx.simulate_resize(size(px(640.), px(520.)));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let fh = gpui::Focusable::focus_handle(sym.read(cx), cx);
        window.focus(&fh, cx)
    });

    // Typing waits for the debounce, then searches once.
    vcx.simulate_input("c");
    assert_eq!(src.searches.load(Ordering::SeqCst), 0, "debounced");
    vcx.executor().advance_clock(Duration::from_millis(200));
    wait(vcx, &sym, |s, _| s.visible().len() > 3);
    assert_eq!(src.searches.load(Ordering::SeqCst), 1);
    let rows: Vec<_> = sym.read_with(vcx, |s, _| s.visible().into_iter().cloned().collect());
    let selected = |vcx: &mut VisualTestContext| sym.read_with(vcx, |s, _| s.selected_hit().cloned());
    assert_eq!(selected(vcx).as_ref(), Some(&rows[0]));
    vcx.simulate_keystrokes("down");
    assert_eq!(selected(vcx).as_ref(), Some(&rows[1]));
    vcx.simulate_keystrokes("up up");
    assert_eq!(selected(vcx).as_ref(), Some(&rows[0]), "Up stops at the first row");
    vcx.simulate_keystrokes("pagedown");
    assert_eq!(selected(vcx).as_ref(), Some(&rows[6.min(rows.len() - 1)]));

    // Enter toggles details; Escape closes them first.
    vcx.simulate_keystrokes("enter");
    assert!(sym.read_with(vcx, |s, _| s.details_open()));
    vcx.simulate_keystrokes("enter");
    assert!(!sym.read_with(vcx, |s, _| s.details_open()));
    vcx.simulate_keystrokes("enter escape");
    assert!(!sym.read_with(vcx, |s, _| s.details_open()));
    assert_eq!(sym.read_with(vcx, |s, cx| s.query(cx)), "c", "details close before the query clears");

    // Keep a file: Escape clears the query, then shows every file.
    let path = rows[0].path.clone();
    sym.update(vcx, |s, cx| s.set_file(Some(path.clone()), cx));
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    sym.read_with(vcx, |s, cx| assert_eq!((s.query(cx).as_str(), s.file()), ("", Some(path.as_str()))));
    vcx.simulate_keystrokes("escape");
    assert_eq!(sym.read_with(vcx, |s, _| s.file().map(str::to_string)), None);

    // Enter before the hits arrive opens the first one when they do.
    vcx.simulate_input("parse");
    vcx.simulate_keystrokes("enter");
    wait(vcx, &sym, |s, _| !s.visible().is_empty());
    sym.read_with(vcx, |s, _| {
        assert!(s.details_open(), "the first hit opens");
        assert_eq!(s.selected_hit(), s.visible().first().copied());
    });
    assert_eq!(src.searches.load(Ordering::SeqCst), 2, "Enter searched at once; the debounce sent nothing more");
    vcx.executor().advance_clock(Duration::from_millis(200));
    vcx.run_until_parked();
    assert_eq!(src.searches.load(Ordering::SeqCst), 2);
    draw(vcx, &sym);
}

/// Menus opened through the app's handler: (surface, window position).
type Menus = Rc<RefCell<Vec<(Surface, Point<Pixels>)>>>;

fn record_menus(cx: &mut TestAppContext) -> Menus {
    let menus = Menus::default();
    let m = menus.clone();
    cx.update(|cx| cx.set_global(ContextMenu(Rc::new(move |surface, at, _, _| m.borrow_mut().push((surface, at))))));
    menus
}

/// The laid-out bounds of `"{prefix}-{ix}"`, after a fresh frame.
fn row_bounds(vcx: &mut VisualTestContext, prefix: &str, ix: usize) -> Bounds<Pixels> {
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    let selector: &'static str = Box::leak(format!("{prefix}-{ix}").into_boxed_str());
    vcx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"))
}

/// Shift+F10 and the Menu key open one menu each, under `row` (rows sit in
/// 2 px of padding) and not at `pointer`.
fn keyboard_menus_under(vcx: &mut VisualTestContext, menus: &Menus, row: Bounds<Pixels>, pointer: Point<Pixels>, want: &Surface) {
    for keys in ["shift-f10", "menu"] {
        vcx.simulate_keystrokes(keys);
        let opened = std::mem::take(&mut *menus.borrow_mut());
        let [(surface, at)] = opened.as_slice() else { panic!("{keys}: {opened:?}") };
        assert_eq!(surface, want, "{keys}");
        assert_ne!(*at, pointer, "{keys}: not at the pointer");
        assert!(at.x > row.left() && at.x < row.right(), "{keys}: {at:?} not on {row:?}");
        assert!((at.y - row.bottom()).abs() <= px(3.), "{keys}: {at:?} not under {row:?}");
    }
}

/// Keyboard menus of the inspectors open under the selected row (a symbol
/// hit; the commit above the changes or in the history), wherever the
/// pointer is. A right-click keeps the pointer.
#[gpui::test]
fn keyboard_menus_open_under_the_selected_row(cx: &mut TestAppContext) {
    let _ = setup(cx, false, Vec::new());
    let menus = record_menus(cx);
    let pointer = point(px(630.), px(510.));

    let (sym, vcx) = cx.add_window_view(|window, cx| SymbolSearchWidget::new(Value::Null, window, cx));
    vcx.simulate_resize(size(px(640.), px(520.)));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let fh = gpui::Focusable::focus_handle(sym.read(cx), cx);
        window.focus(&fh, cx)
    });
    vcx.simulate_input("c");
    vcx.executor().advance_clock(Duration::from_millis(200));
    wait(vcx, &sym, |s, _| s.visible().len() > 3);
    vcx.simulate_keystrokes("down down");
    let hit = sym.read_with(vcx, |s, _| s.selected_hit().cloned()).expect("a selected hit");
    assert_eq!(Some(&hit), sym.read_with(vcx, |s, _| s.visible().get(2).copied().cloned()).as_ref());
    vcx.simulate_mouse_move(pointer, None, Modifiers::none());
    let row = row_bounds(vcx, mlc_ui_chat::symbols::HIT_SELECTOR, 2);
    keyboard_menus_under(vcx, &menus, row, pointer, &Surface::Symbol(hit.name.clone(), format!("{}:{}", hit.path, hit.line)));
    vcx.simulate_mouse_down(row.center(), MouseButton::Right, Modifiers::none());
    vcx.simulate_mouse_up(row.center(), MouseButton::Right, Modifiers::none());
    let opened = std::mem::take(&mut *menus.borrow_mut());
    assert_eq!(opened.last().map(|(_, at)| *at), Some(row.center()), "a right-click opens at the pointer: {opened:?}");

    let (diff, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(Value::Null, window, cx));
    vcx.simulate_resize(size(px(640.), px(520.)));
    wait(vcx, &diff, |d, _| !d.diff_rows().is_empty() && d.log().len() > 2);
    // The dock focuses a shown widget (the search field, hidden until the history opens).
    vcx.update(|window, cx| {
        let fh = Widget::focus_handle(diff.read(cx), cx).expect("a focus handle");
        window.focus(&fh, cx)
    });
    vcx.simulate_mouse_move(pointer, None, Modifiers::none());
    let change = |vcx: &mut VisualTestContext| Surface::Change(diff.read_with(vcx, |d, _| d.selected_changeset().unwrap().to_string()));
    // The selected commit above its changes.
    let row = row_bounds(vcx, mlc_ui_chat::diff::COMMIT_SELECTOR, 0);
    let want = change(vcx);
    keyboard_menus_under(vcx, &menus, row, pointer, &want);
    // The history list: the second commit.
    vcx.simulate_keystrokes("secondary-f down");
    assert!(diff.read_with(vcx, |d, _| d.history_open()));
    let row = row_bounds(vcx, mlc_ui_chat::diff::COMMIT_SELECTOR, 1);
    let want = change(vcx);
    assert_ne!(Some(&want), Some(&Surface::Change(diff.read_with(vcx, |d, _| d.log()[0].id.to_string()))));
    keyboard_menus_under(vcx, &menus, row, pointer, &want);
}
