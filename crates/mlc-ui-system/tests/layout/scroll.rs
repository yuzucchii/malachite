//! The scrollers of the system widgets inside the dock, which scrolls itself when the window is smaller than the layout's
//! minimum: one wheel event moves one of them, the innermost that can move (docs/specs/scroll.md). These are the real
//! widgets in a real dock, the nested pair that made "the harness completely breaks" when the window got small.

use super::support::{self, Rig};
use super::{Scenario, endless, fixture, pump};
use gpui::{Entity, TestAppContext};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_ui_kit::test_scene::{event, pause, swipe, wheel};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::Dock;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
#[test]
fn no_raw_scroll_containers() {
    mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
}

/// The demo data (two processes that need attention, two daemons), with the source it comes from to add to it.
fn demo(cx: &mut TestAppContext) -> (MockSource, Entity<AppStore>) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_system::register(cx);
        store
    });
    pump(cx, &store, |st| st.subzero.is_connected() && st.subzero.daemons.len() >= 2 && st.subzero.attention().len() == 2);
    (src, store)
}

/// How far the dock is scrolled: where the header of its first pane is, which starts at the window's corner.
fn dock_at(rig: &mut Rig<'_>, dock: &Entity<Dock>) -> (f32, f32) {
    let pane = rig.cx.update(|_, cx| dock.read(cx).layout().pane_ids()[0].0);
    let bar = rig.region(&format!("dock-bar:{pane}")).expect("the header is drawn");
    (bar.left(), bar.top())
}

/// How far the process table is scrolled (0 at the top): the list draws only the rows in view, so any of them will do.
fn table_at(rig: &mut Rig<'_>) -> f32 {
    let list = rig.region("sz-list-box").expect("the table is drawn");
    let (ix, row) = (0..400).find_map(|ix| Some((ix, rig.region(&format!("sz-row-{ix}"))?))).expect("a row is drawn");
    row.top() - ix as f32 * row.height() - list.top()
}

/// How far the "Needs you" cards are scrolled.
fn cards_at(rig: &mut Rig<'_>) -> f32 {
    let section = rig.region("sz-attention").expect("the section is drawn");
    rig.region("sz-att-title").expect("its title is drawn").top() - section.top()
}

/// How far the daemon cards are scrolled.
fn daemons_at(rig: &mut Rig<'_>) -> f32 {
    let root = rig.region("sz-daemons").expect("the widget is drawn");
    rig.region("sz-daemons-list").expect("its list is drawn").top() - root.top()
}

/// The part of `name` that is inside the window: where a pointer over it can be.
fn visible_centre(rig: &mut Rig<'_>, name: &str, (width, height): (f32, f32)) -> (f32, f32) {
    let r = rig.region(name).unwrap_or_else(|| panic!("{name} is not drawn"));
    let (left, right) = (r.left().max(0.), r.right().min(width));
    let (top, bottom) = (r.top().max(0.), r.bottom().min(height));
    assert!(right - left > 8. && bottom - top > 8., "{} is not on screen in {width}x{height}", r.describe());
    ((left + right) / 2., (top + bottom) / 2.)
}

