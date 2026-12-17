//! Widget smoke tests on gpui's TestAppContext with a seeded MockSource
//! (no network, no agent turns: mock agents run on real threads which the
//! deterministic scheduler rejects, so nothing here sends messages to agents).

use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, IntoElement as _, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::*;
use mlc_ui_chat::model::{RowKind, StatusRow};
use mlc_ui_chat::{ChatTab, ChatWidget, DiffWidget, SymbolSearchWidget};
use mlc_ui_state::{AppStore, LoadState, MockOptions, MockSource};
use mlc_ui_workspace::{Widget, WidgetRegistry};
use serde_json::Value;

fn setup(cx: &mut TestAppContext) -> Entity<AppStore> {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", dir.path()) };
    std::mem::forget(dir);
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && !s.agents.is_empty());
    store
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn draw<V: 'static + gpui::Render>(cx: &mut VisualTestContext, view: &Entity<V>) {
    let view = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(900.), px(700.)), move |_, _| gpui::AnyView::from(view).into_any_element());
}

fn general_room(store: &Entity<AppStore>, cx: &mut TestAppContext) -> Room {
    store.read_with(cx, |s, _| {
        let cat = s.categories[0].id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id)
    })
}

#[gpui::test]
fn chat_widget_follows_selection_and_renders(cx: &mut TestAppContext) {
    let store = setup(cx);
    let room = general_room(&store, cx);
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
    pump(cx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));

    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::new(Value::Null, window, cx));
    vcx.run_until_parked();
    chat.read_with(vcx, |c, cx| {
        assert_eq!(c.room(), Some(room));
        assert!(c.rows().iter().any(|r| matches!(r.kind, RowKind::Header { .. })));
        assert!(c.rows().iter().any(|r| matches!(r.kind, RowKind::Part { .. })));
        assert!(!c.rows().iter().any(|r| matches!(r.kind, RowKind::Status { status: StatusRow::Streaming, .. })) || c.is_streaming(cx));
        assert_eq!(c.title(cx).as_ref(), "#general");
        assert_eq!(c.save_state(cx), Value::Null);
    });
    draw(vcx, &chat);

    // Trajectory tab renders too.
    chat.update(vcx, |c, cx| c.set_tab(ChatTab::Trajectory, cx));
    draw(vcx, &chat);
    chat.update(vcx, |c, cx| c.set_tab(ChatTab::Chat, cx));

    // Permission mode chip cycles through the store.
    let (agent, before) = store.read_with(vcx, |s, _| {
        let a = s.agent_in_room(room).unwrap();
        (a.id, a.spec.permission_mode)
    });
    chat.update(vcx, |c, cx| c.cycle_permission_mode(cx));
    vcx.run_until_parked();
    let after = store.read_with(vcx, |s, _| s.agents[&agent].spec.permission_mode);
    assert_eq!(after, mlc_ui_chat::model::next_mode(before));

    // Empty text is rejected without touching the store.
    assert!(!chat.update(vcx, |c, cx| c.send_message("   ".into(), cx)));
    draw(vcx, &chat);
}

#[gpui::test]
fn chat_widget_pinned_room_and_registry(cx: &mut TestAppContext) {
    let store = setup(cx);
    let room = general_room(&store, cx);
    let state = serde_json::json!({ "room": room });
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::new(state.clone(), window, cx));
    // Pinned widgets load history themselves (the room is not selected).
    pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
    vcx.run_until_parked();
    chat.read_with(vcx, |c, cx| {
        assert_eq!(c.room(), Some(room));
        assert!(c.rows().len() > 2);
        assert_eq!(c.save_state(cx), state);
    });
    draw(vcx, &chat);

    let kinds: Vec<String> = vcx.update(|_, cx| cx.global::<WidgetRegistry>().kinds().into_iter().map(|k| k.kind.to_string()).collect());
    for k in ["chat", "diff", "symbols"] {
        assert!(kinds.contains(&k.to_string()), "{k} not registered: {kinds:?}");
    }
}

