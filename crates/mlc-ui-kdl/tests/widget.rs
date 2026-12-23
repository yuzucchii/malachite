//! Headless GPUI tests of KDL widgets on a MockSource (in-memory, no daemon):
//! registration from a temp widgets dir, rendering, real clicks on bound
//! buttons, reload with parse errors (last good version kept), removal,
//! memoization, and the debounced file watcher.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Entity, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size};
use mlc_protocol::{AgentId, Event};
use mlc_ui_kdl::{KdlLibrary, KdlWidget, RNode};
use mlc_ui_kit::sweep::Rig;
use mlc_ui_kit::test_scene::{pause, wheel};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::{Dock, LayoutSnapshot, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot};
use serde_json::Value;

struct Root {
    widget: Entity<KdlWidget>,
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().child(self.widget.clone())
    }
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn write(dir: &Path, name: &str, text: &str) { std::fs::write(dir.join(name), text).unwrap(); }

fn setup(cx: &mut TestAppContext, dir: &Path, watch: bool) -> (Entity<AppStore>, Entity<KdlLibrary>) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    setup_on(cx, src, dir, watch)
}

fn setup_on(cx: &mut TestAppContext, src: MockSource, dir: &Path, watch: bool) -> (Entity<AppStore>, Entity<KdlLibrary>) {
    let dir = dir.to_path_buf();
    let (store, lib) = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src), cx);
        let lib = mlc_ui_kdl::register_with_dir(cx, dir, watch);
        (store, lib)
    });
    pump(cx, &store, |s| !s.agents.is_empty() && !s.categories.is_empty());
    (store, lib)
}

fn open<'a>(cx: &'a mut TestAppContext, kind: &'static str) -> (Entity<KdlWidget>, &'a mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(|window, cx| {
        let built = WidgetRegistry::build(kind, Value::Null, window, cx);
        Root { widget: built.downcast::<KdlWidget>().expect("a KdlWidget") }
    });
    vcx.run_until_parked();
    let w = root.read_with(vcx, |r, _| r.widget.clone());
    (w, vcx)
}

fn texts(n: &RNode, out: &mut Vec<String>) {
    match n {
        RNode::Col { children, .. } | RNode::Row { children, .. } => children.iter().for_each(|c| texts(c, out)),
        RNode::Text { text, .. } | RNode::Badge { text, .. } | RNode::Button { label: text, .. } => out.push(text.clone()),
        _ => {}
    }
}

fn widget_texts(w: &Entity<KdlWidget>, cx: &mut VisualTestContext) -> Vec<String> {
    w.read_with(cx, |w, _| {
        let mut v = Vec::new();
        if let Some(r) = w.resolved() {
            texts(&r.root, &mut v);
        }
        v
    })
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

const AGENTS: &str = r#"
widget "Agents ({agents|len})" icon="◉" {
    list bind="agents" limit=1 {
        button "Open {name}" on-click="select_room {room}" variant="primary"
    }
    button "Broken" on-click="explode now"
    list bind="agents" { text "{name}: {status}" }
}
"#;

#[gpui::test]
fn registers_renders_and_clicks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "agents.kdl", AGENTS);
    write(dir.path(), ".hidden.kdl", "text \"no\"");
    write(dir.path(), "notes.txt", "ignored");
    let (store, lib) = setup(cx, dir.path(), false);

    cx.update(|cx| {
        let reg = cx.global::<WidgetRegistry>();
        assert!(reg.contains("kdl:agents"));
        assert!(!reg.contains("kdl:.hidden"));
        assert!(!reg.contains("kdl:notes"));
    });
    assert_eq!(lib.read_with(cx, |l, _| l.files().count()), 1);

    let (n_agents, first_room, first_name) = store.read_with(cx, |s, _| {
        let a = s.agents_sorted(None)[0];
        (s.agents.len(), a.room, a.spec.name.clone())
    });
    let (w, cx) = open(cx, "kdl:agents");
    let (title, icon, kind) = cx.update(|_, cx| {
        let w = w.read(cx);
        (w.title(cx), w.icon(cx), w.kind())
    });
    assert_eq!(title.as_ref(), format!("Agents ({n_agents})"));
    assert_eq!(icon.as_deref(), Some("◉"));
    assert_eq!(kind.as_ref(), "kdl:agents");
    let t = widget_texts(&w, cx);
    assert_eq!(t[0], format!("Open {first_name}"));
    assert!(t.iter().any(|x| x.starts_with(&format!("{first_name}: "))), "{t:?}");

    // A real click on the bound button selects the agent's room.
    store.update(cx, |s, cx| s.select_room(None, cx));
    cx.run_until_parked();
    click(cx, "kdl-btn-0");
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), Some(first_room));
    // The unknown action renders disabled: clicking it changes nothing and is no error.
    click(cx, "kdl-btn-1");
    assert_eq!(w.read_with(cx, |w, _| w.action_error().map(str::to_string)), None);
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), Some(first_room));
}

