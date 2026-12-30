//! Headless GPUI tests of the nav widgets on a MockSource: render smoke tests,
//! sidebar navigation, every create dialog end-to-end through AppStore, the
//! command palette (mouse-free and via key bindings), widget state
//! persistence (views, pins, order) and the platform's view / find keys.

use gpui::{Context, Entity, IntoElement, Render, TestAppContext, VisualTestContext, Window, div, prelude::*};
use mlc_protocol::*;
use mlc_ui_nav::*;
use mlc_ui_state::{AppStore, MockOptions, MockSource, Surface};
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
    // The first fold collapses every project but the first one; the toggle
    // above collapsed that one too.
    let opts = tree_options_from_state(&state);
    assert!(opts.collapsed_categories.contains(&cat));
    // Exactly the seeded projects are folded: nothing extra, none left open.
    let all: std::collections::HashSet<_> = store.read_with(cx, |s, _| s.categories.iter().map(|c| c.id).collect());
    assert_eq!(opts.collapsed_categories.iter().copied().collect::<std::collections::HashSet<_>>(), all);
    assert_eq!(state.get("folds_initialized"), Some(&Value::Bool(true)));
}

/// A sidebar saved by an older build (a "collapsed" set, no "folds_initialized")
/// keeps the user's folds when the store loads: the first fold is for fresh
/// sidebars only.
#[gpui::test]
fn saved_folds_survive_the_first_load(cx: &mut TestAppContext) {
    use mlc_ui_workspace::Widget as _;
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let Ok(Response::Categories(seeded)) = src.handle(Request::ListCategories) else { panic!("seeded projects") };
    let id = |name: &str| seeded.iter().find(|c| c.name == name).unwrap().id;
    let (malachite, website) = (id("malachite"), id("website"));
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
    });
    let cx = cx.add_empty_window();
    // The store fetches asynchronously: the sidebars are built before it loads.
    let (store, [older, fresh, unloaded]) = cx.update(|window, cx| {
        let store = AppStore::init(src.clone(), cx);
        mlc_ui_nav::register(cx);
        assert!(store.read(cx).categories.is_empty());
        // The saved set folds the first project, which the first fold would
        // keep open, and leaves the second open, which the first fold would close.
        let sidebars = [
            serde_json::json!({ "collapsed": [malachite.to_string()] }),
            Value::Null,
            serde_json::json!({ "collapsed": [], "folds_initialized": false }),
        ]
        .map(|state| cx.new(|cx| SidebarWidget::new(state, window, cx)));
        (store, sidebars)
    });
    vpump(cx, &store, |s, _| s.categories.len() == 2);
    let collapsed = |cx: &mut VisualTestContext, sidebar: &Entity<SidebarWidget>| {
        sidebar.read_with(cx, |s, _| s.tree_options().collapsed_categories.iter().copied().collect::<std::collections::HashSet<_>>())
    };
    assert_eq!(collapsed(cx, &older), [malachite].into());
    let saved = cx.update(|_, cx| older.read(cx).save_state(cx));
    assert_eq!(saved.get("folds_initialized"), Some(&Value::Bool(true)));
    assert_eq!(tree_options_from_state(&saved).collapsed_categories, [malachite].into());
    // A fresh sidebar, and one saved before any project loaded, get the first
    // fold: every project but the first is collapsed.
    for sidebar in [&fresh, &unloaded] {
        assert_eq!(collapsed(cx, sidebar), [website].into());
        let saved = cx.update(|_, cx| sidebar.read(cx).save_state(cx));
        assert_eq!(saved.get("folds_initialized"), Some(&Value::Bool(true)));
    }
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
fn spawn_dialog_ignores_an_unlisted_preferred_provider(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    // A malformed or unlisted stored preference must neither panic nor leave the
    // provider select empty: the dialog falls back to the usual default.
    for provider in [ProviderId::Custom(String::new()), ProviderId::Custom("ollama".into())] {
        store.update(cx, |s, cx| s.set_preferred_provider(Some(provider), cx));
        cx.update(|_, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: None }, cx));
        cx.run_until_parked();
        let Some(ActiveDialog::Spawn(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("spawn dialog") };
        let form = dlg.read_with(cx, |d, cx| d.form(cx));
        assert_eq!(form.provider, "custom:mock");
        assert!(!form.model.is_empty());
        cx.update(|_, cx| close_dialog(cx));
        cx.run_until_parked();
    }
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
    cx.simulate_keystrokes("secondary-k");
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
    cx.simulate_keystrokes("secondary-k");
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
    cx.simulate_keystrokes("secondary-n");
    cx.run_until_parked();
    assert!(matches!(cx.update(|_, cx| active_dialog(cx)), Some(ActiveDialog::Spawn(_))));
}

/// Seeded ids: the "malachite" project, its #general and its forum.
fn seeded(cx: &mut VisualTestContext, store: &Entity<AppStore>) -> (CategoryId, ChannelId, ChannelId) {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        let general = s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id;
        let forum = s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Forum).unwrap().id;
        (cat, general, forum)
    })
}