/// The whole life of a nested scroller, with the pointer resting on `inner`: it moves alone, it keeps the gesture when it
/// arrives at its end, and only after a pause the dock behind it takes over. Going back the inner one is first again.
fn moves_alone_then_hands_over(rig: &mut Rig<'_>, dock: &Entity<Dock>, inner: &str, window: (f32, f32), at: fn(&mut Rig<'_>) -> f32) {
    let (x, y) = visible_centre(rig, inner, window);
    let start = at(rig);
    assert_eq!(dock_at(rig, dock), (0., 0.), "{inner}: the dock starts at its corner");

    rig.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(at(rig), start - 10., "{inner}: the wheel over it scrolls it");
    assert_eq!(dock_at(rig, dock), (0., 0.), "{inner}: and not the dock behind it");

    // One long flick, far past the end of the content: the rest of it does not leak into the dock.
    let mut last = at(rig);
    for step in 0..400 {
        rig.cx.simulate_event(wheel(x, y, -25.));
        assert_eq!(dock_at(rig, dock), (0., 0.), "{inner}: step {step} of the flick reached the dock");
        last = at(rig);
    }
    assert!(last < start - 10., "{inner}: the flick went on scrolling it ({start} -> {last})");
    rig.cx.simulate_event(wheel(x, y, -25.));
    assert_eq!(at(rig), last, "{inner}: it is at its end");

    // A new gesture at the end belongs to what is behind it.
    pause(rig.cx);
    rig.cx.simulate_event(wheel(x, y, -20.));
    assert_eq!((at(rig), dock_at(rig, dock)), (last, (0., -20.)), "{inner}: after a pause at its end the dock scrolls");

    // And back: the pointer is still over it, so it moves first, alone.
    pause(rig.cx);
    rig.cx.simulate_event(wheel(x, y, 10.));
    assert_eq!((at(rig), dock_at(rig, dock)), (last + 10., (0., -20.)), "{inner}: scrolling back moves it alone");
}

/// The window is 40 px lower than the pane's minimum height (280): the dock scrolls, and so do the table and the cards.
#[gpui::test]
fn the_process_table_scrolls_alone_in_a_dock_that_scrolls(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let (mut rig, dock) = support::mount_dock(cx, "processes", state);
    rig.resize(700., 240.);
    let cards = cards_at(&mut rig);
    moves_alone_then_hands_over(&mut rig, &dock, "sz-list-box", (700., 240.), table_at);
    assert_eq!(cards_at(&mut rig), cards, "the cards beside the table never moved");
}

#[gpui::test]
fn the_needs_you_cards_scroll_alone_in_a_dock_that_scrolls(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let (mut rig, dock) = support::mount_dock(cx, "processes", state);
    rig.resize(700., 240.);
    moves_alone_then_hands_over(&mut rig, &dock, "sz-attention", (700., 240.), cards_at);
    assert_eq!(table_at(&mut rig), 0., "the table below the cards never moved");
}

#[gpui::test]
fn the_daemon_cards_scroll_alone_in_a_dock_that_scrolls(cx: &mut TestAppContext) {
    let (src, store) = demo(cx);
    src.emit(Event::Subzero(SzEvent::DaemonChanged(super::daemons::long_daemon())));
    pump(cx, &store, |st| st.subzero.daemons.len() >= 3);
    let (mut rig, dock) = support::mount_dock(cx, "daemons", Value::Null);
    // 40 px less than this pane's minimum height (240).
    rig.resize(700., 200.);
    moves_alone_then_hands_over(&mut rig, &dock, "sz-daemons", (700., 200.), daemons_at);
}

/// The window is narrower than the two panes need: a sideways swipe over a widget that only goes up and down pans the dock.
#[gpui::test]
fn a_sideways_swipe_over_the_widgets_pans_the_dock(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let (mut rig, dock) = support::mount_dock(cx, "processes", state);
    let window = (400., 600.);
    rig.resize(window.0, window.1);
    for (inner, at) in [("sz-list-box", table_at as fn(&mut Rig<'_>) -> f32), ("sz-attention", cards_at)] {
        let (x, y) = visible_centre(&mut rig, inner, window);
        let (before, dock_before) = (at(&mut rig), dock_at(&mut rig, &dock));
        rig.cx.simulate_event(swipe(x, y, -20.));
        assert_eq!(dock_at(&mut rig, &dock), (dock_before.0 - 20., 0.), "{inner}: the swipe pans the dock");
        assert_eq!(at(&mut rig), before, "{inner}: and does not move the widget");
        pause(rig.cx);
        // The wheel still scrolls the widget and leaves the dock where it is.
        rig.cx.simulate_event(wheel(x, y, -10.));
        assert_eq!((at(&mut rig), dock_at(&mut rig, &dock)), (before - 10., (dock_before.0 - 20., 0.)), "{inner}");
        pause(rig.cx);
        rig.cx.simulate_event(swipe(x, y, 20.));
        assert_eq!(dock_at(&mut rig, &dock), dock_before, "{inner}: back");
        pause(rig.cx);
    }
}

/// A slow scroll down the process table that starts with a pixel to the side, in a window too narrow for the dock.
#[gpui::test]
fn a_scroll_that_starts_with_a_pixel_to_the_side_scrolls_the_table(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let (mut rig, dock) = support::mount_dock(cx, "processes", state);
    rig.resize(400., 500.);
    let (x, y) = visible_centre(&mut rig, "sz-list-box", (400., 500.));
    rig.cx.simulate_event(event(x, y, -1., 0., gpui::TouchPhase::Started));
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(3));
        rig.cx.simulate_event(event(x, y, 0., -4., gpui::TouchPhase::Moved));
    }
    let (table, dock) = (table_at(&mut rig), dock_at(&mut rig, &dock));
    assert!(table <= -56. && dock.0 >= -2., "the table is at {table}, the dock at {dock:?}");
}

