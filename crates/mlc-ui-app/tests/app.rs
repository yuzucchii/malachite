//! Headless GPUI tests of the whole app shell on a MockSource: the real
//! `init` + `MalachiteRoot`, default layout, key bindings, panel reveal on
//! selection, layout and appearance persistence through settings, Reset
//! Layout, context menus, the terminal drawer and history. The mock is
//! in-memory; the KDL widget library reads `MLC_HOME`, which points at a
//! temporary directory for the whole test binary.

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext, point, px};
use mlc_protocol::{ChannelKind, Request, Response, Room};
use mlc_ui_app::{APPEARANCE_SETTING, Appearance, LAYOUT_SETTING, MalachiteRoot, ResetLayout, default_layout};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, ManageAction, MockOptions, MockSeed, MockSource, SourceEvent, Surface};
use mlc_ui_workspace::{DockEvent, LayoutSnapshot};
use serde_json::{Value, json};

/// The delivery queue, back and forward: the bindings that are not the same key with another modifier.
const QUEUE: &str = if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-q" };
const BACK: &str = if cfg!(target_os = "macos") { "cmd-[" } else { "alt-left" };
const FORWARD: &str = if cfg!(target_os = "macos") { "cmd-]" } else { "alt-right" };

/// Point `MLC_HOME` at a temporary directory, once per test binary (tests
/// run on several threads; the variable is set before any of them reaches
/// `init`). A temporary `MLC_HOME` given by the caller is kept.
fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let tmp = std::env::temp_dir();
        if std::env::var_os("MLC_HOME").is_some_and(|home| {
            let home = std::path::PathBuf::from(home);
            home.starts_with(&tmp) || home.starts_with("/private/tmp") || home.starts_with("/tmp")
        }) {
            return;
        }
        let dir = tmp.join(format!("mlc-ui-app-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

fn init(cx: &mut TestAppContext) -> Entity<AppStore> {
    test_home();
    let store = cx.update(|cx| {
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        mlc_ui_app::init(Arc::new(src), cx)
    });
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    store
}

fn open_root(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    (root, vcx)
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

fn kinds(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        let dock = root.read(cx).dock().clone();
        dock.read(cx).snapshot(cx).widget_kinds().into_iter().map(String::from).collect()
    })
}

/// Kind of the active widget in every pane (i.e. what is visible).
fn visible(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        let dock = root.read(cx).dock().clone();
        let dock = dock.read(cx);
        let layout = dock.layout();
        layout
            .pane_ids()
            .into_iter()
            .filter_map(|p| layout.pane(p).and_then(|t| t.items.get(t.active)).map(|w| w.kind(cx).to_string()))
            .collect()
    })
}

fn saved_layout(cx: &mut VisualTestContext) -> Option<Value> {
    let task = cx.update(|_, cx| AppStore::global(cx).update(cx, |s, cx| s.get_setting(LAYOUT_SETTING.into(), cx)));
    cx.run_until_parked();
    futures_lite_block(task)
}

fn futures_lite_block(task: gpui::Task<Result<Option<Value>, String>>) -> Option<Value> {
    // The mock answers synchronously, so the task is ready after run_until_parked.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut task = std::pin::pin!(task);
    match task.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(r) => r.expect("get_setting"),
        std::task::Poll::Pending => panic!("get_setting did not finish"),
    }
}

use std::future::Future as _;

#[gpui::test]
fn starts_with_default_layout_and_renders(cx: &mut TestAppContext) {
    init(cx);
    let (root, cx) = open_root(cx);
    assert_eq!(kinds(&root, cx), default_layout().widget_kinds());
    assert!(kinds(&root, cx).contains(&"files".to_string()) && kinds(&root, cx).contains(&"orchestration".to_string()));
    assert_eq!(visible(&root, cx), vec!["sidebar", "chat", "agents"]);
    // Nothing is persisted until the user changes something.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(saved_layout(cx), None);
}