#[gpui::test]
fn reload_keeps_last_good_version_and_shows_removal(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "hello.kdl", "text \"Hello {selection.room_title|default:nobody}\"\n");
    let (_store, lib) = setup(cx, dir.path(), false);
    let (w, cx) = open(cx, "kdl:hello");
    assert_eq!(widget_texts(&w, cx), vec!["Hello nobody"]);
    assert!(cx.debug_bounds("kdl-error").is_none());

    // Broken edit: error with the line, last good tree kept and rendered.
    write(dir.path(), "hello.kdl", "text \"Hello\"\ntext \"oops\" colr=\"red\"\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    cx.run_until_parked();
    let err = w.read_with(cx, |w, _| w.error().map(str::to_string)).expect("an error");
    assert!(err.contains("line 2") && err.contains("colr"), "{err}");
    assert_eq!(widget_texts(&w, cx), vec!["Hello nobody"]);
    assert!(cx.debug_bounds("kdl-error").is_some(), "error banner rendered");

    // Rescanning unchanged content is a no-op.
    lib.update(cx, |l, cx| assert!(!l.rescan(cx)));

    // Fixed: new content, no banner.
    write(dir.path(), "hello.kdl", "widget \"Hi\" {\n  text \"Fixed\"\n}\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    cx.run_until_parked();
    assert_eq!(w.read_with(cx, |w, _| w.error().map(str::to_string)), None);
    assert_eq!(widget_texts(&w, cx), vec!["Fixed"]);
    assert_eq!(cx.update(|_, cx| w.read(cx).title(cx)).as_ref(), "Hi");
    assert!(cx.debug_bounds("kdl-error").is_none());

    // Removed: notice instead of the body; the kind stays registered.
    std::fs::remove_file(dir.path().join("hello.kdl")).unwrap();
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    cx.run_until_parked();
    assert!(w.read_with(cx, |w, _| w.is_removed()));
    assert!(cx.debug_bounds("kdl-removed").is_some());
    cx.update(|_, cx| assert!(cx.global::<WidgetRegistry>().contains("kdl:hello")));

    // Restored.
    write(dir.path(), "hello.kdl", "text \"Back\"\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    cx.run_until_parked();
    assert!(!w.read_with(cx, |w, _| w.is_removed()));
    assert_eq!(widget_texts(&w, cx), vec!["Back"]);
}

#[gpui::test]
fn notifies_only_on_visible_change(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "sel.kdl", "text \"{selection.room_title|default:none}\"\n");
    let (store, _lib) = setup(cx, dir.path(), false);
    let (w, cx) = open(cx, "kdl:sel");
    let renders = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let r = renders.clone();
    let _sub = cx.update(|_, cx| cx.observe(&w, move |_, _| r.set(r.get() + 1)));

    // The store changes (revision bump + notify) but nothing the widget shows does.
    let cat = store.read_with(cx, |s, _| s.selected_category);
    store.update(cx, |s, cx| s.select_category(cat, cx));
    cx.run_until_parked();
    assert_eq!(renders.get(), 0, "no visible change, no notify");

    // A visible change notifies once.
    let room = store.read_with(cx, |s, _| s.agents_sorted(None)[0].room);
    let title = store.read_with(cx, |s, _| s.room_title(room));
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
    assert_eq!(widget_texts(&w, cx), vec![title]);
    assert!(renders.get() >= 1);
}

#[gpui::test]
fn open_widget_uses_the_installed_handler(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "nav.kdl", "button \"Go\" on-click=\"open_widget kdl:nav\"\nbutton \"Bad\" on-click=\"open_widget nope\"\n");
    let (_store, _lib) = setup(cx, dir.path(), false);
    let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let o = opened.clone();
    cx.update(|cx| mlc_ui_kdl::set_open_widget_handler(cx, move |kind, _, _| o.borrow_mut().push(kind.to_string())));
    let (w, cx) = open(cx, "kdl:nav");
    click(cx, "kdl-btn-0");
    assert_eq!(opened.borrow().as_slice(), ["kdl:nav".to_string()]);
    click(cx, "kdl-btn-1");
    let e = w.read_with(cx, |w, _| w.action_error().map(str::to_string)).expect("an error");
    assert!(e.contains("unknown widget kind `nope`"), "{e}");
    assert!(cx.debug_bounds("kdl-action-error").is_some());
}

