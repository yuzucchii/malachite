//! Headless GPUI tests of the whole app shell on a MockSource: the real
//! `init` + `MalachiteRoot`, default layout, key bindings (cmd-k, cmd-n),
//! panel reveal on selection, layout persistence through `ui.layout`, and
//! Reset Layout. Nothing here touches on-disk paths (the mock is in-memory).

use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext};
use mlc_protocol::{ChannelKind, Room};
use mlc_ui_app::{LAYOUT_SETTING, MalachiteRoot, ResetLayout, default_layout};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::LayoutSnapshot;
use serde_json::{Value, json};

fn init(cx: &mut TestAppContext) -> Entity<AppStore> {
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
    assert_eq!(kinds(&root, cx), vec!["sidebar", "chat", "agents", "diff", "symbols"]);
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
    cx.simulate_keystrokes("cmd-k");
    assert!(cx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    cx.simulate_keystrokes("cmd-k");
    assert!(!cx.update(|_, cx| mlc_ui_nav::is_palette_open(cx)));
    cx.simulate_keystrokes("cmd-n");
    assert!(matches!(cx.update(|_, cx| mlc_ui_nav::active_dialog(cx)), Some(mlc_ui_nav::ActiveDialog::Spawn(_))));
    cx.update(|_, cx| mlc_ui_nav::close_dialog(cx));
    cx.simulate_keystrokes("cmd-shift-n");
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
            d.open_kind("palette", Value::Null, None, window, cx);
        });
    });
    vcx.run_until_parked();
    // Debounced save.
    vcx.executor().advance_clock(Duration::from_secs(2));
    vcx.run_until_parked();
    let saved = saved_layout(vcx).expect("layout saved");
    let snap = LayoutSnapshot::from_json(saved).expect("valid snapshot");
    assert!(snap.widget_kinds().contains(&"palette"));

    // A new window restores it.
    let (root2, vcx2) = open_root(cx);
    assert!(kinds(&root2, vcx2).contains(&"palette".to_string()));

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
    assert_eq!(kinds(&root, cx), vec!["sidebar", "chat", "agents", "diff", "symbols"]);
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
