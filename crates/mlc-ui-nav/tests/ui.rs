//! Headless GPUI tests of the nav widgets on a MockSource: render smoke tests,
//! sidebar navigation, every create dialog end-to-end through AppStore, and
//! the command palette (mouse-free and via key bindings).

use gpui::{Context, Entity, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, prelude::*};
use mlc_protocol::*;
use mlc_ui_nav::*;
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::WidgetRegistry;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

struct Root {
    sidebar: Entity<SidebarWidget>,
    forum: Entity<ForumWidget>,
    agents: Entity<AgentsWidget>,
    palette: Entity<CommandPalette>,
    overlay: Entity<NavOverlay>,
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .child(div().w(gpui::px(280.)).h_full().child(self.sidebar.clone()))
            .child(div().flex_1().h_full().child(self.forum.clone()))
            .child(div().w(gpui::px(360.)).h_full().child(self.agents.clone()))
            .child(div().w(gpui::px(300.)).h_full().child(self.palette.clone()))
            .child(self.overlay.clone())
    }
}

fn setup(cx: &mut TestAppContext) -> (Entity<Root>, Entity<AppStore>, &mut VisualTestContext) {
    // Nothing here touches on-disk paths: the MockSource is in-memory.
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let store = AppStore::init(Arc::new(src), cx);
        mlc_ui_nav::register(cx);
        store
    });
    pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty());
    let (root, cx) = cx.add_window_view(|window, cx| Root {
        sidebar: cx.new(|cx| SidebarWidget::new(Value::Null, window, cx)),
        forum: cx.new(|cx| ForumWidget::new(Value::Null, window, cx)),
        agents: cx.new(|cx| AgentsWidget::new(Value::Null, window, cx)),
        palette: cx.new(|cx| CommandPalette::new(true, cx)),
        overlay: mlc_ui_nav::overlay(cx),
    });
    cx.run_until_parked();
    (root, store, cx)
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

fn vpump(cx: &mut VisualTestContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore, &gpui::App) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.update(|_, cx| done(store.read(cx), cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

#[gpui::test]
fn registers_widgets_and_renders(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    cx.update(|_, cx| {
        let reg = cx.global::<WidgetRegistry>();
        for kind in WIDGET_KINDS {
            assert!(reg.contains(kind), "{kind} registered");
        }
    });
    // Build every widget through the registry (as the dock would on restore).
    cx.update(|window, cx| {
        for kind in WIDGET_KINDS {
            let w = WidgetRegistry::build(kind, Value::Null, window, cx);
            assert_eq!(w.kind(cx).as_ref(), kind);
            assert!(!w.title(cx).is_empty());
        }
    });
    let rows = root.read_with(cx, |r, cx| r.sidebar.read(cx).rows(cx));
    assert!(rows.iter().any(|r| matches!(r, NavRow::Category { name, .. } if name == "malachite")));
    assert!(rows.iter().any(|r| matches!(r, NavRow::Channel { name, .. } if name == "general")));
    assert!(rows.iter().any(|r| matches!(r, NavRow::Thread { .. })));
    // The forum widget follows the first forum when nothing is selected.
    let forum = root.read_with(cx, |r, cx| r.forum.read(cx).forum(cx));
    assert!(forum.is_some());
    let threads = root.read_with(cx, |r, cx| r.forum.read(cx).visible_threads(cx));
    assert!(!threads.is_empty());
    let agents = root.read_with(cx, |r, _| r.agents.clone());
    let in_project = agents.read_with(cx, |a, cx| a.listed(cx)).len();
    agents.update(cx, |a, cx| a.set_scope(AgentScope::All, cx));
    cx.run_until_parked();
    let all = agents.read_with(cx, |a, cx| a.listed(cx)).len();
    assert_eq!(all, store.read_with(cx, |s, _| s.agents.len()));
    assert!(in_project > 0 && in_project <= all);
}

#[gpui::test]
fn sidebar_selects_rooms_and_folds(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    let sidebar = root.read_with(cx, |r, _| r.sidebar.clone());
    let rows = sidebar.read_with(cx, |s, cx| s.rows(cx));
    let general = rows.iter().find(|r| matches!(r, NavRow::Channel { name, .. } if name == "general")).unwrap().clone();
    sidebar.update(cx, |s, cx| s.activate_row(&general, cx));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), general.room());
    let rows = sidebar.read_with(cx, |s, cx| s.rows(cx));
    assert!(rows.iter().any(|r| matches!(r, NavRow::Channel { flags, .. } if flags.selected)));

    // A thread row selects the thread; the forum widget follows it.
    let thread = rows.iter().find(|r| matches!(r, NavRow::Thread { .. })).unwrap().clone();
    sidebar.update(cx, |s, cx| s.activate_row(&thread, cx));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), thread.room());
    let forum = root.read_with(cx, |r, cx| r.forum.read(cx).forum(cx));
    assert_eq!(forum, thread.room().map(|r| r.channel));

    // Folding a category hides its rows except the selection.
    let NavRow::Category { id: cat, .. } = rows[0].clone() else { panic!("first row is a category") };
    sidebar.update(cx, |s, cx| s.toggle_category(cat, cx));
    cx.run_until_parked();
    let folded = sidebar.read_with(cx, |s, cx| s.rows(cx));
    assert!(folded.len() < rows.len());
    assert!(folded.iter().any(|r| r.room() == thread.room()));
    let state = cx.update(|_, cx| {
        use mlc_ui_workspace::Widget as _;
        sidebar.read(cx).save_state(cx)
    });
    assert_eq!(tree_options_from_state(&state).collapsed_categories.len(), 1);
}