fn rename_through_dialog(cx: &mut VisualTestContext, target: Surface, name: &str) {
    cx.update(|_, cx| open_dialog(DialogRequest::Rename(target.clone()), cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Rename(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("rename dialog") };
    assert_eq!(dlg.read_with(cx, |d, _| d.target().clone()), target);
    dlg.update(cx, |d, cx| {
        d.name_input().update(cx, |i, cx| i.set_text(name, cx));
        d.submit(cx);
    });
}

fn open_icon_dialog(cx: &mut VisualTestContext, channel: ChannelId) -> Entity<ChannelIconDialog> {
    cx.update(|_, cx| open_dialog(DialogRequest::ChannelIcon(channel), cx));
    cx.run_until_parked();
    let Some(ActiveDialog::ChannelIcon(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("channel icon dialog") };
    dlg
}

fn look(dlg: &Entity<ChannelIconDialog>, cx: &VisualTestContext) -> (Option<String>, Option<String>) {
    dlg.read_with(cx, |d, _| (d.icon().map(str::to_owned), d.color().map(str::to_owned)))
}

#[gpui::test]
fn channel_icon_dialog_saves_through_the_store_and_the_sidebar_shows_it(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    let (_cat, general, _forum) = seeded(cx, &store);
    let sidebar_look = |cx: &VisualTestContext| {
        root.read_with(cx, |r, cx| {
            r.sidebar.read(cx).rows(cx).into_iter().find_map(|row| match row {
                NavRow::Channel { id, icon, icon_color, .. } if id == general => Some((icon, icon_color)),
                _ => None,
            })
        })
    };
    assert_eq!(sidebar_look(cx), Some((None, None)), "the seed is plain");

    // It opens on what the channel has: the default `#` and no color.
    let dlg = open_icon_dialog(cx, general);
    assert_eq!(look(&dlg, cx), (None, None));
    assert_eq!(dlg.read_with(cx, |d, _| (d.channel(), d.error().map(str::to_owned), d.is_busy())), (general, None, false));

    // Nothing is sent before Save: choosing only changes the dialog.
    dlg.update(cx, |d, cx| d.pick(Some("rocket-launch"), Some("teal"), cx));
    cx.run_until_parked();
    assert_eq!(look(&dlg, cx), (Some("rocket-launch".into()), Some("teal".into())));
    assert_eq!(store.read_with(cx, |s, _| s.channel(general).unwrap().icon.clone()), None, "not saved yet");
    // A name this build doesn't know is ignored, the rest of the choice stays.
    dlg.update(cx, |d, cx| d.pick(Some("an-icon-from-the-future"), Some("ultraviolet"), cx));
    assert_eq!(look(&dlg, cx), (Some("rocket-launch".into()), Some("teal".into())));

    dlg.update(cx, |d, cx| d.submit(cx));
    vpump(cx, &store, |s, cx| {
        s.channel(general).is_some_and(|c| c.icon.as_deref() == Some("rocket-launch") && c.icon_color.as_deref() == Some("teal"))
            && active_dialog(cx).is_none()
    });
    assert_eq!(sidebar_look(cx), Some((Some("rocket-launch".into()), Some("teal".into()))));

    // Reopened, it shows what was saved; changing only the color keeps the icon.
    let dlg = open_icon_dialog(cx, general);
    assert_eq!(look(&dlg, cx), (Some("rocket-launch".into()), Some("teal".into())));
    dlg.update(cx, |d, cx| {
        d.pick(Some("rocket-launch"), Some("pink"), cx);
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.channel(general).is_some_and(|c| c.icon_color.as_deref() == Some("pink")) && active_dialog(cx).is_none());
    assert_eq!(sidebar_look(cx), Some((Some("rocket-launch".into()), Some("pink".into()))));

    // Back to the defaults: `None` for both.
    let dlg = open_icon_dialog(cx, general);
    dlg.update(cx, |d, cx| {
        d.pick(None, None, cx);
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.channel(general).is_some_and(|c| c.icon.is_none() && c.icon_color.is_none()) && active_dialog(cx).is_none());
    assert_eq!(sidebar_look(cx), Some((None, None)));
}

/// Save sends only what the person changed, so a change made elsewhere (the CLI, a second window) to
/// the other part while the dialog is open is not put back.
#[gpui::test]
fn saving_one_part_does_not_undo_a_change_made_elsewhere_to_the_other(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, general, _forum) = seeded(cx, &store);
    let now = |cx: &VisualTestContext| {
        store.read_with(cx, |s, _| {
            let ch = s.channel(general).unwrap();
            (ch.icon.clone(), ch.icon_color.clone())
        })
    };
    store.update(cx, |s, cx| s.set_channel_icon(general, Some(Some("bug".into())), Some(Some("red".into())), cx)).detach();
    vpump(cx, &store, |s, _| s.channel(general).is_some_and(|c| c.icon_color.as_deref() == Some("red")));

    let dlg = open_icon_dialog(cx, general);
    assert_eq!(look(&dlg, cx), (Some("bug".into()), Some("red".into())));
    // Meanwhile somebody else makes the color blue.
    store.update(cx, |s, cx| s.set_channel_icon(general, None, Some(Some("blue".into())), cx)).detach();
    vpump(cx, &store, |s, _| s.channel(general).is_some_and(|c| c.icon_color.as_deref() == Some("blue")));
    // The dialog still shows red; the person only changes the icon.
    dlg.update(cx, |d, cx| {
        d.pick(Some("star"), Some("red"), cx);
        d.submit(cx);
    });
    vpump(cx, &store, |s, cx| s.channel(general).is_some_and(|c| c.icon.as_deref() == Some("star")) && active_dialog(cx).is_none());
    assert_eq!(now(cx), (Some("star".into()), Some("blue".into())), "the blue was not reverted to red");
}

#[gpui::test]
fn saving_what_the_channel_already_has_sends_nothing(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, general, _forum) = seeded(cx, &store);
    let before = store.read_with(cx, |s, _| s.meta_revision);
    let dlg = open_icon_dialog(cx, general);
    dlg.update(cx, |d, cx| d.submit(cx));
    cx.run_until_parked();
    assert!(cx.update(|_, cx| active_dialog(cx)).is_none(), "closed");
    assert_eq!(store.read_with(cx, |s, _| s.meta_revision), before, "and nothing changed");
    // Picking and picking back is no change either.
    let dlg = open_icon_dialog(cx, general);
    dlg.update(cx, |d, cx| {
        d.pick(Some("bug"), Some("red"), cx);
        d.pick(None, None, cx);
        d.submit(cx);
    });
    cx.run_until_parked();
    assert!(cx.update(|_, cx| active_dialog(cx)).is_none());
    assert_eq!(store.read_with(cx, |s, _| s.meta_revision), before);
}

#[gpui::test]
fn channel_icon_dialog_refuses_a_forum_and_a_missing_channel(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, _general, forum) = seeded(cx, &store);
    assert!(!store.read_with(cx, |s, _| s.can_set_channel_icon(forum)), "forums keep their icon");

    // Opened on a forum (nothing offers it) the dialog says so and the source refuses too.
    let dlg = open_icon_dialog(cx, forum);
    assert_eq!(dlg.read_with(cx, |d, _| d.error().map(str::to_owned)).as_deref(), Some("A forum keeps its own icon."), "the right reason");
    dlg.update(cx, |d, cx| {
        d.pick(Some("bug"), None, cx);
        d.submit(cx);
    });
    cx.run_until_parked();
    assert!(dlg.read_with(cx, |d, _| d.error().is_some()), "refused: {:?}", dlg.read_with(cx, |d, _| d.error().map(str::to_owned)));
    assert!(cx.update(|_, cx| active_dialog(cx)).is_some(), "the dialog stays open to say it");
    assert_eq!(store.read_with(cx, |s, _| s.channel(forum).unwrap().icon.clone()), None);
    cx.update(|_, cx| close_dialog(cx));

    let dlg = open_icon_dialog(cx, ChannelId::new());
    assert!(dlg.read_with(cx, |d, _| d.error().is_some_and(|e| e.contains("no longer available"))));
    cx.update(|_, cx| close_dialog(cx));
}

/// Tab reaches the chosen cell of each group; the arrow keys move inside it and the preview follows.
#[gpui::test]
fn channel_icon_dialog_keyboard_model(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, general, _forum) = seeded(cx, &store);
    let dlg = open_icon_dialog(cx, general);
    let name_at = |ix: usize| mlc_protocol::appearance::CHANNEL_ICONS[ix - 1].to_owned();

    // The chosen cell (the default `#`) has the focus: right moves on to the first icon, `end` to the last.
    cx.simulate_keystrokes("right");
    assert_eq!(look(&dlg, cx).0, Some(name_at(1)));
    cx.simulate_keystrokes("right right");
    assert_eq!(look(&dlg, cx).0, Some(name_at(3)));
    cx.simulate_keystrokes("down");
    assert_eq!(look(&dlg, cx).0, Some(name_at(13)), "a row is ten cells");
    // Up returns to the first row; a second Up has no row above it and changes nothing (no wrapping).
    cx.simulate_keystrokes("up up");
    assert_eq!(look(&dlg, cx).0, Some(name_at(3)));
    cx.simulate_keystrokes("end");
    assert_eq!(look(&dlg, cx).0, Some(name_at(39)));
    cx.simulate_keystrokes("home");
    assert_eq!(look(&dlg, cx).0, None, "home is the default `#`");
    // The color was never touched by moving through the icons.
    assert_eq!(look(&dlg, cx).1, None);

    // Tab leaves the icon group for the chosen swatch ("no color"); there the arrows pick colors.
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("right");
    assert_eq!(look(&dlg, cx).1, Some(mlc_protocol::appearance::CHANNEL_COLORS[0].to_owned()));
    cx.simulate_keystrokes("end");
    assert_eq!(look(&dlg, cx).1, Some(mlc_protocol::appearance::CHANNEL_COLORS[8].to_owned()));
    cx.simulate_keystrokes("down");
    assert_eq!(look(&dlg, cx).1, Some(mlc_protocol::appearance::CHANNEL_COLORS[8].to_owned()), "one row: down does nothing");
    cx.simulate_keystrokes("home");
    assert_eq!(look(&dlg, cx).1, None);
    assert_eq!(look(&dlg, cx).0, None, "the icon was not touched by moving through the colors");
}

fn confirm_through_dialog(cx: &mut VisualTestContext, request: DialogRequest) {
    cx.update(|_, cx| open_dialog(request, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Confirm(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("confirm dialog") };
    dlg.update(cx, |d, cx| d.confirm(cx));
}

#[gpui::test]
fn rename_routes_through_store(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (cat, general, forum) = seeded(cx, &store);

    rename_through_dialog(cx, Surface::Project(cat), "  Malachite core ");
    vpump(cx, &store, |s, cx| s.category(cat).is_some_and(|c| c.name == "Malachite core") && active_dialog(cx).is_none());

    // Channel names are normalized like the create dialog does.
    rename_through_dialog(cx, Surface::Room(Room::channel(general)), "Team Chat");
    vpump(cx, &store, |s, cx| s.channel(general).is_some_and(|c| c.name == "team-chat") && active_dialog(cx).is_none());

    let thread = store.read_with(cx, |s, _| s.threads_of(forum)[0].id);
    rename_through_dialog(cx, Surface::Room(Room::thread(forum, thread)), "Renamed post");
    vpump(cx, &store, |s, cx| s.thread(forum, thread).is_some_and(|t| t.title == "Renamed post") && active_dialog(cx).is_none());

    let agent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().id);
    rename_through_dialog(cx, Surface::Agent(agent), "Sol");
    vpump(cx, &store, |s, cx| s.agents.get(&agent).is_some_and(|a| a.spec.name == "Sol") && active_dialog(cx).is_none());

    // An unchanged name closes without a request; a source error stays in the dialog.
    rename_through_dialog(cx, Surface::Agent(agent), "Sol");
    cx.run_until_parked();
    assert!(cx.update(|_, cx| active_dialog(cx)).is_none());
    let other = store.read_with(cx, |s, _| s.agents.values().find(|a| a.id != agent && a.category == cat).unwrap().spec.name.clone());
    rename_through_dialog(cx, Surface::Agent(agent), &other);
    vpump(cx, &store, |_, cx| matches!(active_dialog(cx), Some(ActiveDialog::Rename(d)) if !d.read(cx).is_busy()));
    let Some(ActiveDialog::Rename(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("rename dialog") };
    assert!(dlg.read_with(cx, |d, _| d.error().is_some()), "a taken agent name is refused");
    assert_eq!(store.read_with(cx, |s, _| s.agents[&agent].spec.name.clone()), "Sol");
    cx.update(|_, cx| close_dialog(cx));

    // A spawn may pick a name with nothing to @-mention. Keeping it is no
    // change (mlcd agrees); a new such name is refused before any request.
    let (spec, room) = store.read_with(cx, |s, _| (s.agents[&agent].spec.clone(), s.agents[&agent].room));
    let spec = AgentSpec { name: "!!!".into(), ..spec };
    store.update(cx, |s, cx| s.spawn_agent(cat, spec, AgentPlacement::Existing { room }, None, cx)).detach();
    vpump(cx, &store, |s, _| s.agents.values().any(|a| a.spec.name == "!!!"));
    let bang = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "!!!").unwrap().id);
    rename_through_dialog(cx, Surface::Agent(bang), " !!! ");
    cx.run_until_parked();
    assert!(cx.update(|_, cx| active_dialog(cx)).is_none(), "an unchanged name closes");
    rename_through_dialog(cx, Surface::Agent(bang), "???");
    cx.run_until_parked();
    let Some(ActiveDialog::Rename(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("rename dialog") };
    // Editing cleared the error raised in the same update; submit again.
    dlg.update(cx, |d, cx| d.submit(cx));
    cx.run_until_parked();
    let (error, busy) = dlg.read_with(cx, |d, _| (d.error().map(str::to_owned), d.is_busy()));
    assert!(error.as_deref().is_some_and(|e| e.contains("@-mentioned")) && !busy, "{error:?}");
    assert_eq!(store.read_with(cx, |s, _| s.agents[&bang].spec.name.clone()), "!!!");
    cx.update(|_, cx| close_dialog(cx));
}

#[gpui::test]
fn clear_and_remove_through_store(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, general, forum) = seeded(cx, &store);
    let room = Room::channel(general);
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    vpump(cx, &store, |s, _| s.messages(room).len() > 2);

    // One message.
    let (count, id) = store.read_with(cx, |s, _| (s.messages(room).len(), s.messages(room)[0].id));
    confirm_through_dialog(cx, DialogRequest::Remove(Surface::Message(room, id)));
    vpump(cx, &store, |s, cx| s.message(room, id).is_none() && active_dialog(cx).is_none());
    assert_eq!(store.read_with(cx, |s, _| s.messages(room).len()), count - 1);

    // The whole conversation: history and preview go, the room stays.
    confirm_through_dialog(cx, DialogRequest::ClearRoom(room));
    vpump(cx, &store, |s, cx| s.messages(room).is_empty() && active_dialog(cx).is_none());
    store.read_with(cx, |s, _| {
        assert!(s.room_preview(room).is_none());
        assert!(s.channel(general).is_some());
    });

    // A forum post with its agents.
    let thread = store.read_with(cx, |s, _| s.threads_of(forum)[0].id);
    confirm_through_dialog(cx, DialogRequest::Remove(Surface::Room(Room::thread(forum, thread))));
    vpump(cx, &store, |s, cx| s.thread(forum, thread).is_none() && active_dialog(cx).is_none());
    assert!(store.read_with(cx, |s, _| s.agents.values().all(|a| a.room != Room::thread(forum, thread))));
}

#[gpui::test]
fn widget_state_survives_rebuild(cx: &mut TestAppContext) {
    let (_root, store, cx) = setup(cx);
    let (_cat, _general, forum) = seeded(cx, &store);
    use mlc_ui_workspace::Widget as _;

    // Forum: search text, view and sort, kept through the first render.
    let state = serde_json::json!({ "forum": forum.to_string(), "filter": "zzz-no-match", "view": "unread", "sort": "title" });
    let rebuilt = cx.update(|window, cx| cx.new(|cx| ForumWidget::new(state.clone(), window, cx)));
    cx.update(|window, cx| {
        let _ = rebuilt.update(cx, |w, cx| w.render(window, cx).into_any_element());
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| rebuilt.read(cx).save_state(cx)), state);
    assert!(rebuilt.read_with(cx, |w, cx| w.visible_threads(cx)).is_empty());

    // Sidebar: project filter and search.
    let state = serde_json::json!({ "query": "website" });
    let sidebar = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(state, window, cx)));
    let rows = sidebar.read_with(cx, |s, cx| s.rows(cx));
    let categories: Vec<_> = rows.iter().filter_map(|r| if let NavRow::Category { name, .. } = r { Some(name.clone()) } else { None }).collect();
    assert_eq!(categories, ["website"]);
    let saved = cx.update(|_, cx| sidebar.read(cx).save_state(cx));
    assert_eq!(saved.get("query"), Some(&Value::from("website")));
    let filtered = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(serde_json::json!({ "filter": "pinned" }), window, cx)));
    assert!(filtered.read_with(cx, |s, cx| s.rows(cx)).is_empty(), "nothing is pinned");
    assert_eq!(cx.update(|_, cx| filtered.read(cx).save_state(cx)).get("filter"), Some(&Value::from("pinned")));

    // Agents: scope, search, filter and sort.
    let state = serde_json::json!({ "scope": "all", "query": "atlas", "filter": "live", "sort": "name" });
    let agents = cx.update(|window, cx| cx.new(|cx| AgentsWidget::new(state.clone(), window, cx)));
    assert_eq!(cx.update(|_, cx| agents.read(cx).save_state(cx)), state);
    assert_eq!(agents.read_with(cx, |a, _| a.scope()), AgentScope::All);
}