#[gpui::test]
fn keybindings_open_palette_and_spawn_dialog(cx: &mut TestAppContext) {
    init(cx);
    let (_root, cx) = open_root(cx);
    cx.simulate_keystrokes("secondary-k");
    assert!(cx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    cx.simulate_keystrokes("secondary-k");
    assert!(!cx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    cx.simulate_keystrokes("secondary-n");
    assert!(matches!(cx.update(|_, cx| mlc_ui_nav::active_dialog(cx)), Some(mlc_ui_nav::ActiveDialog::Spawn(_))));
    cx.update(|_, cx| mlc_ui_nav::close_dialog(cx));
    cx.simulate_keystrokes("secondary-shift-n");
    assert!(matches!(cx.update(|_, cx| mlc_ui_nav::active_dialog(cx)), Some(mlc_ui_nav::ActiveDialog::Category(_))));
}

#[gpui::test]
fn selection_reveals_chat_and_forum(cx: &mut TestAppContext) {
    let store = init(cx);
    let (forum, text) = store.read_with(cx, |s, _| {
        let all: Vec<_> = s.categories.iter().flat_map(|c| s.channels_of(c.id)).collect();
        let forum = all.iter().find(|c| c.kind == ChannelKind::Forum).expect("seeded forum").id;
        let text = all.iter().find(|c| c.kind == ChannelKind::Text).expect("seeded channel").id;
        (forum, text)
    });
    let (root, cx) = open_root(cx);

    // Selecting a forum channel opens a forum panel next to the chat.
    cx.update(|_, cx| store.update(cx, |s, cx| s.select_room(Some(Room::channel(forum)), cx)));
    cx.run_until_parked();
    assert!(kinds(&root, cx).contains(&"forum".to_string()));
    assert!(visible(&root, cx).contains(&"forum".to_string()));
    assert_eq!(cx.update(|_, cx| mlc_ui_nav::focused_forum(cx)), Some(forum));

    // Selecting a text channel brings the chat back to the front.
    cx.update(|_, cx| store.update(cx, |s, cx| s.select_room(Some(Room::channel(text)), cx)));
    cx.run_until_parked();
    assert!(visible(&root, cx).contains(&"chat".to_string()));
}

#[gpui::test]
fn layout_is_saved_and_restored(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.update(|window, cx| {
        let dock = root.read(cx).dock().clone();
        dock.update(cx, |d, cx| {
            for kind in ["palette", "approvals", "outbox"] {
                d.open_kind(kind, Value::Null, None, window, cx);
            }
        });
    });
    vcx.run_until_parked();
    // Debounced save.
    vcx.executor().advance_clock(Duration::from_secs(2));
    vcx.run_until_parked();
    let saved = saved_layout(vcx).expect("layout saved");
    let snap = LayoutSnapshot::from_json(saved).expect("valid snapshot");
    assert!(snap.widget_kinds().contains(&"palette"));

    // A new window restores it, the app's own kinds (files, orchestration,
    // approvals, outbox) included.
    let (root2, vcx2) = open_root(cx);
    assert!(kinds(&root2, vcx2).contains(&"palette".to_string()));
    assert_eq!(kinds(&root2, vcx2), snap.widget_kinds());
    for kind in ["files", "orchestration", "approvals", "outbox"] {
        assert!(kinds(&root2, vcx2).contains(&kind.to_string()), "{kind} not restored");
    }

    // Reset Layout puts the default back and saves it.
    vcx2.update(|window, cx| root2.update(cx, |r, cx| r.reset_layout(window, cx)));
    vcx2.run_until_parked();
    assert_eq!(kinds(&root2, vcx2), default_layout().widget_kinds());
    vcx2.executor().advance_clock(Duration::from_secs(2));
    vcx2.run_until_parked();
    let saved = LayoutSnapshot::from_json(saved_layout(vcx2).unwrap()).unwrap();
    assert_eq!(saved.widget_kinds(), default_layout().widget_kinds());
}

#[gpui::test]
fn unusable_saved_layout_falls_back_to_default(cx: &mut TestAppContext) {
    let store = init(cx);
    let task = cx.update(|cx| {
        store.update(cx, |s, cx| s.set_setting(LAYOUT_SETTING.into(), json!({"root": {"type": "tabs", "widgets": [{"kind": "gone"}]}}), cx))
    });
    cx.run_until_parked();
    drop(task);
    let (root, cx) = open_root(cx);
    assert_eq!(kinds(&root, cx), default_layout().widget_kinds());
}

#[gpui::test]
fn reset_layout_action(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.update(|window, cx| {
        let dock = root.read(cx).dock().clone();
        dock.update(cx, |d, cx| {
            d.open_kind("forum", Value::Null, None, window, cx);
        });
    });
    vcx.run_until_parked();
    assert!(kinds(&root, vcx).contains(&"forum".to_string()));
    vcx.dispatch_action(ResetLayout);
    vcx.run_until_parked();
    assert_eq!(kinds(&root, vcx), default_layout().widget_kinds());
}

fn open_palette(root: &Entity<MalachiteRoot>, vcx: &mut VisualTestContext) {
    vcx.update(|window, cx| {
        let dock = root.read(cx).dock().clone();
        dock.update(cx, |d, cx| {
            d.open_kind("palette", Value::Null, None, window, cx);
        });
    });
    vcx.run_until_parked();
}

/// Regression: closing the window (the usual way to quit on macOS) flushes a
/// layout change that is still inside the save debounce.
#[gpui::test]
fn closing_the_window_saves_pending_layout(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    open_palette(&root, vcx);
    assert_eq!(saved_layout(vcx), None, "still debounced");
    assert!(vcx.simulate_close());
    vcx.run_until_parked();
    let saved = LayoutSnapshot::from_json(saved_layout(vcx).expect("saved on close")).unwrap();
    assert!(saved.widget_kinds().contains(&"palette"));
}

/// Regression: the root being released (window removed) also flushes.
#[gpui::test]
fn removing_the_window_saves_pending_layout(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    open_palette(&root, vcx);
    drop(root);
    vcx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    let task = cx.update(|cx| AppStore::global(cx).update(cx, |s, cx| s.get_setting(LAYOUT_SETTING.into(), cx)));
    cx.run_until_parked();
    let saved = LayoutSnapshot::from_json(futures_lite_block(task).expect("saved on release")).unwrap();
    assert!(saved.widget_kinds().contains(&"palette"));
}

/// Regression: widget-internal state (here a chat pinned to a room) is
/// persisted although the dock itself emits no LayoutChanged.
#[gpui::test]
fn widget_state_changes_are_saved(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    let room = store.read_with(vcx, |s, _| {
        let cat = s.categories[0].id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Text).unwrap().id)
    });
    vcx.update(|_, cx| {
        let dock = root.read(cx).dock().clone();
        let chat = dock.read(cx).find_widget_by_kind("chat", cx).unwrap().downcast::<mlc_ui_chat::ChatWidget>().unwrap();
        chat.update(cx, |c, cx| c.set_pinned_room(Some(room), cx));
    });
    vcx.run_until_parked();
    vcx.executor().advance_clock(mlc_ui_app::LAYOUT_POLL + Duration::from_secs(2));
    vcx.run_until_parked();
    let saved = saved_layout(vcx).expect("widget state saved");
    let room_json = serde_json::to_value(room).unwrap();
    assert!(saved.to_string().contains(&room_json.to_string()), "pinned room missing from {saved}");
}