#[gpui::test]
fn watcher_picks_up_new_and_changed_files(cx: &mut TestAppContext) {
    // The watcher's own thread wakes the debounce task: that's real-world
    // nondeterminism the test scheduler must accept here.
    cx.executor().allow_parking();
    let tmp = tempfile::tempdir().unwrap();
    // The dir does not exist yet: the library creates it.
    let dir = tmp.path().join("ui").join("widgets");
    let (_store, lib) = setup(cx, &dir, true);
    assert!(dir.is_dir());
    assert!(lib.read_with(cx, |l, _| l.is_watching()), "watcher: {:?}", lib.read_with(cx, |l, _| l.watch_error().map(str::to_string)));

    let wait = |cx: &mut TestAppContext, what: &str, f: &dyn Fn(&KdlLibrary) -> bool| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            cx.executor().advance_clock(mlc_ui_kdl::DEBOUNCE);
            cx.run_until_parked();
            if lib.read_with(cx, |l, _| f(l)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("watcher did not pick up: {what}");
    };

    write(&dir, "live.kdl", "text \"v1\"\n");
    wait(cx, "new file", &|l| l.file("live").is_some_and(|f| f.doc.is_some()));
    cx.update(|cx| assert!(cx.global::<WidgetRegistry>().contains("kdl:live")));

    write(&dir, "live.kdl", "text \"v2\" bogus=1\n");
    wait(cx, "broken edit", &|l| l.file("live").is_some_and(|f| f.error.is_some()));

    std::fs::remove_file(dir.join("live.kdl")).unwrap();
    wait(cx, "removal", &|l| l.file("live").is_some_and(|f| f.removed));

    // Quitting drops the watcher (its thread ends with it).
    lib.update(cx, |l, _| l.stop_watching());
    assert!(!lib.read_with(cx, |l, _| l.is_watching()));
}