#[gpui::test]
fn palette_offers_only_handled_panels(cx: &mut TestAppContext) {
    let (root, _store, cx) = setup(cx);
    let palette = root.read_with(cx, |r, _| r.palette.clone());
    let panels = |cx: &mut VisualTestContext, query: &str| {
        palette.update(cx, |p, cx| p.set_query(query, cx));
        let (items, ranked) = palette.read_with(cx, |p, cx| p.results(cx));
        ranked.iter().filter_map(|r| if let PaletteAction::Panel(kind) = items[r.index].action { Some(kind) } else { None }).collect::<Vec<_>>()
    };
    assert!(!panels(cx, "> terminal").contains(&"terminal"), "no terminal panel without a handler");
    assert!(panels(cx, "> show agents").contains(&"agents"), "registered kinds are offered");
    cx.update(|_, cx| cx.set_global(ExternalPanels(vec!["terminal".into()])));
    assert!(panels(cx, "> terminal").contains(&"terminal"), "kinds the app handles are offered");

    // The docked palette stays open after a jump and starts over.
    palette.update(cx, |p, cx| p.set_query("parser", cx));
    palette.update(cx, |p, cx| p.confirm_selected(cx));
    cx.run_until_parked();
    assert_eq!(palette.read_with(cx, |p, cx| p.query(cx)), "");
    assert!(!cx.update(|_, cx| is_palette_open(cx)));
}