fn get_setting(cx: &mut VisualTestContext, key: &str) -> Option<Value> {
    let task = cx.update(|_, cx| AppStore::global(cx).update(cx, |s, cx| s.get_setting(key.into(), cx)));
    cx.run_until_parked();
    futures_lite_block(task)
}

fn first_text_room(store: &Entity<AppStore>, cx: &mut VisualTestContext) -> Room {
    store.read_with(cx, |s, _| {
        let cat = s.categories[0].id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Text).unwrap().id)
    })
}

fn open_menu(root: &Entity<MalachiteRoot>, target: Surface, cx: &mut VisualTestContext) -> Vec<&'static str> {
    cx.update(|window, cx| root.update(cx, |r, cx| r.open_menu(target, point(px(200.), px(200.)), window, cx)));
    cx.run_until_parked();
    root.read_with(cx, |r, _| r.menu_labels())
}

fn activate(root: &Entity<MalachiteRoot>, label: &str, cx: &mut VisualTestContext) {
    let done = cx.update(|window, cx| root.update(cx, |r, cx| r.activate_menu_item(label, window, cx)));
    assert!(done, "menu row {label:?} missing");
    cx.run_until_parked();
}

#[test]
fn mock_flags_choose_the_seed() {
    assert_eq!(mlc_ui_app::mock_source(false).seed(), MockSeed::Showcase);
    assert_eq!(mlc_ui_app::mock_source(true).seed(), MockSeed::Empty);
    // The demo workflow is at work, and goes on without anybody stepping it.
    let src = mlc_ui_app::mock_source(false);
    let list = || {
        let Ok(mlc_protocol::Response::Workflows(list)) = src.handle(mlc_protocol::Request::ListWorkflows { category: None }) else { panic!("no list") };
        list
    };
    let first = list();
    assert!(first.len() == 1 && !first[0].state.is_finished());
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while list() == first {
        assert!(std::time::Instant::now() < deadline, "the demo stands still");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A room's context menu acts through the store: "Clone channel" creates a
/// sibling copy and selects it; gated rows follow the source's abilities.
#[gpui::test]
fn room_menu_clones_through_the_store(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    let room = first_text_room(&store, vcx);
    let (category, name, before) = store.read_with(vcx, |s, _| {
        let ch = s.channel(room.channel).unwrap();
        (ch.category, ch.name.clone(), s.channels_of(ch.category).len())
    });
    let labels = open_menu(&root, Surface::Room(room), vcx);
    for row in ["Clone channel", "Open conversation", "Open beside", "Copy room name", "Rename…", "Delete channel…"] {
        assert!(labels.contains(&row), "{row} missing from {labels:?}");
    }
    activate(&root, "Clone channel", vcx);
    assert!(!root.read_with(vcx, |r, _| r.is_menu_open()));
    for _ in 0..200 {
        vcx.run_until_parked();
        if store.read_with(vcx, |s, _| s.channels_of(category).len() > before) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let copy = store.read_with(vcx, |s, _| s.channels_of(category).iter().find(|c| c.name == format!("{name}-copy")).map(|c| c.id));
    let copy = copy.expect("cloned channel");
    vcx.run_until_parked();
    assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(Room::channel(copy)));

    // Destructive rows open nav's confirmation dialogs.
    open_menu(&root, Surface::Room(room), vcx);
    activate(&root, "Delete channel…", vcx);
    assert!(matches!(vcx.update(|_, cx| mlc_ui_nav::active_dialog(cx)), Some(mlc_ui_nav::ActiveDialog::Confirm(_))));
}

/// "Change icon…" is offered for text channels only (a forum keeps its icon, and a forum post has
/// none of its own) and opens the picker for that channel.
#[gpui::test]
fn only_text_channels_offer_a_new_icon(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    let room = first_text_room(&store, vcx);
    let (forum, post) = store.read_with(vcx, |s, _| {
        let category = s.channel(room.channel).unwrap().category;
        let forum = s.channels_of(category).iter().find(|c| c.kind == ChannelKind::Forum).map(|c| c.id).expect("a forum");
        let post = s.threads_of(forum).first().map(|t| Room::thread(forum, t.id)).expect("a post");
        (forum, post)
    });

    assert!(open_menu(&root, Surface::Room(room), vcx).contains(&"Change icon…"));
    assert!(!open_menu(&root, Surface::Forum(forum), vcx).contains(&"Change icon…"), "forums keep their icon");
    assert!(!open_menu(&root, Surface::Room(post), vcx).contains(&"Change icon…"), "a post has no icon to change");

    open_menu(&root, Surface::Room(room), vcx);
    activate(&root, "Change icon…", vcx);
    let Some(mlc_ui_nav::ActiveDialog::ChannelIcon(dialog)) = vcx.update(|_, cx| mlc_ui_nav::active_dialog(cx)) else {
        panic!("the icon picker opens")
    };
    assert_eq!(dialog.read_with(vcx, |d, _| (d.channel(), d.error().map(str::to_owned))), (room.channel, None));
}

/// The `ContextMenu` / `ControlMenu` globals open the root's menu.
#[gpui::test]
fn menu_globals_route_to_the_root(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.update(|window, cx| mlc_ui_state::show_menu(Surface::Workspace, point(px(10.), px(10.)), window, cx));
    vcx.run_until_parked();
    let labels = root.read_with(vcx, |r, _| r.menu_labels());
    for row in ["Jump to…", "Processes", "Daemons", "Open view…", "Settings…"] {
        assert!(labels.contains(&row), "{row} missing from {labels:?}");
    }

    vcx.update(|window, cx| mlc_ui_theme::control_menu(mlc_ui_theme::Control::Editor, point(px(10.), px(10.)), window, cx));
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.menu_labels()), vec!["Undo", "Redo", "Cut", "Copy", "Paste", "Select all"]);

    vcx.update(|window, cx| {
        mlc_ui_theme::control_menu(mlc_ui_theme::Control::Code("+++ b/x\n+added\n".into(), true), point(px(10.), px(10.)), window, cx)
    });
    vcx.run_until_parked();
    let labels = root.read_with(vcx, |r, _| r.menu_labels());
    assert!(labels.contains(&"Copy patch") && labels.contains(&"Copy added lines") && labels.contains(&"Show changes"), "{labels:?}");
    // The diff inspector's history rows name a changeset.
    let labels = open_menu(&root, Surface::Change("c0ffee".into()), vcx);
    assert!(labels.contains(&"Copy revision") && !labels.contains(&"Copy path"), "{labels:?}");

    // A tab's control menu (deferred) targets the active tab.
    vcx.update(|window, cx| mlc_ui_theme::control_menu(mlc_ui_theme::Control::Tab, point(px(10.), px(10.)), window, cx));
    vcx.run_until_parked();
    let active = vcx.update(|_, cx| root.read(cx).dock().read(cx).active_tab());
    assert_eq!(root.read_with(vcx, |r, _| r.menu_tab()), active);
    vcx.update(|window, cx| root.update(cx, |r, cx| r.close_menu(window, cx)));
    assert!(!root.read_with(vcx, |r, _| r.is_menu_open()));
}