#[gpui::test]
fn icon_is_registered_and_follows_reload(cx: &mut TestAppContext) {
    use mlc_ui_kit::icons;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.kdl", "widget \"A\" icon=\"◉\" {\n  text \"a\"\n}\n");
    let (_store, lib) = setup(cx, dir.path(), false);
    let registry = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let r = cx.global::<WidgetRegistry>();
            (r.icon("kdl:a").map(|s| s.to_string()), r.traits("kdl:a"))
        })
    };
    // Registered with the file's icon, as a tool offered by the view launcher.
    let (icon, traits) = registry(cx);
    assert_eq!(icon.as_deref(), Some("◉"));
    assert_eq!(traits, mlc_ui_kdl::kind_traits(false));
    assert!(traits.tool && !traits.hidden_from_launcher);

    // Rewritten without an icon: the generic layout glyph (dormant tabs and the launcher).
    write(dir.path(), "a.kdl", "text \"a\"\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    assert_eq!(registry(cx).0.as_deref(), Some(icons::LAYOUT));

    // A broken edit keeps the last good version, and so its icon.
    write(dir.path(), "a.kdl", "widget icon=\"★\" {\n  bogus\n}\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    assert!(lib.read_with(cx, |l, _| l.file("a").is_some_and(|f| f.error.is_some())));
    assert_eq!(registry(cx).0.as_deref(), Some(icons::LAYOUT));

    // Removed: the kind stays registered (open tabs show the notice) but is no longer offered.
    std::fs::remove_file(dir.path().join("a.kdl")).unwrap();
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    let (icon, traits) = registry(cx);
    assert!(traits.hidden_from_launcher);
    assert_eq!(icon.as_deref(), Some(icons::LAYOUT));
    cx.update(|cx| assert!(cx.global::<WidgetRegistry>().contains("kdl:a")));

    // Restored with a new icon: offered again, with that icon; a live widget agrees.
    write(dir.path(), "a.kdl", "widget icon=\"★\" {\n  text \"back\"\n}\n");
    lib.update(cx, |l, cx| assert!(l.rescan(cx)));
    let (icon, traits) = registry(cx);
    assert_eq!(icon.as_deref(), Some("★"));
    assert!(!traits.hidden_from_launcher);
    let (w, cx) = open(cx, "kdl:a");
    assert_eq!(cx.update(|_, cx| w.read(cx).icon(cx)).as_deref(), Some("★"));
}

// ───────────────────────────── scrolling (docs/specs/scroll.md) ─────────────────────────────

/// Every scroll container of this crate takes part in scroll arbitration.
#[test]
fn no_raw_scroll_containers() {
    mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
}

/// Where the button with this number is (the buttons are what a test can find in a widget).
fn button(cx: &mut VisualTestContext, n: usize) -> f32 {
    let selector: &'static str = ["kdl-btn-0", "kdl-btn-1", "kdl-btn-2"][n];
    f32::from(cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered")).top())
}

/// A widget longer than any pane, with a box in it that scrolls by itself.
const LOG: &str = r#"
    button "Above" on-click="open_widget x"
    col height=120 scroll=#true {
        button "In the box" on-click="open_widget x"
        list bind="rooms" { list bind="$.rooms" { text "{title}" } }
    }
    button "Below" on-click="open_widget x"
    list bind="rooms" { list bind="$.rooms" { text "{title}" } }
"#;

#[gpui::test]
fn a_box_that_scrolls_moves_alone_and_the_widget_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "log.kdl", LOG);
    setup(cx, dir.path(), false);
    let (_, cx) = open(cx, "kdl:log");
    cx.simulate_resize(size(px(300.), px(400.)));
    let start = [0, 1, 2].map(|n| button(cx, n));
    assert_eq!(start[2] - start[1], 124., "the box is 120 px tall, however much there is below it");
    // How far the button above, the one in the box and the one below moved.
    let moved = |cx: &mut VisualTestContext| [0, 1, 2].map(|n| button(cx, n) - start[n]);
    let over = (150., start[1] + 60.);

    cx.simulate_event(wheel(over.0, over.1, -30.));
    assert_eq!(moved(cx), [0., -30., 0.], "only the box moves");
    for _ in 0..20 {
        cx.simulate_event(wheel(over.0, over.1, -200.));
    }
    let end = moved(cx)[1];
    assert!(end < -300., "the box is at its end ({end})");
    assert_eq!(moved(cx), [0., end, 0.], "the rest of the flick does not leak into the widget");
    pause(cx);
    cx.simulate_event(wheel(over.0, over.1, -30.));
    assert_eq!(moved(cx), [-30., end - 30., -30.], "a new flick at the end moves the widget with everything in it");
}

struct DockHost(Entity<Dock>);

impl Render for DockHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