#[gpui::test]
fn nav_skips_non_metadata_notifies(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    let views = root.read_with(cx, |r, _| {
        [r.sidebar.entity_id(), r.forum.entity_id(), r.agents.entity_id(), r.palette.entity_id()]
    });
    let notified = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (sidebar, forum, agents, palette) =
        root.read_with(cx, |r, _| (r.sidebar.clone(), r.forum.clone(), r.agents.clone(), r.palette.clone()));
    let _subs = cx.update(|_, cx| {
        let record = |n: &std::rc::Rc<std::cell::RefCell<Vec<gpui::EntityId>>>| {
            let n = n.clone();
            move |id: gpui::EntityId| n.borrow_mut().push(id)
        };
        let (a, b, c, d) = (record(&notified), record(&notified), record(&notified), record(&notified));
        vec![
            cx.observe(&sidebar, move |e, _| a(e.entity_id())),
            cx.observe(&forum, move |e, _| b(e.entity_id())),
            cx.observe(&agents, move |e, _| c(e.entity_id())),
            cx.observe(&palette, move |e, _| d(e.entity_id())),
        ]
    });
    cx.run_until_parked();
    notified.borrow_mut().clear();

    // A store notify without a metadata change (as for a streamed token).
    store.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(notified.borrow().is_empty(), "nav widgets ignore non-metadata notifies: {:?}", notified.borrow());

    // A metadata change reaches every widget.
    let other = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "website").unwrap().id);
    store.update(cx, |s, cx| s.select_category(Some(other), cx));
    cx.run_until_parked();
    for id in views {
        assert!(notified.borrow().contains(&id), "{id:?} follows metadata");
    }
}

