//! Headless GPUI tests of KDL widgets on a MockSource (in-memory, no daemon):
//! registration from a temp widgets dir, rendering, real clicks on bound
//! buttons, reload with parse errors (last good version kept), removal,
//! memoization, and the debounced file watcher.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Entity, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window, div, prelude::*};
use mlc_ui_kdl::{KdlLibrary, KdlWidget, RNode};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::{Widget, WidgetRegistry};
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