/// The dock's tab menu duplicates, opens beside and closes the tab it was opened on.
#[gpui::test]
fn tab_menu_acts_on_its_tab(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    let dock = vcx.update(|_, cx| root.read(cx).dock().clone());
    let agents = dock.read_with(vcx, |d, _| d.find_tab_by_kind("agents").unwrap());
    let count = |kind: &str, vcx: &mut VisualTestContext| dock.read_with(vcx, |d, _| d.tabs().iter().filter(|t| t.kind_str() == kind).count());
    let tab_menu = |vcx: &mut VisualTestContext| {
        dock.update(vcx, |_, cx| cx.emit(DockEvent::TabMenu { tab: agents, position: point(px(900.), px(80.)) }));
        vcx.run_until_parked();
        assert_eq!(root.read_with(vcx, |r, _| r.menu_tab()), Some(agents));
    };
    tab_menu(vcx);
    let labels = root.read_with(vcx, |r, _| r.menu_labels());
    for row in ["Duplicate view", "Open beside", "Open view…", "Reset layout", "Close view", "Close group"] {
        assert!(labels.contains(&row), "{row} missing from {labels:?}");
    }
    activate(&root, "Duplicate view", vcx);
    assert_eq!(count("agents", vcx), 2);
    let panes = dock.read_with(vcx, |d, _| d.layout().pane_ids().len());
    tab_menu(vcx);
    activate(&root, "Open beside", vcx);
    assert_eq!(count("agents", vcx), 3);
    assert_eq!(dock.read_with(vcx, |d, _| d.layout().pane_ids().len()), panes + 1);
    tab_menu(vcx);
    activate(&root, "Close view", vcx);
    assert_eq!(count("agents", vcx), 2);
}