/// The ids of the "malachite" and "website" projects.
fn projects(cx: &mut VisualTestContext, store: &Entity<AppStore>) -> (CategoryId, CategoryId) {
    store.read_with(cx, |s, _| {
        let id = |name: &str| s.categories.iter().find(|c| c.name == name).unwrap().id;
        (id("malachite"), id("website"))
    })
}

fn first_project(sidebar: &Entity<SidebarWidget>, cx: &mut VisualTestContext) -> Option<CategoryId> {
    sidebar.read_with(cx, |s, cx| s.rows(cx)).iter().find_map(|r| if let NavRow::Category { id, .. } = r { Some(*id) } else { None })
}

#[gpui::test]
fn pins_and_order_persist(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    let (malachite, website) = projects(cx, &store);
    let sidebar = root.read_with(cx, |r, _| r.sidebar.clone());
    use mlc_ui_workspace::Widget as _;
    assert_eq!(first_project(&sidebar, cx), Some(malachite), "manual order starts with the seed order");

    // A pin moves the project to the top and is saved with the widget.
    sidebar.update(cx, |s, cx| s.toggle_pin(website, cx));
    assert!(sidebar.read_with(cx, |s, _| s.is_pinned(website)));
    assert_eq!(first_project(&sidebar, cx), Some(website));
    let state = cx.update(|_, cx| sidebar.read(cx).save_state(cx));
    assert_eq!(state.get("pinned_projects"), Some(&serde_json::json!([website.to_string()])));

    // A rebuilt sidebar (a dormant dock tab coming back) keeps the pin, and
    // unpinning restores the manual position.
    let rebuilt = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(state.clone(), window, cx)));
    assert!(rebuilt.read_with(cx, |s, _| s.is_pinned(website)));
    assert_eq!(first_project(&rebuilt, cx), Some(website));
    let pinned_only = serde_json::json!({ "pinned_projects": [website.to_string()], "filter": "pinned" });
    let filtered = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(pinned_only, window, cx)));
    let categories = filtered.read_with(cx, |s, cx| s.rows(cx)).iter().filter(|r| matches!(r, NavRow::Category { .. })).count();
    assert_eq!(categories, 1, "the pinned filter shows the pinned project only");
    rebuilt.update(cx, |s, cx| s.toggle_pin(website, cx));
    assert_eq!(first_project(&rebuilt, cx), Some(malachite));
    let unpinned = cx.update(|_, cx| rebuilt.read(cx).save_state(cx));
    assert_eq!(unpinned.get("pinned_projects"), Some(&serde_json::json!([])));

    // The manual (drag) order and the sort are saved and restored too.
    let order = serde_json::json!({ "order": { "projects": [format!("cat-{website}"), format!("cat-{malachite}")] } });
    let ordered = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(order, window, cx)));
    assert_eq!(first_project(&ordered, cx), Some(website));
    assert_eq!(ordered.read_with(cx, |s, _| s.tree_options().order["projects"][0].clone()), format!("cat-{website}"));
    let saved = cx.update(|_, cx| ordered.read(cx).save_state(cx));
    assert_eq!(tree_options_from_state(&saved).order["projects"], [format!("cat-{website}"), format!("cat-{malachite}")]);
    assert_eq!(saved.get("sort"), Some(&Value::from("manual")));
    let by_name = cx.update(|window, cx| cx.new(|cx| SidebarWidget::new(serde_json::json!({ "sort": "name" }), window, cx)));
    assert_eq!(cx.update(|_, cx| by_name.read(cx).save_state(cx)).get("sort"), Some(&Value::from("name")));
}

/// ⌘ on macOS, Ctrl elsewhere (`secondary-` can't be used in `KeyBinding::new`).
const SECONDARY: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