/// A widget that fills the dock, and one that comes back from it, is drawn in another place of the tree. It keeps its
/// scroll position: the handles live in the widgets, not under the path of the element.
#[gpui::test]
fn a_widget_keeps_its_place_when_it_fills_the_dock_and_comes_back(cx: &mut TestAppContext) {
    type At = fn(&mut Rig<'_>) -> f32;
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let cases: [(&str, &str, At, f32); 3] = [
        ("processes", "sz-list-box", table_at, 420.),
        ("processes", "sz-attention", cards_at, 420.),
        ("daemons", "sz-daemons", daemons_at, 240.),
    ];
    for (kind, inner, at, height) in cases {
        let (mut rig, dock) = support::mount_dock(cx, kind, state.clone());
        rig.resize(700., height);
        let start = at(&mut rig);
        let (x, y) = visible_centre(&mut rig, inner, (700., height));
        rig.cx.simulate_event(wheel(x, y, -15.));
        assert_eq!(at(&mut rig), start - 15., "{inner}: scrolled");
        let pane = rig.cx.update(|_, cx| dock.read(cx).layout().pane_ids()[0]);
        for place in ["fills the dock", "is back"] {
            rig.cx.update(|_, cx| dock.update(cx, |d, cx| d.toggle_maximize(pane, cx)));
            rig.cx.run_until_parked();
            assert_eq!(at(&mut rig), start - 15., "{inner}: the widget {place}");
        }
    }
}

/// "Needs you" goes away with its last card. When something needs you again the section starts at its title, wherever the
/// old one was scrolled to.
#[gpui::test]
fn new_cards_start_at_the_title(cx: &mut TestAppContext) {
    let (src, store) = demo(cx);
    let waiting = |st: &AppStore| st.subzero.attention().iter().map(|p| p.key).collect::<Vec<ProcKey>>();
    let (mut rig, _dock) = support::mount_dock(cx, "processes", Value::Null);
    rig.resize(700., 420.);
    let (x, y) = visible_centre(&mut rig, "sz-attention", (700., 420.));
    rig.cx.simulate_event(wheel(x, y, -60.));
    assert_eq!(cards_at(&mut rig), -60., "scrolled away from its title");

    let settle = |rig: &mut Rig<'_>, count: usize| {
        for _ in 0..400 {
            rig.cx.run_until_parked();
            if rig.cx.update(|_, cx| waiting(store.read(cx)).len()) == count {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("never {count} processes that need attention");
    };
    rig.cx.update(|_, cx| {
        for key in waiting(store.read(cx)) {
            store.update(cx, |s, cx| s.sz_ack(key, cx)).detach();
        }
    });
    settle(&mut rig, 0);
    assert!(rig.region("sz-attention").is_none(), "nothing needs you: no section");
    for n in 0..3 {
        src.emit(Event::Subzero(SzEvent::ProcStarted(endless(n))));
    }
    settle(&mut rig, 3);
    assert_eq!(cards_at(&mut rig), 0., "the new section starts at its title");
}