/// A saved layout with a kind this build doesn't know keeps everything else.
#[gpui::test]
fn saved_layout_drops_unknown_kinds(cx: &mut TestAppContext) {
    let store = init(cx);
    use mlc_ui_workspace::{Axis, TreeSnapshot as T, WidgetSnapshot as W};
    let saved = LayoutSnapshot::new(T::split(
        Axis::Horizontal,
        vec![
            (0.3, T::tabs(vec![W::kind("sidebar")])),
            (0.4, T::tabs(vec![W::kind("chat"), W::new("gone", json!({"x": 1}))])),
            (0.3, T::tabs(vec![W::kind("gone")])),
        ],
    ))
    .to_json();
    let task = cx.update(|cx| store.update(cx, |s, cx| s.set_setting(LAYOUT_SETTING.into(), saved, cx)));
    cx.run_until_parked();
    drop(task);
    let (root, vcx) = open_root(cx);
    assert_eq!(kinds(&root, vcx), vec!["sidebar", "chat"]);
}

/// Zoom (cmd-=) applies to the theme and persists `ui.appearance`; a new
/// window starts with it.
#[gpui::test]
fn appearance_is_applied_and_persisted(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    let base = vcx.update(|_, cx| mlc_ui_theme::ActiveTheme::theme(cx).metrics.text_base);
    vcx.simulate_keystrokes("secondary-=");
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.appearance().zoom), 1);
    assert!(vcx.update(|_, cx| mlc_ui_theme::ActiveTheme::theme(cx).metrics.text_base) > base);
    let saved = get_setting(vcx, APPEARANCE_SETTING).expect("appearance saved");
    assert_eq!(Appearance::from_value(&saved).zoom, 1);

    // High contrast: solid window, no frost.
    vcx.update(|window, cx| {
        root.update(cx, |r, cx| {
            let a = Appearance { contrast: true, ..r.appearance() };
            r.set_appearance(a, window, cx)
        })
    });
    vcx.run_until_parked();
    assert!(vcx.update(|_, cx| cx.global::<mlc_ui_theme::ReduceEffects>().0));
    assert!(Appearance::from_value(&get_setting(vcx, APPEARANCE_SETTING).unwrap()).contrast);

    let (root2, vcx2) = open_root(cx);
    assert_eq!(root2.read_with(vcx2, |r, _| r.appearance()), Appearance { zoom: 1, contrast: true, ..Default::default() });
    // App actions go to the active window.
    vcx2.update(|window, _| window.activate_window());
    vcx2.simulate_keystrokes("secondary-0");
    vcx2.run_until_parked();
    assert_eq!(root2.read_with(vcx2, |r, _| r.appearance().zoom), 0);
}

/// View shortcuts reveal the app's panels.
#[gpui::test]
fn view_shortcuts_reveal_panels(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.simulate_keystrokes("secondary-shift-e");
    vcx.run_until_parked();
    assert!(visible(&root, vcx).contains(&"files".to_string()), "{:?}", visible(&root, vcx));
    vcx.simulate_keystrokes("secondary-shift-a");
    vcx.run_until_parked();
    assert!(visible(&root, vcx).contains(&"approvals".to_string()), "{:?}", visible(&root, vcx));
    vcx.simulate_keystrokes(QUEUE);
    vcx.run_until_parked();
    assert!(visible(&root, vcx).contains(&"outbox".to_string()), "{:?}", visible(&root, vcx));
    // Not while a dialog is open.
    vcx.simulate_keystrokes("secondary-n");
    vcx.dispatch_action(mlc_ui_app::ShowProcesses);
    vcx.run_until_parked();
    assert!(!kinds(&root, vcx).contains(&"processes".to_string()));
    vcx.update(|_, cx| mlc_ui_nav::close_dialog(cx));
    vcx.dispatch_action(mlc_ui_app::ShowProcesses);
    vcx.run_until_parked();
    assert!(visible(&root, vcx).contains(&"processes".to_string()));
    // The palette shows the live bindings of panel commands.
    let label = vcx.update(|_, cx| cx.global::<mlc_ui_nav::PanelShortcuts>().label("files", cx));
    assert_eq!(label.as_deref(), Some(mlc_ui_theme::keys::label("secondary-shift-e").as_str()));
}

/// The terminal is a dock widget: the toggle opens or focuses one and never closes it; Reset Layout closes them.
#[gpui::test]
fn terminal_widget_toggles(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.simulate_keystrokes("secondary-shift-t");
    vcx.run_until_parked();
    assert!(root.read_with(vcx, |r, _| r.is_terminal_open()));
    vcx.simulate_keystrokes("secondary-shift-t");
    vcx.run_until_parked();
    assert!(root.read_with(vcx, |r, _| r.is_terminal_open()));
    vcx.dispatch_action(ResetLayout);
    vcx.run_until_parked();
    assert!(!root.read_with(vcx, |r, _| r.is_terminal_open()));
}