#[gpui::test]
fn view_keys_follow_the_platform(cx: &mut TestAppContext) {
    let (root, _store, cx) = setup(cx);
    use mlc_ui_workspace::Widget as _;
    let (forum, agents) = root.read_with(cx, |r, _| (r.forum.clone(), r.agents.clone()));
    let focus = |cx: &mut VisualTestContext, handle: Option<gpui::FocusHandle>| {
        cx.update(|window, cx| window.focus(&handle.expect("focusable widget"), cx));
        cx.run_until_parked();
    };

    // Forum: ⌥1–4 pick the view and ⌥S cycles the sort (macOS reports the
    // unmodified key for ⌥-digits, so the same keystrokes work there).
    let handle = forum.read_with(cx, |f, cx| f.focus_handle(cx));
    focus(cx, handle);
    cx.simulate_keystrokes("alt-2 alt-s");
    let state = cx.update(|_, cx| forum.read(cx).save_state(cx));
    assert_eq!(state.get("view"), Some(&Value::from("unread")));
    assert_eq!(state.get("sort"), Some(&Value::from("newest")));
    cx.simulate_keystrokes("escape");
    assert_eq!(cx.update(|_, cx| forum.read(cx).save_state(cx)).get("view"), None, "escape clears the view");
    // With the list focused nothing is typed, so ⌥ keys that compose ASCII
    // (Spanish ⌥3 is "#") stay view keys.
    cx.update(|window, cx| window.dispatch_keystroke(option("3", "#"), cx));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| forum.read(cx).save_state(cx)).get("view"), Some(&Value::from("review")));
    cx.simulate_keystrokes("escape");
    // ⌘F (Ctrl+F elsewhere) opens the search; typing goes to it.
    cx.simulate_keystrokes(&format!("{SECONDARY}-f"));
    cx.simulate_input("zzz");
    assert_eq!(cx.update(|_, cx| forum.read(cx).save_state(cx)).get("filter"), Some(&Value::from("zzz")));
    assert!(forum.read_with(cx, |f, cx| f.visible_threads(cx)).is_empty());
    // On layouts where ⌥ types ASCII symbols (Spanish: ⌥2 is "@", ⌥3 is "#")
    // the search gets them and the view stays: "@agent" and "#tag" can be typed.
    cx.update(|window, cx| window.dispatch_keystroke(option("2", "@"), cx));
    cx.update(|window, cx| window.dispatch_keystroke(option("3", "#"), cx));
    cx.run_until_parked();
    let state = cx.update(|_, cx| forum.read(cx).save_state(cx));
    assert_eq!(state.get("filter"), Some(&Value::from("zzz@#")));
    assert_eq!(state.get("view"), None);
    // US ⌥2 composes "™": still the view key, nothing typed.
    cx.update(|window, cx| window.dispatch_keystroke(option("2", "™"), cx));
    cx.run_until_parked();
    let state = cx.update(|_, cx| forum.read(cx).save_state(cx));
    assert_eq!(state.get("filter"), Some(&Value::from("zzz@#")));
    assert_eq!(state.get("view"), Some(&Value::from("unread")));

    // Agents: the same view keys, and find.
    let handle = agents.read_with(cx, |a, cx| a.focus_handle(cx));
    focus(cx, handle);
    cx.simulate_keystrokes("alt-2 alt-s");
    let state = cx.update(|_, cx| agents.read(cx).save_state(cx));
    assert_eq!(state.get("filter"), Some(&Value::from("live")));
    assert_eq!(state.get("sort"), Some(&Value::from("newest")));
    cx.simulate_keystrokes(&format!("{SECONDARY}-f"));
    cx.simulate_input("xyz");
    let query = |cx: &mut VisualTestContext| cx.update(|_, cx| agents.read(cx).save_state(cx)).get("query").cloned();
    assert_eq!(query(cx), Some(Value::from("xyz")));
    // macOS reports ⌥3 as key "3" with the composed "£" in `key_char`; with
    // the search focused the view changes and nothing is typed.
    let option_3 = gpui::Keystroke {
        modifiers: gpui::Modifiers { alt: true, ..Default::default() },
        key: "3".into(),
        key_char: Some("£".into()),
    };
    cx.update(|window, cx| window.dispatch_keystroke(option_3, cx));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| agents.read(cx).save_state(cx)).get("filter"), Some(&Value::from("review")));
    assert_eq!(query(cx), Some(Value::from("xyz")));
    // An ⌥ key that types an ASCII symbol goes to the search instead (Spanish
    // ⌥2 is "@"); so does ⌥D on a layout where it types one. US ⌥D ("∂")
    // stays the details key and types nothing.
    cx.update(|window, cx| window.dispatch_keystroke(option("2", "@"), cx));
    cx.update(|window, cx| window.dispatch_keystroke(option("d", "∂"), cx));
    cx.update(|window, cx| window.dispatch_keystroke(option("d", "$"), cx));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| agents.read(cx).save_state(cx)).get("filter"), Some(&Value::from("review")));
    assert_eq!(query(cx), Some(Value::from("xyz@$")));
    // On macOS Ctrl keeps its text editing meaning inside the field (G13):
    // ctrl-a goes to the start, ctrl-f moves one character right.
    if cfg!(target_os = "macos") {
        cx.simulate_keystrokes("ctrl-a ctrl-f");
        cx.simulate_input("Q");
        assert_eq!(query(cx), Some(Value::from("xQyz@$")));
    }
}

/// ⌥`key` as macOS reports it: the unmodified key, the composed text in `key_char`.
fn option(key: &str, composed: &str) -> gpui::Keystroke {
    gpui::Keystroke {
        modifiers: gpui::Modifiers { alt: true, ..Default::default() },
        key: key.into(),
        key_char: Some(composed.into()),
    }
}

/// Context menus asked for: the target and the window position.
type OpenedMenus = std::rc::Rc<std::cell::RefCell<Vec<(Surface, gpui::Point<gpui::Pixels>)>>>;

/// Installs a context menu handler that records what was asked for, and where.
fn record_menus(cx: &mut VisualTestContext) -> OpenedMenus {
    let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.set_global(mlc_ui_state::ContextMenu(std::rc::Rc::new(move |target, position, _, _| {
            sink.borrow_mut().push((target, position))
        })))
    });
    opened
}

fn bounds_of(cx: &mut VisualTestContext, selector: String) -> gpui::Bounds<gpui::Pixels> {
    cx.debug_bounds(Box::leak(selector.clone().into_boxed_str())).unwrap_or_else(|| panic!("{selector} rendered"))
}

/// Shift+F10 opens the selected post's or agent's menu under its card, not
/// at the pointer (DECISIONS 169).
#[gpui::test]
fn agents_item_view_switches_in_place_and_survives_a_rebuild(cx: &mut TestAppContext) {
    use mlc_ui_kit::ItemView;
    use mlc_ui_workspace::Widget as _;
    let (root, _store, cx) = setup(cx);
    let agents = root.read_with(cx, |r, _| r.agents.clone());
    // Saved state from before item views existed loads as a list; the list is not written.
    assert_eq!(agents.read_with(cx, |a, _| a.view()), ItemView::List);
    assert!(cx.update(|_, cx| agents.read(cx).save_state(cx)).get("view").is_none());

    let id = agents.read_with(cx, |a, cx| a.listed(cx)[0]);
    for view in [ItemView::Grid, ItemView::Cards, ItemView::List] {
        agents.update(cx, |a, cx| a.set_view(view, cx));
        cx.run_until_parked();
        // The agent is drawn in every mode (list row, grid tile or card).
        let card = bounds_of(cx, format!("agent-card-{id}"));
        assert!(card.size.width > gpui::px(10.), "{view:?}: {card:?}");
        let saved = cx.update(|_, cx| agents.read(cx).save_state(cx));
        let rebuilt = cx.update(|window, cx| cx.new(|cx| AgentsWidget::new(saved.clone(), window, cx)));
        assert_eq!(rebuilt.read_with(cx, |a, _| a.view()), view, "the mode survives a restart");
    }
}