/// In a dock that is itself too small there are three scroll containers in each other: the box, the widget, the dock.
#[gpui::test]
fn a_box_in_a_widget_in_a_dock_that_scrolls_take_the_wheel_in_turn(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "log.kdl", LOG);
    setup(cx, dir.path(), false);
    let layout = LayoutSnapshot::new(TreeSnapshot::tabs(vec![WidgetSnapshot::kind("kdl:log")]));
    let (host, vcx) = cx.add_window_view(|window, cx| DockHost(cx.new(|cx| Dock::from_snapshot(layout, window, cx))));
    let header = host.read_with(vcx, |h, cx| format!("dock-header:{}", h.0.read(cx).active_pane().0));
    let mut rig = Rig::new(vcx);
    rig.resize(300., 120.);
    let tops = |rig: &mut Rig<'_>| [header.as_str(), "kdl-btn-0", "kdl-btn-1"].map(|name| rig.region(name).unwrap_or_else(|| panic!("`{name}` not rendered")).top());
    let start = tops(&mut rig);
    // How far the pane, the widget in it and the box in that are from where they started, each without what carried it.
    let moved = |rig: &mut Rig<'_>| {
        let [pane, widget, inside] = tops(rig);
        [pane - start[0], (widget - start[1]) - (pane - start[0]), (inside - start[2]) - (widget - start[1])]
    };
    let flick = |rig: &mut Rig<'_>, dy: f32| {
        for _ in 0..20 {
            rig.cx.simulate_event(wheel(150., 110., dy));
        }
        pause(rig.cx);
        moved(rig)
    };
    let [pane, widget, inside] = flick(&mut rig, -200.);
    assert!(inside < -300. && widget == 0. && pane == 0., "first the box: {inside}, {widget}, {pane}");
    let one = flick(&mut rig, -1.);
    assert_eq!(one, [0., -20., inside], "then the widget, step by step");
    let [pane, widget, box_end] = flick(&mut rig, -200.);
    assert!(widget < -300. && pane == 0. && box_end == inside, "to its end: {box_end}, {widget}, {pane}");
    let end = flick(&mut rig, -200.);
    assert!(end[0] < -10. && end[1] == widget && end[2] == inside, "and last the dock: {end:?}");
}

/// New data (an agent more in a list) must not throw the reader back to the top.
#[gpui::test]
fn a_scrolled_widget_stays_where_it_is_when_the_data_changes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = r#"
        button "Above" on-click="open_widget x"
        list bind="agents" {
            row {
                dot color="{status}" tooltip="{status}"
                text "{name}" tooltip="{room_title}"
            }
        }
        col height=120 scroll=#true {
            button "In the box" on-click="open_widget x"
            list bind="rooms" { list bind="$.rooms" { text "{title}" } }
        }
        list bind="rooms" { list bind="$.rooms" { text "{title}" } }
    "#;
    write(dir.path(), "team.kdl", file);
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let (store, _) = setup_on(cx, src.clone(), dir.path(), false);
    let (w, cx) = open(cx, "kdl:team");
    cx.simulate_resize(size(px(300.), px(400.)));
    let start = [button(cx, 0), button(cx, 1)];
    let inside = start[1] + 60.;
    cx.simulate_event(wheel(150., inside, -40.));
    pause(cx);
    cx.simulate_event(wheel(150., 20., -30.));
    assert_eq!([button(cx, 0) - start[0], button(cx, 1) - start[1]], [-30., -70.], "the box and the widget are scrolled");

    let mut agent = store.read_with(cx, |s, _| s.agents.values().next().unwrap().clone());
    agent.id = AgentId::new();
    agent.spec.name = "Newcomer".into();
    src.emit(Event::AgentUpserted(agent));
    cx.run_until_parked();
    assert!(widget_texts(&w, cx).contains(&"Newcomer".to_string()), "one row more");
    assert_eq!(button(cx, 0) - start[0], -30., "the widget is where it was");
    let row = button(cx, 1) - start[1] + 70.;
    assert!((15.0..=30.0).contains(&row), "and so is the box: only the new row above pushed it down ({row})");
}