/// Back / forward between visited rooms (cmd-[ / cmd-]).
#[gpui::test]
fn history_navigates_between_rooms(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    let rooms: Vec<Room> = store.read_with(vcx, |s, _| {
        s.categories.iter().flat_map(|c| s.channels_of(c.id)).filter(|c| c.kind == ChannelKind::Text).take(2).map(|c| Room::channel(c.id)).collect()
    });
    let [a, b] = rooms[..] else { panic!("two text channels") };
    for room in [a, b] {
        vcx.update(|_, cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)));
        vcx.run_until_parked();
    }
    vcx.update(|window, cx| root.update(cx, |r, cx| r.navigate(false, window, cx)));
    vcx.run_until_parked();
    assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(a));
    vcx.simulate_keystrokes(FORWARD);
    vcx.run_until_parked();
    assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(b));
    vcx.simulate_keystrokes(BACK);
    vcx.run_until_parked();
    assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(a));
}

/// Settings toggle with cmd-, and a project's "Clone project…" asks for a folder.
#[gpui::test]
fn settings_and_clone_project_dialogs(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    vcx.simulate_keystrokes("secondary-,");
    vcx.run_until_parked();
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(mlc_ui_app::SettingsPage::Layout));
    vcx.simulate_keystrokes("secondary-,");
    vcx.run_until_parked();
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));

    let project = store.read_with(vcx, |s, _| s.categories[0].id);
    let labels = open_menu(&root, Surface::Project(project), vcx);
    for row in ["Browse files", "Open terminal", "Clone project…", "Copy project path", "Rename…", "Delete project…"] {
        assert!(labels.contains(&row), "{row} missing from {labels:?}");
    }
    // "Browse files" shows a files view pinned to the project.
    activate(&root, "Browse files", vcx);
    let pinned = json!({"category": project.to_string()});
    let tab = vcx.update(|_, cx| root.read(cx).dock().read(cx).find_tab_matching("files", &pinned, cx));
    let tab = tab.expect("files view pinned to the project");
    assert!(vcx.update(|_, cx| root.read(cx).dock().read(cx).is_tab_visible(tab)));

    open_menu(&root, Surface::Project(project), vcx);
    activate(&root, "Clone project…", vcx);
    assert!(root.read_with(vcx, |r, _| r.is_clone_dialog_open()));
}

fn focused(cx: &mut VisualTestContext) -> Option<gpui::FocusHandle> {
    cx.update(|window, cx| window.focused(cx))
}

/// Whether nav's overlay shows the palette or a dialog.
fn nav_modal_open(cx: &mut VisualTestContext) -> bool {
    cx.update(|_, cx| mlc_ui_nav::is_palette_open(cx) || mlc_ui_nav::active_dialog(cx).is_some())
}

/// A named way to raise an action in the window.
type Trigger = (&'static str, Box<dyn Fn(&mut VisualTestContext)>);

/// Every way nav's global actions arrive: their key bindings, and the menu
/// bar (which dispatches the action to the focused element).
fn nav_triggers() -> Vec<Trigger> {
    vec![
        ("secondary-k", Box::new(|cx: &mut VisualTestContext| cx.simulate_keystrokes("secondary-k"))),
        ("secondary-n", Box::new(|cx: &mut VisualTestContext| cx.simulate_keystrokes("secondary-n"))),
        ("secondary-shift-n", Box::new(|cx: &mut VisualTestContext| cx.simulate_keystrokes("secondary-shift-n"))),
        ("Go to…", Box::new(|cx: &mut VisualTestContext| cx.dispatch_action(mlc_ui_nav::ToggleCommandPalette))),
        ("New Agent…", Box::new(|cx: &mut VisualTestContext| cx.dispatch_action(mlc_ui_nav::NewAgent))),
        ("New Project…", Box::new(|cx: &mut VisualTestContext| cx.dispatch_action(mlc_ui_nav::NewProject))),
        ("OpenCommands", Box::new(|cx: &mut VisualTestContext| cx.dispatch_action(mlc_ui_app::OpenCommands))),
    ]
}

/// Nav's global actions never open a nav modal hidden under Settings: they
/// do nothing, focus stays in the Settings card (Escape still closes it).
/// A context menu opened over Settings closes and nothing else opens.
#[gpui::test]
fn nav_shortcuts_do_nothing_under_settings(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.simulate_keystrokes("secondary-,");
    assert!(root.read_with(vcx, |r, _| r.is_settings_open()));
    let inside = focused(vcx);
    assert!(inside.is_some());
    for (name, trigger) in nav_triggers() {
        trigger(vcx);
        assert!(!nav_modal_open(vcx), "{name} opened a nav modal under Settings");
        assert!(root.read_with(vcx, |r, _| r.is_settings_open()), "{name} closed Settings");
        assert_eq!(focused(vcx), inside, "{name} moved focus out of Settings");
    }

    // A text field's context menu over Settings: closed, and still nothing opens.
    for (name, trigger) in nav_triggers() {
        vcx.update(|window, cx| mlc_ui_theme::control_menu(mlc_ui_theme::Control::Editor, point(px(300.), px(300.)), window, cx));
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| r.is_menu_open()));
        trigger(vcx);
        assert!(!root.read_with(vcx, |r, _| r.is_menu_open()), "{name} left the menu open");
        assert!(!nav_modal_open(vcx), "{name} opened a nav modal under Settings");
        assert!(root.read_with(vcx, |r, _| r.is_settings_open()), "{name} closed Settings");
        assert_eq!(focused(vcx), inside, "{name}: focus did not return to Settings");
    }

    vcx.simulate_keystrokes("escape");
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
    // Once Settings is closed the shortcuts work again.
    vcx.simulate_keystrokes("secondary-k");
    assert!(vcx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
}