#[gpui::test]
fn keyboard_menus_open_under_the_selected_card(cx: &mut TestAppContext) {
    let (root, _store, cx) = setup(cx);
    use mlc_ui_workspace::Widget as _;
    let (forum, agents) = root.read_with(cx, |r, _| (r.forum.clone(), r.agents.clone()));
    let opened = record_menus(cx);
    let pointer = gpui::point(gpui::px(3.), gpui::px(3.));
    cx.simulate_mouse_move(pointer, None, gpui::Modifiers::none());

    // Forum: the first post is selected.
    let handle = forum.read_with(cx, |f, cx| f.focus_handle(cx)).unwrap();
    cx.update(|window, cx| window.focus(&handle, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-f10");
    let room = forum.read_with(cx, |f, cx| f.forum(cx).map(|id| Room::thread(id, f.visible_threads(cx)[0].id))).unwrap();
    let card = bounds_of(cx, format!("forum-card-{}", room.thread.unwrap()));
    let (target, position) = opened.borrow_mut().pop().expect("a post menu");
    assert_eq!(target, Surface::Room(room));
    assert_ne!(position, pointer);
    assert_eq!(position, gpui::point(card.left() + gpui::px(28.), card.bottom()));

    // Agents: the first agent is selected; its list item ends 4px under the card.
    let handle = agents.read_with(cx, |a, cx| a.focus_handle(cx)).unwrap();
    cx.update(|window, cx| window.focus(&handle, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-f10");
    let agent = agents.read_with(cx, |a, cx| a.listed(cx)[0]);
    let card = bounds_of(cx, format!("agent-card-{agent}"));
    let (target, position) = opened.borrow_mut().pop().expect("an agent menu");
    assert_eq!(target, Surface::Agent(agent));
    assert_eq!(position.x, card.left() + gpui::px(28.));
    assert!((position.y - card.bottom()).abs() <= gpui::px(5.), "{position:?} under {card:?}");
}

/// The saved manual order keeps everything until the store has loaded, then
/// drops deleted projects and posts.
#[gpui::test]
fn stale_order_is_dropped_once_the_store_loads(cx: &mut TestAppContext) {
    use mlc_ui_workspace::Widget as _;
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let Ok(Response::Categories(seeded)) = src.handle(Request::ListCategories) else { panic!("seeded projects") };
    let malachite = seeded.iter().find(|c| c.name == "malachite").unwrap().id;
    let website = seeded.iter().find(|c| c.name == "website").unwrap().id;
    let Ok(Response::Channels(channels)) = src.handle(Request::ListChannels { category: malachite }) else { panic!("channels") };
    let forum = channels.iter().find(|c| c.kind == ChannelKind::Forum).unwrap().id;
    let Ok(Response::Threads(threads)) = src.handle(Request::ListThreads { forum }) else { panic!("threads") };
    let (real, gone_post) = (format!("th-{}", threads[0].id), format!("th-{}", ThreadId::new()));
    let gone_project = format!("cat-{}", CategoryId::new());
    let gone_forum = format!("forum-{}", ChannelId::new());
    let order = serde_json::json!({
        "projects": [format!("cat-{website}"), gone_project, format!("cat-{malachite}")],
        format!("forum-{forum}"): [gone_post, real],
        gone_forum.clone(): [format!("th-{}", ThreadId::new())],
    });
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
    });
    let cx = cx.add_empty_window();
    let (store, sidebar) = cx.update(|window, cx| {
        let store = AppStore::init(src.clone(), cx);
        mlc_ui_nav::register(cx);
        let state = serde_json::json!({ "order": order.clone() });
        (store, cx.new(|cx| SidebarWidget::new(state, window, cx)))
    });
    let saved_order = |cx: &mut VisualTestContext| serde_json::to_value(tree_options_from_state(&cx.update(|_, cx| sidebar.read(cx).save_state(cx))).order).unwrap();
    // Saved before the store lists anything: kept as it was.
    assert!(store.read_with(cx, |s, _| s.categories.is_empty()));
    assert_eq!(saved_order(cx), order);
    vpump(cx, &store, |s, _| s.categories.len() == 2 && s.threads.contains_key(&forum));
    assert_eq!(
        saved_order(cx),
        serde_json::json!({
            "projects": [format!("cat-{website}"), format!("cat-{malachite}")],
            format!("forum-{forum}"): [real],
        })
    );
    // What the tree shows doesn't depend on the stale keys.
    assert_eq!(first_project(&sidebar, cx), Some(website));
}

gpui::actions!(nav_test, [ToggleTestTerminal, ShowTestAgents]);

#[gpui::test]
fn panel_commands_show_live_shortcuts(cx: &mut TestAppContext) {
    let (_root, _store, cx) = setup(cx);
    let spec = format!("{SECONDARY}-shift-t");
    cx.update(|_, cx| {
        let binding: &'static str = if cfg!(target_os = "macos") { "cmd-shift-t" } else { "ctrl-shift-t" };
        cx.bind_keys([gpui::KeyBinding::new(binding, ToggleTestTerminal, None)]);
        cx.set_global(ExternalPanels(vec!["terminal".into()]));
        cx.set_global(PanelShortcuts(vec![
            ("terminal".into(), Box::new(ToggleTestTerminal)),
            // Registered kind whose action has no binding: no chip.
            ("agents".into(), Box::new(ShowTestAgents)),
        ]));
    });
    let palette = cx.update(|_, cx| cx.new(|cx| CommandPalette::new(true, cx)));
    let detail = |cx: &mut VisualTestContext, query: &str, kind: &str| {
        palette.update(cx, |p, cx| p.set_query(query, cx));
        let (items, ranked) = palette.read_with(cx, |p, cx| p.results(cx));
        ranked.iter().map(|r| &items[r.index]).find(|i| i.action == PaletteAction::Panel(kind_static(kind))).map(|i| i.detail.clone())
    };
    assert_eq!(detail(cx, "> terminal", "terminal"), Some(mlc_ui_theme::keys::label(&spec)));
    assert_eq!(detail(cx, "> show agents", "agents"), Some(String::new()));
    let label = cx.update(|_, cx| cx.global::<PanelShortcuts>().label("terminal", cx));
    assert_eq!(label.as_deref(), Some(if cfg!(target_os = "macos") { "⌘⇧T" } else { "Ctrl+Shift+T" }));
}

fn kind_static(kind: &str) -> &'static str {
    match kind {
        "terminal" => "terminal",
        "agents" => "agents",
        other => panic!("unknown kind {other}"),
    }
}

/// The header of a pane has what the second bar of a widget had: every shortcut and choice, and no rule of the contract
/// broken (two buttons, one level, the groups in order).
#[gpui::test]
fn what_the_header_offers_does_what_the_keys_do(cx: &mut TestAppContext) {
    use mlc_ui_workspace::{Widget, WidgetControls};
    let (root, store, cx) = setup(cx);
    let (sidebar, forum, agents) = root.read_with(cx, |r, _| (r.sidebar.clone(), r.forum.clone(), r.agents.clone()));
    let of_agents = |cx: &mut VisualTestContext| cx.update(|_, cx| AgentsWidget::controls(&agents, cx));
    let run = |controls: WidgetControls, id: &str, cx: &mut VisualTestContext| {
        let run = controls.run(id).unwrap_or_else(|| panic!("`{id}` is there and on"));
        cx.update(|window, cx| run(window, cx));
        cx.run_until_parked();
    };
    let ids = |c: &WidgetControls| c.menu.iter().map(|g| g.title.to_string()).collect::<Vec<_>>();

    for controls in cx.update(|_, cx| [SidebarWidget::controls(&sidebar, cx), ForumWidget::controls(&forum, cx), AgentsWidget::controls(&agents, cx)]) {
        assert_eq!(controls.problems(), Vec::<String>::new());
    }

    // Agents: the project shown, then with the filter that is on.
    let first = agents.read_with(cx, |a, cx| a.listed(cx)[0]);
    let room = store.read_with(cx, |s, _| s.agents[&first].room);
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    cx.run_until_parked();
    let controls = of_agents(cx);
    let project = store.read_with(cx, |s, _| s.category(s.category_of_room(room).unwrap()).unwrap().name.clone());
    assert_eq!(controls.context.as_deref(), Some(project.as_str()));
    assert_eq!(ids(&controls), ["View", "Show", "Sort by", "Projects", ""]);
    run(controls, "agents-show-live", cx);
    assert_eq!(of_agents(cx).context.unwrap(), format!("{project} · Live"));
    run(of_agents(cx), "agents-view-cards", cx);
    run(of_agents(cx), "agents-sort-name", cx);
    run(of_agents(cx), "agents-scope-all", cx);
    let state = cx.update(|_, cx| agents.read(cx).save_state(cx));
    assert_eq!(state, serde_json::json!({ "scope": "all", "filter": "live", "sort": "name", "view": "cards" }));
    assert_eq!(of_agents(cx).context.as_deref(), Some("All projects · Live"));
    // The agent whose room is open can be let go from here.
    assert!(of_agents(cx).choice("agents-fire").is_some_and(|c| c.danger));

    // The search field is there only while somebody searches.
    let field = |cx: &mut VisualTestContext| cx.update(|window, cx| agents.read(cx).focus_handle(cx).unwrap().is_focused(window));
    run(of_agents(cx), "agents-search", cx);
    assert!(of_agents(cx).actions[0].selected && field(cx), "the field has the keys");
    cx.simulate_input("nobody has this name");
    assert!(agents.read_with(cx, |a, cx| a.listed(cx)).is_empty());
    run(of_agents(cx), "agents-search", cx);
    assert!(!of_agents(cx).actions[0].selected);
    assert!(!agents.read_with(cx, |a, cx| a.listed(cx)).is_empty(), "closing it clears it");

    // Forum: how many posts, then the filter.
    let of_forum = |cx: &mut VisualTestContext| cx.update(|_, cx| ForumWidget::controls(&forum, cx));
    assert!(of_forum(cx).context.unwrap().ends_with(" posts"));
    run(of_forum(cx), "forum-show-unassigned", cx);
    run(of_forum(cx), "forum-sort-title", cx);
    run(of_forum(cx), "forum-pin", cx);
    assert!(of_forum(cx).context.unwrap().ends_with(" · Unassigned"));
    let state = cx.update(|_, cx| forum.read(cx).save_state(cx));
    assert_eq!((state["view"].as_str(), state["sort"].as_str()), (Some("unassigned"), Some("title")));
    assert!(state["forum"].is_string(), "it stays on this forum");

    // Projects.
    let of_sidebar = |cx: &mut VisualTestContext| cx.update(|_, cx| SidebarWidget::controls(&sidebar, cx));
    assert_eq!(of_sidebar(cx).context, None);
    run(of_sidebar(cx), "nav-sort-name", cx);
    run(of_sidebar(cx), "nav-show-live", cx);
    assert_eq!(of_sidebar(cx).context.as_deref(), Some("Active agents"));
    let state = cx.update(|_, cx| sidebar.read(cx).save_state(cx));
    assert_eq!((state["sort"].as_str(), state["filter"].as_str()), (Some("name"), Some("live")));
}

/// At rest a row is its big button: a click anywhere on it opens the room. Its two buttons come with the pointer and move
/// nothing, and the menu has the rest.
#[gpui::test]
fn a_row_shows_its_buttons_on_hover_and_opens_the_room(cx: &mut TestAppContext) {
    let (root, store, cx) = setup(cx);
    let agents = root.read_with(cx, |r, _| r.agents.clone());
    let opened = record_menus(cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let id = agents.read_with(cx, |a, cx| a.listed(cx)[0]);
    let places = |cx: &mut VisualTestContext| ["agent-card", "agent-details", "agent-room", "agent-action", "agent-options"].map(|s| bounds_of(cx, format!("{s}-{id}")));
    let rest = places(cx);
    let [card, details, head, action, options] = rest;
    assert!(details.right() <= head.left() && head.right() <= action.left() && action.right() <= options.left(), "{rest:?}");
    // Nothing touches the edge of the background.
    assert!(details.left() - card.left() >= gpui::px(6.) && card.right() - options.right() >= gpui::px(6.), "{rest:?}");
    cx.simulate_mouse_move(head.center(), None, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(places(cx), rest, "the pointer moves nothing");

    // The menu of the row, from its button as from a secondary click: one place for the rest.
    cx.simulate_click(options.center(), gpui::Modifiers::none());
    cx.simulate_mouse_down(head.center(), gpui::MouseButton::Right, gpui::Modifiers::none());
    assert!(opened.borrow().iter().all(|(target, _)| *target == Surface::Agent(id)) && opened.borrow().len() == 2, "{:?}", opened.borrow());

    store.update(cx, |s, cx| s.select_room(None, cx));
    cx.run_until_parked();
    let head = bounds_of(cx, format!("agent-room-{id}"));
    cx.simulate_click(gpui::point(head.right() - gpui::px(4.), head.center().y), gpui::Modifiers::none());
    cx.run_until_parked();
    let room = store.read_with(cx, |s, _| s.agents[&id].room);
    assert_eq!(store.read_with(cx, |s, _| s.selected_room), Some(room));
}