#[gpui::test]
fn diff_widget_loads_log_and_diff(cx: &mut TestAppContext) {
    let store = setup(cx);
    let (diff, vcx) = cx.add_window_view(|window, cx| DiffWidget::new(Value::Null, window, cx));
    for _ in 0..200 {
        vcx.run_until_parked();
        if diff.read_with(vcx, |d, _| !d.diff_rows().is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    diff.read_with(vcx, |d, _| {
        assert!(d.category().is_some());
        assert!(!d.log().is_empty(), "log should be loaded");
        assert_eq!(d.selected_changeset(), d.log().first().map(|c| c.id));
        assert!(matches!(d.diff_rows().first(), Some(mlc_ui_chat::model::DiffRow::File { .. })));
    });
    draw(vcx, &diff);
    let _ = store;
}

#[gpui::test]
fn symbol_search_returns_hits(cx: &mut TestAppContext) {
    let _store = setup(cx);
    let (sym, vcx) = cx.add_window_view(|window, cx| SymbolSearchWidget::new(Value::Null, window, cx));
    vcx.run_until_parked();
    sym.update(vcx, |s, cx| s.set_query("parse", cx));
    for _ in 0..200 {
        vcx.run_until_parked();
        if sym.read_with(vcx, |s, _| !s.results().is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    sym.read_with(vcx, |s, cx| {
        assert!(!s.results().is_empty(), "expected symbol hits for `parse`");
        assert_eq!(s.query(cx), "parse");
        assert_eq!(s.save_state(cx)["query"], "parse");
    });
    draw(vcx, &sym);
}

/// A pending request that no message shows (Claude Code's AuthorizeTool asks)
/// still gets a card in the chat of the agent's room.
#[gpui::test]
fn loose_permission_requests_get_a_card(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", dir.path()) };
    std::mem::forget(dir);
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && !s.agents.is_empty());
    let agent = store.read_with(cx, |s, _| s.agents.values().next().cloned().unwrap());
    let room = agent.room;
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    let before = vcx.update(|_, cx| chat.read(cx).loose_permissions(cx).len());

    let request = PermissionRequest {
        id: PermissionId::new(),
        agent: agent.id,
        category: agent.category,
        subject: PermissionSubject::Tool { name: "WebFetch".into(), input: serde_json::json!({"url": "https://example.com"}) },
        reason: "unknown tool".into(),
        signature: "WebFetch".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
    };
    src.emit(Event::PermissionRequested(request.clone()));
    vcx.run_until_parked();
    let loose = vcx.update(|_, cx| chat.read(cx).loose_permissions(cx));
    assert_eq!(loose.len(), before + 1);
    assert!(loose.iter().any(|p| p.id == request.id));
    draw(vcx, &chat);

    src.emit(Event::PermissionResolved(PermissionRequest {
        resolution: PermissionResolution::Allowed { scope: PermissionScope::Once },
        ..request.clone()
    }));
    vcx.run_until_parked();
    let loose = vcx.update(|_, cx| chat.read(cx).loose_permissions(cx));
    assert!(!loose.iter().any(|p| p.id == request.id));
}

/// Regression: a failed send must not lose the composer's text.
#[gpui::test]
fn failed_send_restores_composer_text(cx: &mut TestAppContext) {
    let _store = setup(cx);
    // A room the source does not know: SendMessage fails.
    let room = Room::channel(ChannelId::new());
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    composer.update(vcx, |c, cx| c.set_text("a long prompt", cx));
    assert!(chat.update(vcx, |c, cx| c.send_from_composer(cx)));
    vcx.run_until_parked();
    assert_eq!(composer.read_with(vcx, |c, _| c.text().to_string()), "a long prompt");
    assert!(chat.read_with(vcx, |c, _| c.error().is_some_and(|e| e.starts_with("Send failed"))));
    draw(vcx, &chat);
}

/// Source that never connects: sends fail fast and the composer keeps its text.
struct OfflineSource {
    sends: std::sync::atomic::AtomicUsize,
}

impl mlc_ui_state::DataSource for OfflineSource {
    fn call(&self, request: Request) -> mlc_ui_state::BoxFuture<Result<Response, String>> {
        if matches!(request, Request::SendMessage { .. }) {
            self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async { Err("not connected".to_string()) })
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<mlc_ui_state::SourceEvent> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let state = mlc_ui_state::ConnectionState::Disconnected { error: "mlcd is down".into() };
        let _ = tx.unbounded_send(mlc_ui_state::SourceEvent::Connection(state));
        std::mem::forget(tx);
        rx
    }
    fn connection_state(&self) -> mlc_ui_state::ConnectionState { mlc_ui_state::ConnectionState::Disconnected { error: "mlcd is down".into() } }
    fn name(&self) -> &'static str { "offline" }
}

#[gpui::test]
fn send_while_disconnected_keeps_text_and_sends_nothing(cx: &mut TestAppContext) {
    let src = Arc::new(OfflineSource { sends: Default::default() });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        AppStore::init(src.clone(), cx)
    });
    cx.run_until_parked();
    assert!(!store.read_with(cx, |s, _| s.connection.is_connected()));
    let room = Room::channel(ChannelId::new());
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.run_until_parked();
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    composer.update(vcx, |c, cx| c.set_text("keep me", cx));
    assert!(!chat.update(vcx, |c, cx| c.send_from_composer(cx)));
    vcx.run_until_parked();
    assert_eq!(composer.read_with(vcx, |c, _| c.text().to_string()), "keep me");
    assert_eq!(src.sends.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(chat.read_with(vcx, |c, _| c.error().is_some_and(|e| e.contains("Not connected"))));
    draw(vcx, &chat);
}