/// The same with the clone-project dialog: nothing opens under it and focus
/// stays in its folder field.
#[gpui::test]
fn nav_shortcuts_do_nothing_under_the_clone_dialog(cx: &mut TestAppContext) {
    let store = init(cx);
    let (root, vcx) = open_root(cx);
    let project = store.read_with(vcx, |s, _| s.categories[0].id);
    open_menu(&root, Surface::Project(project), vcx);
    activate(&root, "Clone project…", vcx);
    assert!(root.read_with(vcx, |r, _| r.is_clone_dialog_open()));
    let inside = focused(vcx);
    assert!(inside.is_some());
    for (name, trigger) in nav_triggers() {
        trigger(vcx);
        assert!(!nav_modal_open(vcx), "{name} opened a nav modal under the clone dialog");
        assert!(root.read_with(vcx, |r, _| r.is_clone_dialog_open()), "{name} closed the clone dialog");
        assert_eq!(focused(vcx), inside, "{name} moved focus out of the clone dialog");
    }
}

/// With a context menu open, nav's actions close the menu first and then
/// open their modal, which gives focus back to where it was before the menu.
#[gpui::test]
fn nav_shortcuts_close_a_context_menu_first(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    vcx.update(|window, cx| {
        let dock = root.read(cx).dock().clone();
        window.focus(&gpui::Focusable::focus_handle(dock.read(cx), cx), cx);
    });
    vcx.run_until_parked();
    let before = focused(vcx);
    assert!(before.is_some());

    for keys in ["secondary-k", "secondary-n", "secondary-shift-n"] {
        open_menu(&root, Surface::Workspace, vcx);
        assert!(root.read_with(vcx, |r, _| r.is_menu_open()));
        vcx.simulate_keystrokes(keys);
        assert!(!root.read_with(vcx, |r, _| r.is_menu_open()), "{keys} left the menu open");
        assert!(nav_modal_open(vcx), "{keys} opened nothing");
        assert_ne!(focused(vcx), before, "{keys}: the nav modal has no focus");
        vcx.update(|_, cx| {
            mlc_ui_nav::close_palette(cx);
            mlc_ui_nav::close_dialog(cx);
        });
        vcx.run_until_parked();
        assert_eq!(focused(vcx), before, "{keys}: focus did not return to where it was before the menu");
    }

    // The menu bar's Go to… does the same.
    open_menu(&root, Surface::Workspace, vcx);
    vcx.dispatch_action(mlc_ui_nav::ToggleCommandPalette);
    assert!(!root.read_with(vcx, |r, _| r.is_menu_open()));
    assert!(vcx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    vcx.simulate_keystrokes("secondary-k");
    assert!(!vcx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    assert_eq!(focused(vcx), before);
}

/// The launcher offers per-project targets with the keys the widgets save.
#[gpui::test]
fn launcher_targets_use_widget_state_keys(cx: &mut TestAppContext) {
    let store = init(cx);
    let (_root, vcx) = open_root(cx);
    let targets = vcx.update(|_, cx| (cx.global::<mlc_ui_workspace::WidgetTargets>().0)("diff", cx));
    let project = store.read_with(vcx, |s, _| s.categories[0].clone());
    assert_eq!(targets[0].label, "Follow selection");
    assert!(targets.iter().any(|t| t.label == project.name && t.state == json!({"category": project.id.to_string()})));
    let agents = vcx.update(|_, cx| (cx.global::<mlc_ui_workspace::WidgetTargets>().0)("agents", cx));
    assert!(agents.iter().any(|t| t.state == json!({"scope": "all"})));
    assert!(vcx.update(|_, cx| (cx.global::<mlc_ui_workspace::WidgetTargets>().0)("sidebar", cx)).is_empty());
}

/// A daemon without forks or the file API: answers those "unsupported
/// request" (counting the forks asked for) and is not called `mock`.
struct OldDaemon(MockSource, Arc<std::sync::atomic::AtomicUsize>);

impl DataSource for OldDaemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::ForkRoom { .. }) {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        match request {
            Request::ForkRoom { .. } | Request::ListFiles { .. } | Request::ReadFile { .. } | Request::Outline { .. } => {
                Box::pin(std::future::ready(Err("unsupported request".to_string())))
            }
            other => self.0.call(other),
        }
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        self.0.events()
    }
    fn connection_state(&self) -> ConnectionState {
        self.0.connection_state()
    }
    fn name(&self) -> &'static str {
        "daemon"
    }
}

