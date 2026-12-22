//! The chat around the transcript, drawn in a test window: "Jump to latest"
//! without a notification storm, and the tab-strip toolbar for an agent
//! whose task is finished. Seeded MockSource; no agent runs a turn.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyView, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, ScrollDelta, ScrollEvent, Styled as _, TestAppContext,
    VisualTestContext, Window, div, point, px, size,
};
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::JUMP_SELECTOR;
use mlc_ui_state::{AppStore, LoadState, MockOptions, MockSource, QueueMode};
use mlc_ui_workspace::Widget as _;

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, MockSource) {
    set_test_home();
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    (store, src)
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store never reached the expected state");
}

fn general(store: &Entity<AppStore>, cx: &mut TestAppContext) -> Room {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id)
    })
}

fn draw(cx: &mut VisualTestContext, view: &Entity<ChatWidget>, w: f32, h: f32) {
    let view = view.clone();
    cx.draw(point(px(0.), px(0.)), size(px(w), px(h)), move |_, _| AnyView::from(view).into_any_element());
    cx.run_until_parked();
}

/// Scrolling up shows "Jump to latest"; the chat is notified for the scroll
/// itself (GPUI's list does that) and once for the pill, and an idle chat
/// redraws without notifying itself again.
#[gpui::test]
fn jump_to_latest_appears_when_scrolled_up(cx: &mut TestAppContext) {
    let (store, src) = setup(cx);
    let room = general(&store, cx);
    let category = store.read_with(cx, |s, _| s.category_of_room(room).unwrap());
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
    let before = store.read_with(vcx, |s, _| s.messages(room).len());
    for i in 0..30 {
        src.emit(Event::MessageCreated(Message {
            id: MessageId::new(),
            category,
            room,
            author: Author::Human,
            created_ms: now_ms(),
            parts: vec![Part::Text { text: format!("note {i}\n\nwith a second paragraph") }],
            status: MessageStatus::Complete,
            place: Default::default(),
        }));
    }
    pump(vcx, &store, |s| s.messages(room).len() >= before + 30);
    let (w, h) = (700., 420.);
    vcx.simulate_resize(size(px(w), px(h)));
    draw(vcx, &chat, w, h);
    draw(vcx, &chat, w, h);
    assert!(vcx.debug_bounds(JUMP_SELECTOR).is_none(), "at the end: no pill");

    let notified = Rc::new(Cell::new(0usize));
    let seen = notified.clone();
    let _watch = vcx.update(|_, cx| cx.observe(&chat, move |_, _| seen.set(seen.get() + 1)));
    for _ in 0..3 {
        draw(vcx, &chat, w, h);
    }
    assert_eq!(notified.get(), 0, "an idle chat never notifies itself");

    let wheel = 4;
    for _ in 0..wheel {
        vcx.simulate_event(ScrollEvent {
            position: point(px(w / 2.), px(60.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(500.))),
            ..Default::default()
        });
        draw(vcx, &chat, w, h);
    }
    draw(vcx, &chat, w, h);
    assert!(vcx.debug_bounds(JUMP_SELECTOR).is_some(), "away from the end: the pill");
    // One per wheel event (GPUI's list), one for the pill, at most two for
    // an older page arriving at the top.
    let during = notified.get();
    assert!(during <= wheel + 3, "{during} notifications for {wheel} wheel events");
    for _ in 0..3 {
        draw(vcx, &chat, w, h);
    }
    assert_eq!(notified.get(), during, "no notifications once the scroll stopped");

    let pill = vcx.debug_bounds(JUMP_SELECTOR).unwrap();
    vcx.simulate_click(pill.center(), gpui::Modifiers::default());
    draw(vcx, &chat, w, h);
    assert!(vcx.debug_bounds(JUMP_SELECTOR).is_none(), "following the tail again");
}

/// The chat and its tab-strip toolbar, as the dock shows them.
struct Host {
    chat: Entity<ChatWidget>,
    toolbar: AnyView,
}

impl Render for Host {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().flex_col().child(div().h(px(36.)).flex().child(self.toolbar.clone())).child(div().flex_1().child(self.chat.clone()))
    }
}

/// A finished agent reads "Finished" (offline dot) in the toolbar, isn't
/// busy, and stops being the recipient the model picker edits.
#[gpui::test]
fn toolbar_shows_finished_agents(cx: &mut TestAppContext) {
    let (store, src) = setup(cx);
    let room = general(&store, cx);
    let atlas = store.read_with(cx, |s, _| s.agent_in_room(room).unwrap().clone());
    let (host, vcx) = cx.add_window_view(|window, cx| {
        let chat = cx.new(|cx| ChatWidget::for_room(room, window, cx));
        let toolbar = chat.read(cx).toolbar().expect("the chat has a toolbar");
        Host { chat, toolbar }
    });
    vcx.simulate_resize(size(px(1000.), px(800.)));
    pump(vcx, &store, |s| s.history(room).is_some_and(|h| h.load == LoadState::Loaded));
    let chat = host.read_with(vcx, |h, _| h.chat.clone());

    // By agent, to Atlas: the card's model trigger edits Atlas.
    chat.update(vcx, |c, cx| c.set_delivery_mode(QueueMode::ByAgent, cx));
    assert_eq!(chat.read_with(vcx, |c, _| c.delivery_route()), (QueueMode::ByAgent, vec![atlas.id]));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("model-picker").is_some());
    assert!(vcx.debug_bounds("chat-status-finished").is_none(), "an idle agent shows no status");

    src.emit(Event::AgentUpserted(AgentInfo { state: AgentState::Finished { summary: "Added --json".into() }, ..atlas.clone() }));
    pump(vcx, &store, |s| matches!(s.agents[&atlas.id].state, AgentState::Finished { .. }));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("chat-status-finished").is_some(), "the toolbar reads Finished");
    assert!(!chat.read_with(vcx, |c, cx| c.is_streaming(cx)), "a finished agent isn't busy");
    assert!(vcx.debug_bounds("model-picker").is_none(), "a finished recipient is no longer edited");
    assert!(vcx.debug_bounds("recipients").is_some(), "the card asks for a recipient instead");

    // Busy again: the toolbar follows.
    src.emit(Event::AgentUpserted(AgentInfo { state: AgentState::AwaitingPermission { request: PermissionId::new() }, ..atlas }));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("chat-status-finished").is_none());
    assert!(vcx.debug_bounds("chat-status-review").is_some(), "waiting for approval reads Review");
}