#[gpui::test]
fn category_and_channel_dialogs(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    // Invalid path → error, dialog stays open.
    cx.update(|_, cx| open_dialog(DialogRequest::NewCategory, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Category(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("category dialog") };
    dlg.update(cx, |d, cx| d.path_input().update(cx, |i, cx| i.set_text("relative/path", cx)));
    cx.run_until_parked();
    dlg.update(cx, |d, cx| d.submit(cx));
    cx.run_until_parked();
    assert!(dlg.read_with(cx, |d, _| d.error().is_some()));
    assert!(cx.update(|_, cx| active_dialog(cx)).is_some());

    // Valid path: the name follows the directory name.
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("demo-project");
    std::fs::create_dir_all(&project).unwrap();
    dlg.update(cx, |d, cx| d.path_input().update(cx, |i, cx| i.set_text(project.display().to_string(), cx)));
    cx.run_until_parked();
    assert_eq!(dlg.read_with(cx, |d, cx| d.name_input().read(cx).text().to_string()), "demo-project");
    dlg.update(cx, |d, cx| d.submit(cx));
    vpump(cx, &store, |s, cx| s.categories.iter().any(|c| c.name == "demo-project") && active_dialog(cx).is_none());
    let cat = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "demo-project").unwrap().id);
    assert_eq!(store.read_with(cx, |s, _| s.selected_category), Some(cat));

    // New forum in it, name normalized.
    cx.update(|_, cx| open_dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Text }, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Channel(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("channel dialog") };
    dlg.update(cx, |d, cx| {
        d.set_kind(ChannelKind::Forum, cx);
        d.name_input().update(cx, |i, cx| i.set_text("Big Tasks", cx));
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.channels_of(cat).iter().any(|c| c.name == "big-tasks" && c.kind == ChannelKind::Forum) && active_dialog(cx).is_none());

    // Delete it again through the confirm dialog.
    let forum = store.read_with(cx, |s, _| s.channels_of(cat)[0].id);
    cx.update(|_, cx| open_dialog(DialogRequest::DeleteChannel(forum), cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Confirm(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("confirm dialog") };
    dlg.update(cx, |d, cx| d.confirm(cx));
    vpump(cx, &store, |s, cx| s.channels_of(cat).is_empty() && active_dialog(cx).is_none());
}

#[gpui::test]
fn post_and_spawn_dialogs(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (cat, forum) = store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        let forum = s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Forum).unwrap().id;
        (cat, forum)
    });

    // New post (empty title → error; then valid). Creating it selects it.
    cx.update(|_, cx| open_dialog(DialogRequest::NewPost { forum }, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Post(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("post dialog") };
    dlg.update(cx, |d, cx| d.submit(cx));
    assert!(dlg.read_with(cx, |d, _| d.error().is_some()));
    dlg.update(cx, |d, cx| {
        d.title_input().update(cx, |i, cx| i.set_text("Write the docs", cx));
        d.tags_input().update(cx, |i, cx| i.set_text("docs, chore", cx));
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.threads_of(forum).iter().any(|t| t.title == "Write the docs") && active_dialog(cx).is_none());
    let thread = store.read_with(cx, |s, _| s.threads_of(forum).iter().find(|t| t.title == "Write the docs").unwrap().clone());
    assert_eq!(thread.tags, vec!["docs", "chore"]);
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), Some(Room::thread(forum, thread.id)));

    // Spawn an agent into a new forum post (no initial prompt: mock agents
    // stream from real threads, which the deterministic scheduler rejects).
    let before = store.read_with(cx, |s, _| s.agents.len());
    cx.update(|_, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: Some(forum) }, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Spawn(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("spawn dialog") };
    let form = dlg.read_with(cx, |d, cx| d.form(cx));
    assert_eq!(form.category, Some(cat));
    assert!(form.in_forum);
    assert_eq!(form.forum, Some(forum));
    assert_eq!(form.provider, "custom:mock", "mock source defaults to the mock provider");
    assert_eq!(form.model, "echo");
    assert!(!form.name.is_empty());
    let seeded: Vec<String> = store.read_with(cx, |s, _| s.agents.values().map(|a| a.spec.name.clone()).collect());
    assert!(!seeded.contains(&form.name), "suggested name is unused");

    // Switching provider swaps the (untouched) default model.
    dlg.update(cx, |d, cx| {
        d.provider_select().update(cx, |p, cx| p.set_selected_value("claude-code", cx));
        d.on_provider_changed(cx);
    });
    let model = dlg.read_with(cx, |d, cx| d.model_input().read(cx).text().to_string());
    let expected = store.read_with(cx, |s, _| default_model_for(&ProviderId::ClaudeCode, &s.models));
    assert_eq!(model, expected);
    dlg.update(cx, |d, cx| {
        d.provider_select().update(cx, |p, cx| p.set_selected_value("custom:mock", cx));
        d.on_provider_changed(cx);
        d.name_input().update(cx, |i, cx| i.set_text("Tester", cx));
        d.post_title_input().update(cx, |i, cx| i.set_text("Agent task", cx));
        d.set_mode(PermissionMode::ReadOnly, cx);
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.agents.len() == before + 1 && active_dialog(cx).is_none());
    store.read_with(cx, |s, _| {
        let a = s.agents.values().find(|a| a.spec.name == "Tester").unwrap();
        assert_eq!(a.spec.provider, ProviderId::Custom("mock".into()));
        assert_eq!(a.spec.permission_mode, PermissionMode::ReadOnly);
        assert_eq!(a.room.channel, forum);
        let t = s.thread(forum, a.room.thread.unwrap()).unwrap();
        assert_eq!(t.title, "Agent task");
    });

    // Placement in a new channel.
    cx.update(|_, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: None }, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Spawn(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("spawn dialog") };
    assert!(!dlg.read_with(cx, |d, cx| d.form(cx).in_forum));
    dlg.update(cx, |d, cx| d.submit(cx));
    vpump(cx, &store, |s, cx| s.agents.len() == before + 2 && active_dialog(cx).is_none());
}

#[gpui::test]
fn palette_jumps(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    // Overlay palette through the global toggle.
    cx.update(|_, cx| toggle_palette(cx));
    cx.run_until_parked();
    assert!(cx.update(|_, cx| is_palette_open(cx)));
    let palette = cx.update(|_, cx| mlc_ui_nav::overlay(cx).read(cx).palette().cloned()).unwrap();
    palette.update(cx, |p, cx| p.set_query("parser", cx));
    cx.run_until_parked();
    let (items, ranked) = palette.read_with(cx, |p, cx| p.results(cx));
    assert_eq!(items[ranked[0].index].label, "#parser-rewrite");
    palette.update(cx, |p, cx| p.confirm_selected(cx));
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| is_palette_open(cx)));
    let sel = store.read_with(cx, |s, _| s.selected_room.map(|r| s.room_title(r)));
    assert_eq!(sel.as_deref(), Some("#parser-rewrite"));

    // Keyboard: cmd-k opens, typing filters, down moves, enter opens, palette closes.
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    assert!(cx.update(|_, cx| is_palette_open(cx)), "cmd-k opens the palette");
    cx.simulate_input("general");
    cx.run_until_parked();
    let palette = cx.update(|_, cx| mlc_ui_nav::overlay(cx).read(cx).palette().cloned()).unwrap();
    assert_eq!(palette.read_with(cx, |p, cx| p.query(cx)), "general");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| is_palette_open(cx)));
    let sel = store.read_with(cx, |s, _| s.selected_room.map(|r| s.room_title(r)));
    assert_eq!(sel.as_deref(), Some("#general"));

    // Arrow keys move the selection.
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    let palette = cx.update(|_, cx| mlc_ui_nav::overlay(cx).read(cx).palette().cloned()).unwrap();
    cx.simulate_keystrokes("down down up");
    assert_eq!(palette.read_with(cx, |p, _| p.selected_index()), 1);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| is_palette_open(cx)), "escape closes");

    // Commands open dialogs.
    let embedded = root.read_with(cx, |r, _| r.palette.clone());
    embedded.update(cx, |p, cx| p.set_query("new agent", cx));
    embedded.update(cx, |p, cx| p.confirm_selected(cx));
    cx.run_until_parked();
    assert!(matches!(cx.update(|_, cx| active_dialog(cx)), Some(ActiveDialog::Spawn(_))));
    cx.update(|_, cx| close_dialog(cx));

    // cmd-n opens the spawn dialog too.
    cx.simulate_keystrokes("cmd-n");
    cx.run_until_parked();
    assert!(matches!(cx.update(|_, cx| active_dialog(cx)), Some(ActiveDialog::Spawn(_))));
}
