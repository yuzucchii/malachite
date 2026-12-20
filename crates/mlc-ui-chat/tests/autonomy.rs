//! Goals, nudges and deadlines in the chat (docs/specs/autonomy.md §3.7, §5.5), laid out offscreen on gpui's
//! VisualTestContext against the showcase MockSource: Quill has a goal (4 nudges, the last one in its room), Atlas a
//! nudge every 10 minutes and Bolt a permission that the harness answers in 27 minutes. No screen capture.

use std::sync::Arc;
use std::time::Duration;

use gpui::{AnyView, AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement as _, Pixels, Render, Styled as _, TestAppContext, VisualTestContext, Window, div, px, size};
use mlc_protocol::watch::WatchState;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::{AUTONOMY_CARD_SELECTOR, AUTONOMY_PAUSE_SELECTOR, GOAL_CHIP_SELECTOR, NUDGE_CHIP_SELECTOR};
use mlc_ui_chat::{DEADLINE_SELECTOR, NUDGE_ROW_SELECTOR, WAIT_FOR_ME_SELECTOR};
use mlc_ui_state::{AppStore, MockOptions, MockSeed, MockSource};
use mlc_ui_workspace::Widget as _;

const TOOLBAR_H: f32 = 36.;
const WIDTH: f32 = 1000.;

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-autonomy-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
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

fn connect(cx: &mut TestAppContext) -> Entity<AppStore> {
    set_test_home();
    let mock = MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, ..MockOptions::default() }, MockSeed::Showcase);
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(mock), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| s.autonomy.loaded && !s.permissions.is_empty() && s.agents.values().any(|a| a.spec.name == "Bolt"));
    store
}

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).cloned().unwrap_or_else(|| panic!("no {name}")))
}

/// The chat and its tab-strip toolbar, as the dock shows them.
struct Host {
    chat: Entity<ChatWidget>,
    toolbar: AnyView,
}

impl Render for Host {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().h(px(TOOLBAR_H)).flex().justify_end().child(self.toolbar.clone()))
            .child(div().flex_1().min_h_0().child(self.chat.clone()))
    }
}

fn open(cx: &mut TestAppContext, room: Room) -> (Entity<ChatWidget>, &mut VisualTestContext) {
    let (host, vcx) = cx.add_window_view(|window, cx| {
        let chat = cx.new(|cx| ChatWidget::for_room(room, window, cx));
        let toolbar = chat.read(cx).toolbar().expect("the chat has a toolbar");
        Host { chat, toolbar }
    });
    vcx.simulate_resize(size(px(WIDTH), px(900.)));
    vcx.run_until_parked();
    let chat = host.read_with(vcx, |h, _| h.chat.clone());
    (chat, vcx)
}

fn refresh(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
    refresh(cx);
    cx.debug_bounds(selector)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(b.center(), Modifiers::default());
    cx.run_until_parked();
}

fn settle(vcx: &mut VisualTestContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        vcx.run_until_parked();
        if store.read_with(vcx, |s, _| done(s)) {
            refresh(vcx);
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store never reached the expected state");
}

#[gpui::test]
fn the_goal_chip_sits_in_the_header_and_opens_its_card(cx: &mut TestAppContext) {
    let store = connect(cx);
    let quill = agent(&store, cx, "Quill");
    let (chat, vcx) = open(cx, quill.room);
    let chip = bounds(vcx, GOAL_CHIP_SELECTOR).expect("Quill's goal chip is drawn");
    assert!(chip.origin.y >= px(0.) && chip.bottom() <= px(TOOLBAR_H), "inside the header: {chip:?}");
    assert!(chip.size.width > px(60.) && chip.size.width <= px(262.), "cut to its width: {chip:?}");
    assert!(chip.right() <= px(WIDTH), "{chip:?}");
    assert!(bounds(vcx, NUDGE_CHIP_SELECTOR).is_none(), "Quill has no timed nudge");
    let texts = vcx.read(|cx| chat.read(cx).autonomy_chips(mlc_protocol::now_ms(), cx));
    assert!(texts[0].text.starts_with("Goal: finish the xargs-aware parser"), "{texts:?}");
    // The goal nudge shows as one compact row in the room.
    let row = bounds(vcx, NUDGE_ROW_SELECTOR).expect("the nudge row is drawn");
    assert!(row.size.height < px(40.), "one line: {row:?}");

    // The card: in the window, below the header, with Pause.
    click(vcx, GOAL_CHIP_SELECTOR);
    let card = bounds(vcx, AUTONOMY_CARD_SELECTOR).expect("the card opens");
    assert!(card.origin.x >= px(0.) && card.right() <= px(WIDTH) && card.origin.y >= chip.origin.y, "{card:?}");
    let goal = store.read_with(vcx, |s, _| s.goal_of(quill.id).unwrap().id);
    click(vcx, AUTONOMY_PAUSE_SELECTOR);
    settle(vcx, &store, |s| matches!(s.watch(goal).map(|w| &w.state), Some(WatchState::Paused { .. })));
    let texts = vcx.read(|cx| chat.read(cx).autonomy_chips(mlc_protocol::now_ms(), cx));
    assert!(texts[0].is_paused(), "{texts:?}");
    assert!(bounds(vcx, GOAL_CHIP_SELECTOR).is_some());
}

#[gpui::test]
fn the_nudge_chip_shows_next_to_the_status(cx: &mut TestAppContext) {
    let store = connect(cx);
    let atlas = agent(&store, cx, "Atlas");
    let (chat, vcx) = open(cx, atlas.room);
    let chip = bounds(vcx, NUDGE_CHIP_SELECTOR).expect("Atlas's nudge chip is drawn");
    assert!(chip.bottom() <= px(TOOLBAR_H) && chip.right() <= px(WIDTH), "{chip:?}");
    let texts = vcx.read(|cx| chat.read(cx).autonomy_chips(mlc_protocol::now_ms(), cx));
    assert!(texts[0].text.starts_with("Nudged every 10 min · next"), "{texts:?}");
}

#[gpui::test]
fn the_timeout_chip_counts_down_and_wait_for_me_removes_it(cx: &mut TestAppContext) {
    let store = connect(cx);
    let bolt = agent(&store, cx, "Bolt");
    let (_chat, vcx) = open(cx, bolt.room);
    let chip = bounds(vcx, DEADLINE_SELECTOR).expect("the deadline chip is drawn on Bolt's card");
    let wait = bounds(vcx, WAIT_FOR_ME_SELECTOR).expect("Wait for me is next to it");
    assert!(chip.size.width > px(150.) && chip.right() <= px(WIDTH), "{chip:?}");
    assert!(wait.origin.x >= chip.right() - px(1.) || wait.origin.y >= chip.bottom() - px(1.), "after the chip: {chip:?} {wait:?}");
    assert!((wait.center().y - chip.center().y).abs() < px(12.), "on the chip's line: {chip:?} {wait:?}");
    let perm = store.read_with(vcx, |s, _| s.permissions.values().find(|p| p.agent == bolt.id && p.deadline_ms.is_some()).map(|p| p.id).expect("a card with a deadline"));

    click(vcx, WAIT_FOR_ME_SELECTOR);
    settle(vcx, &store, |s| s.permissions.get(&perm).is_some_and(|p| p.deadline_ms.is_none()));
    assert!(bounds(vcx, WAIT_FOR_ME_SELECTOR).is_none(), "no deadline, no Wait for me");
    // The recommendation stays, without a time.
    assert!(bounds(vcx, DEADLINE_SELECTOR).is_some(), "Recommended: Allow once stays");
}