/// On a non-mock source nothing reaches for the mock (the old
/// `cx.global::<MockSource>()` crash): the app's panels open, and once the
/// source answers a fork "unsupported request" every Fork row disappears
/// (Room, Agent, Message, Forum, Project) while the Clone rows stay. A fork
/// row in a menu opened before that does not send the fork. Without the file
/// calls the project menu offers no "Browse files".
#[gpui::test]
fn mock_only_commands_hidden_on_daemon_like_source(cx: &mut TestAppContext) {
    test_home();
    let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let store = cx.update(|cx| {
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        mlc_ui_app::init(Arc::new(OldDaemon(src, forks.clone())), cx)
    });
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    assert_eq!(store.read_with(cx, |s, _| s.source_name()), "daemon");
    let (root, vcx) = open_root(cx);

    // Every app panel renders on this source.
    for (keys, kind) in [("secondary-shift-e", "files"), ("secondary-shift-a", "approvals"), (QUEUE, "outbox")] {
        vcx.simulate_keystrokes(keys);
        vcx.run_until_parked();
        assert!(visible(&root, vcx).contains(&kind.to_string()), "{kind}: {:?}", visible(&root, vcx));
    }
    vcx.update(|window, cx| root.update(cx, |r, cx| r.show_kind("orchestration", window, cx)));
    vcx.run_until_parked();
    assert!(visible(&root, vcx).contains(&"orchestration".to_string()));
    // The files view asked for a listing and learned the source has none.
    pump(vcx, &store, |s| !s.state().can(ManageAction::ListFiles));

    let room = first_text_room(&store, vcx);
    let project = store.read_with(vcx, |s, _| s.categories[0].id);
    let labels = open_menu(&root, Surface::Project(project), vcx);
    assert!(labels.contains(&"Open terminal") && !labels.contains(&"Browse files"), "{labels:?}");
    let labels = open_menu(&root, Surface::Room(room), vcx);
    assert!(labels.contains(&"Clone channel") && labels.contains(&"Fork conversation"), "{labels:?}");
    // The source turns out not to fork while this menu is open.
    let fork = vcx.update(|_, cx| store.update(cx, |s, cx| s.replicate(&Surface::Room(room), true, cx)));
    pump(vcx, &store, |s| !s.state().can(ManageAction::ForkRoom));
    drop(fork);
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
    activate(&root, "Fork conversation", vcx);
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1, "the stale fork row sent nothing");

    let labels = open_menu(&root, Surface::Room(room), vcx);
    assert!(labels.contains(&"Clone channel") && !labels.contains(&"Fork conversation"), "{labels:?}");
    let labels = open_menu(&root, Surface::Project(project), vcx);
    assert!(labels.contains(&"Clone project…") && !labels.contains(&"Fork project with history…"), "{labels:?}");
    let agent = store.read_with(vcx, |s, _| *s.agents.keys().next().unwrap());
    let labels = open_menu(&root, Surface::Agent(agent), vcx);
    assert!(labels.contains(&"Clone agent") && !labels.contains(&"Fork with conversation"), "{labels:?}");
    let forum = store.read_with(vcx, |s, _| s.channels_of(project).iter().find(|c| c.kind == ChannelKind::Forum).map(|c| c.id)).expect("a forum");
    let labels = open_menu(&root, Surface::Forum(forum), vcx);
    assert!(labels.contains(&"Clone forum") && !labels.contains(&"Fork with posts"), "{labels:?}");
    vcx.update(|_, cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)));
    pump(vcx, &store, |s| !s.messages(room).is_empty());
    let message = store.read_with(vcx, |s, _| s.messages(room)[0].id);
    let labels = open_menu(&root, Surface::Message(room, message), vcx);
    assert!(!labels.is_empty() && !labels.contains(&"Fork from here"), "{labels:?}");
    vcx.update(|window, cx| root.update(cx, |r, cx| r.close_menu(window, cx)));
    assert_eq!(forks.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Shift+F10 or the Menu key that no widget takes (here: focus on the dock
/// itself) open the active room's menu inside the focused pane (the chat
/// pane of the default layout), not wherever the pointer is.
#[gpui::test]
fn keyboard_menus_open_in_the_focused_pane(cx: &mut TestAppContext) {
    init(cx);
    let (root, vcx) = open_root(cx);
    let viewport = vcx.update(|window, _| window.viewport_size());
    let mouse = point(viewport.width - px(3.), viewport.height - px(3.));
    vcx.simulate_mouse_move(mouse, None, gpui::Modifiers::none());
    for keys in ["shift-f10", "menu"] {
        vcx.update(|window, cx| {
            let dock = root.read(cx).dock().clone();
            window.focus(&gpui::Focusable::focus_handle(dock.read(cx), cx), cx);
        });
        vcx.simulate_keystrokes(keys);
        let position = root.read_with(vcx, |r, _| r.menu_position()).expect("a menu");
        assert_ne!(position, mouse, "{keys}");
        // The chat pane spans 19 % to 72 % of the dock's width, below the titlebar.
        assert!(position.x > viewport.width * 0.19 && position.x < viewport.width * 0.72, "{keys}: {position:?} in {viewport:?}");
        assert!(position.y > px(30.) && position.y < viewport.height / 2., "{keys}: {position:?} in {viewport:?}");
        vcx.update(|window, cx| root.update(cx, |r, cx| r.close_menu(window, cx)));
    }
}
