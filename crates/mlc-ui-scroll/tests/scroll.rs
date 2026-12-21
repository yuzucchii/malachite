//! Scroll arbitration, end to end through GPUI's own input path: `simulate_event(ScrollEvent)` into real windows,
//! with the virtual clock. The pure latch rules are unit-tested in `src/latch.rs`.
use std::{cell::Cell, rc::Rc, time::Duration};

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, FollowMode, IntoElement, ListAlignment, ListOffset, ListState, Modifiers,
    Pixels, Point, Render, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext, TouchPhase, UniformListScrollHandle,
    VisualTestContext, Window, div, list, point, prelude::*, px, uniform_list,
};
use mlc_ui_scroll::{LATCH_GAP, ListScrollExt, ScrollExt, ScrollGuard, ScrollProbe, UniformListScrollExt};

// ── Harness ──────────────────────────────────────────────────────────────────────────────────────────────

type Build = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

/// A window whose content is whatever the closure builds each frame.
struct Scene {
    build: Build,
}

impl Render for Scene {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        (self.build)(window, cx)
    }
}

fn open(cx: &mut TestAppContext, build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> (Entity<Scene>, &mut VisualTestContext) {
    let (scene, cx) = cx.add_window_view(|_, _| Scene { build: Rc::new(build) });
    cx.run_until_parked();
    (scene, cx)
}

/// Draws the scene again (after handles were moved by hand, so hit-testing sees the new layout).
fn redraw(cx: &mut VisualTestContext, scene: &Entity<Scene>) {
    scene.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

fn event(px_: f32, py: f32, dx: f32, dy: f32, phase: TouchPhase) -> ScrollEvent {
    ScrollEvent {
        position: point(px(px_), px(py)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::none(),
        touch_phase: phase,
        ..Default::default()
    }
}

/// A vertical trackpad / wheel step at (x, y).
fn wheel(x: f32, y: f32, dy: f32) -> ScrollEvent {
    event(x, y, 0., dy, TouchPhase::Moved)
}

/// One notch of a mouse wheel (line deltas, not precise).
fn notch(x: f32, y: f32, lines: f32) -> ScrollEvent {
    ScrollEvent { position: point(px(x), px(y)), delta: ScrollDelta::Lines(point(0., lines)), ..Default::default() }
}

fn y(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().y)
}

fn x(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().x)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn sleep(cx: &mut VisualTestContext, d: Duration) {
    cx.executor().advance_clock(d);
}

/// GPUI's own vertical scroll, set through the style: the controls below need the plain thing, and setting the style
/// is what `overflow_y_scroll()` does (so the lint that bans the method has nothing to flag in this file).
fn plain_scroll_y<E: Styled>(mut element: E) -> E {
    element.style().overflow.y = Some(gpui::Overflow::Scroll);
    element
}

fn at(handle: &ScrollHandle, dx: f32, dy: f32) {
    handle.set_offset(point(px(dx), px(dy)));
}

/// `outer` (300x300) holds a 50 px spacer, `inner` (100 tall, `inner_content` of content) and an 800 px spacer.
/// The inner box covers y 50..150.
fn nested(outer: &ScrollHandle, inner: &ScrollHandle, inner_content: f32) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (outer, inner) = (outer.clone(), inner.clone());
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&outer)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_y("inner").track_scroll(&inner).child(div().h(px(inner_content))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

const OVER_INNER: (f32, f32) = (10., 100.);
const OVER_OUTER_ONLY: (f32, f32) = (10., 20.);

// ── Ownership and chaining (B1, B2) ───────────────────────────────────────────────────────────────────────

#[gpui::test]
fn the_inner_container_moves_and_the_outer_does_not(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&inner), -30.);
    assert_eq!(y(&outer), 0.);
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-60., 0.));
}

#[gpui::test]
fn the_outer_container_alone_moves_when_the_pointer_is_not_over_the_inner_one(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    cx.simulate_event(wheel(OVER_OUTER_ONLY.0, OVER_OUTER_ONLY.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (0., -30.));
}

#[gpui::test]
fn an_inner_container_at_its_end_chains_the_event_to_the_outer_one(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, nested(&outer, &inner, 500.));
    // Scrolling down at the bottom of the inner box.
    at(&inner, 0., -400.);
    redraw(cx, &scene);
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-400., -30.));
}

#[gpui::test]
fn an_inner_container_at_its_start_chains_upwards_too(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, nested(&outer, &inner, 500.));
    at(&outer, 0., -100.);
    redraw(cx, &scene);
    // The inner box now covers y -50..50 of the window: aim at its visible part.
    cx.simulate_event(wheel(10., 20., 30.));
    assert_eq!((y(&inner), y(&outer)), (0., -70.));
}

#[gpui::test]
fn content_that_does_not_overflow_does_not_take_the_event(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    // The inner content (80) is shorter than its box (100).
    let (_, cx) = open(cx, nested(&outer, &inner, 80.));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (0., -30.));
}

#[gpui::test]
fn a_mouse_wheel_notch_is_arbitrated_like_a_trackpad_step(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    cx.simulate_event(notch(OVER_INNER.0, OVER_INNER.1, -1.));
    assert!(y(&inner) < 0., "the inner box scrolls for a wheel notch");
    assert_eq!(y(&outer), 0.);
}

#[gpui::test]
fn the_control_without_the_guard_scrolls_both(cx: &mut TestAppContext) {
    // The same scene with GPUI's own overflow: the bug this crate exists for.
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, i) = (outer.clone(), inner.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                plain_scroll_y(div().id("outer").size(px(300.)))
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(plain_scroll_y(div().id("inner").w_full().h(px(100.))).track_scroll(&i).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-30., -30.), "plain GPUI moves both");
}

#[gpui::test]
fn an_unwrapped_inner_scroller_is_not_arbitrated_the_documented_limit(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, i) = (outer.clone(), inner.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(plain_scroll_y(div().id("inner").w_full().h(px(100.))).track_scroll(&i).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-30., -30.), "only wrapped containers take part");
}

#[gpui::test]
fn a_wrapped_inner_scroller_already_protects_an_unwrapped_outer_one(cx: &mut TestAppContext) {
    // Migrating the inner containers first is enough to stop them from moving the page behind them.
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, i) = (outer.clone(), inner.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                plain_scroll_y(div().id("outer").size(px(300.)))
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_y("inner").track_scroll(&i).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-30., 0.));
}

// ── Axes ─────────────────────────────────────────────────────────────────────────────────────────────────

/// `outer` scrolls vertically (300x300). Inside it, y 50..90, a 300 wide box with 900 of content that scrolls
/// along x (`strip`).
fn page_with_strip(outer: &ScrollHandle, strip: &ScrollHandle, wheel_pans: bool) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (outer, strip) = (outer.clone(), strip.clone());
    move |_, _| {
        let mut area = div().w_full().h(px(40.)).scroll_x("strip");
        if wheel_pans {
            area = area.wheel_pans();
        }
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&outer)
                    .child(div().h(px(50.)))
                    .child(area.track_scroll(&strip).child(div().w(px(900.)).h(px(40.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

const OVER_STRIP: (f32, f32) = (10., 70.);

#[gpui::test]
fn an_x_only_container_lets_a_vertical_wheel_reach_the_outer_one(cx: &mut TestAppContext) {
    let (outer, strip) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, page_with_strip(&outer, &strip, false));
    cx.simulate_event(wheel(OVER_STRIP.0, OVER_STRIP.1, -30.));
    assert_eq!((x(&strip), y(&outer)), (0., -30.));
    cx.simulate_event(notch(OVER_STRIP.0, OVER_STRIP.1, -1.));
    assert_eq!(x(&strip), 0., "a wheel notch does not pan an X-only box either");
    assert!(y(&outer) < -30.);
}

#[gpui::test]
fn an_x_only_container_takes_horizontal_input_and_the_outer_one_does_not_move(cx: &mut TestAppContext) {
    let (outer, strip) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, page_with_strip(&outer, &strip, false));
    cx.simulate_event(event(OVER_STRIP.0, OVER_STRIP.1, -40., 0., TouchPhase::Started));
    assert_eq!((x(&strip), y(&outer)), (-40., 0.));
}

#[gpui::test]
fn a_diagonal_event_goes_to_the_axis_that_dominates_it(cx: &mut TestAppContext) {
    let (outer, strip) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, page_with_strip(&outer, &strip, false));
    // Mostly horizontal: the strip pans, the page stays.
    cx.simulate_event(event(OVER_STRIP.0, OVER_STRIP.1, -40., -10., TouchPhase::Started));
    assert_eq!((x(&strip), y(&outer)), (-40., 0.));
    // Mostly vertical (a new gesture): the strip does not move and the page does.
    cx.simulate_event(event(OVER_STRIP.0, OVER_STRIP.1, -4., -30., TouchPhase::Started));
    assert_eq!((x(&strip), y(&outer)), (-40., -30.));
}

#[gpui::test]
fn wheel_pans_lets_a_vertical_wheel_pan_a_strip_and_chains_at_its_end(cx: &mut TestAppContext) {
    let (outer, strip) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, page_with_strip(&outer, &strip, true));
    cx.simulate_event(wheel(OVER_STRIP.0, OVER_STRIP.1, -30.));
    assert_eq!((x(&strip), y(&outer)), (-30., 0.), "the vertical wheel pans the strip, the page stays");
    // At the end of the strip the wheel goes on to the page (after the latch of the gesture is over).
    at(&strip, -600., 0.);
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(OVER_STRIP.0, OVER_STRIP.1, -30.));
    assert_eq!((x(&strip), y(&outer)), (-600., -30.));
}

#[gpui::test]
fn a_container_with_both_axes_moves_on_each_and_chains_per_event(cx: &mut TestAppContext) {
    let (outer, both) = (ScrollHandle::new(), ScrollHandle::new());
    let (o, b) = (outer.clone(), both.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_xy("both").track_scroll(&b).child(div().size(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((y(&both), y(&outer)), (-30., 0.));
    cx.simulate_event(event(10., 100., -25., 0., TouchPhase::Started));
    assert_eq!((x(&both), y(&outer)), (-25., 0.));
}

#[gpui::test]
fn scroll_axes_with_no_axis_is_a_plain_container_and_takes_no_part(cx: &mut TestAppContext) {
    let outer = ScrollHandle::new();
    let o = outer.clone();
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_axes("inert", false, false).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer), -30., "nothing scrolls inside it, so the page does");
}

// ── Three levels, siblings ───────────────────────────────────────────────────────────────────────────────

/// a (300x300) > [50 spacer, b (200 tall) > [30 spacer, c (80 tall, content 400), 600 spacer], 800 spacer].
/// c covers y 80..160 of the window; b covers y 50..250.
fn three_levels(a: &ScrollHandle, b: &ScrollHandle, c: &ScrollHandle) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (a, b, c) = (a.clone(), b.clone(), c.clone());
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("a")
                    .track_scroll(&a)
                    .child(div().h(px(50.)))
                    .child(
                        div()
                            .w_full()
                            .h(px(200.))
                            .scroll_y("b")
                            .track_scroll(&b)
                            .child(div().h(px(30.)))
                            .child(div().w_full().h(px(80.)).scroll_y("c").track_scroll(&c).child(div().h(px(400.))))
                            .child(div().h(px(600.))),
                    )
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

#[gpui::test]
fn with_three_levels_only_the_innermost_moves_and_the_end_of_each_chains_one_level(cx: &mut TestAppContext) {
    let (a, b, c) = (ScrollHandle::new(), ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, three_levels(&a, &b, &c));
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((y(&a), y(&b), y(&c)), (0., 0., -30.));

    // c at its end: b takes the next gesture.
    at(&c, 0., -320.);
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((y(&a), y(&b), y(&c)), (0., -30., -320.));

    // b at its end too (30 + 80 + 600 of content in 200): a takes it.
    at(&b, 0., -510.);
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((y(&a), y(&b)), (-30., -510.));
}

fn page_with_two_boxes(
    page: &ScrollHandle,
    left: &ScrollHandle,
    right: &ScrollHandle,
    left_content: f32,
) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (p, l, r) = (page.clone(), left.clone(), right.clone());
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("page")
                    .track_scroll(&p)
                    .child(
                        div()
                            .flex()
                            .child(div().w(px(150.)).h(px(100.)).scroll_y("left").track_scroll(&l).child(div().h(px(left_content))))
                            .child(div().w(px(150.)).h(px(100.)).scroll_y("right").track_scroll(&r).child(div().h(px(500.)))),
                    )
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

#[gpui::test]
fn sibling_containers_scroll_independently(cx: &mut TestAppContext) {
    let (page, left, right) = (ScrollHandle::new(), ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, page_with_two_boxes(&page, &left, &right, 500.));
    cx.simulate_event(wheel(20., 50., -30.));
    assert_eq!((y(&left), y(&right), y(&page)), (-30., 0., 0.));
    cx.simulate_event(wheel(200., 50., -20.));
    assert_eq!((y(&left), y(&right), y(&page)), (-30., -20., 0.), "the pointer is over the other one now");
}

// ── The latch (B3) ───────────────────────────────────────────────────────────────────────────────────────

/// `nested` with an inner box that can only scroll 40 px, already scrolled to its end by two consumed events.
fn at_the_end_of_a_gesture(cx: &mut TestAppContext) -> (ScrollHandle, ScrollHandle, Entity<Scene>, &mut VisualTestContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, nested(&outer, &inner, 140.));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    sleep(cx, ms(10));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-40., 0.), "the box scrolled to its end, the page stayed");
    sleep(cx, ms(10));
    (outer, inner, scene, cx)
}

#[gpui::test]
fn the_owner_swallows_the_rest_of_the_gesture_at_its_limit_and_lets_go_after_the_gap(cx: &mut TestAppContext) {
    let (outer, inner, _scene, cx) = at_the_end_of_a_gesture(cx);
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer), 0., "swallowed: the momentum does not leak into the page");
    // Each swallowed event renews the latch, so a long tail stays swallowed.
    for _ in 0..20 {
        sleep(cx, ms(16));
        cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -3.));
    }
    assert_eq!((y(&inner), y(&outer)), (-40., 0.));
    // The last event was handled just now: one millisecond short of the gap is still the same gesture.
    sleep(cx, LATCH_GAP - ms(1));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer), 0.);
    // A whole gap of silence: a new gesture, and the box is at its end, so the page takes it.
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-40., -30.));
}

#[gpui::test]
fn a_new_gesture_releases_the_latch_at_once(cx: &mut TestAppContext) {
    let (outer, inner, _scene, cx) = at_the_end_of_a_gesture(cx);
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer), 0.);
    sleep(cx, ms(5));
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., -30., TouchPhase::Started));
    assert_eq!((y(&inner), y(&outer)), (-40., -30.), "Started: the fingers came down again, nothing is latched");
}

#[gpui::test]
fn the_end_of_the_fingers_does_not_release_the_latch_because_the_momentum_follows(cx: &mut TestAppContext) {
    let (outer, inner, _scene, cx) = at_the_end_of_a_gesture(cx);
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., 0., TouchPhase::Ended));
    sleep(cx, ms(16));
    for _ in 0..10 {
        cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -20.)); // momentum: plain Moved events after Ended
        sleep(cx, ms(16));
    }
    assert_eq!((y(&inner), y(&outer)), (-40., 0.));
}

#[gpui::test]
fn a_cancelled_gesture_releases_the_latch(cx: &mut TestAppContext) {
    let (outer, _inner, _scene, cx) = at_the_end_of_a_gesture(cx);
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., 0., TouchPhase::Cancelled));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer), -30.);
}

#[gpui::test]
fn the_latch_is_ignored_when_the_pointer_is_elsewhere(cx: &mut TestAppContext) {
    let (page, left, right) = (ScrollHandle::new(), ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, page_with_two_boxes(&page, &left, &right, 140.));
    // The left box scrolls to its end (40) and owns the gesture...
    cx.simulate_event(wheel(20., 50., -40.));
    sleep(cx, ms(10));
    cx.simulate_event(wheel(20., 50., -40.));
    assert_eq!((y(&left), y(&page)), (-40., 0.));
    // ...the pointer slides over the right box within the gap: that one scrolls, and the left one let go.
    sleep(cx, ms(10));
    cx.simulate_event(wheel(200., 50., -20.));
    assert_eq!((y(&right), y(&left), y(&page)), (-20., -40., 0.));
    // Back over the left box, still within the gap of the last event: it is no longer latched, it cannot move,
    // so the page takes the event.
    sleep(cx, ms(10));
    cx.simulate_event(wheel(20., 50., -30.));
    assert_eq!((y(&left), y(&page)), (-40., -30.));
}

#[gpui::test]
fn the_latch_ends_when_the_pointer_leaves_the_owner_even_if_nothing_else_scrolls(cx: &mut TestAppContext) {
    let (outer, inner, _scene, cx) = at_the_end_of_a_gesture(cx);
    // The pointer slides off the box onto the page, which is at its top and cannot move up: nobody consumes it.
    cx.simulate_event(wheel(OVER_OUTER_ONLY.0, OVER_OUTER_ONLY.1, 30.));
    assert_eq!((y(&inner), y(&outer)), (-40., 0.));
    // Back onto the box within the gap: the latch was let go, the box cannot move, the page takes the event.
    sleep(cx, ms(10));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-40., -30.));
}

#[gpui::test]
fn a_whole_trackpad_flick_never_leaks_into_the_page_and_the_next_swipe_chains(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, nested(&outer, &inner, 140.));
    // Fingers down, a fast drag that runs the box to its end (40 px) in the second event.
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., -2., TouchPhase::Started));
    for _ in 0..8 {
        sleep(cx, ms(8));
        cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
        assert_eq!(y(&outer), 0.);
    }
    // Fingers up, then 700 ms of momentum with a decaying delta, the application re-rendering all the while.
    sleep(cx, ms(8));
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., 0., TouchPhase::Ended));
    let mut delta = 40.;
    for frame in 0..44 {
        sleep(cx, ms(16));
        delta *= 0.92;
        cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -delta));
        if frame % 5 == 0 {
            redraw(cx, &scene);
        }
        assert_eq!((y(&inner), y(&outer)), (-40., 0.), "frame {frame}: the momentum leaked");
    }
    // The next swipe starts a new gesture: it chains to the page at once.
    sleep(cx, ms(300));
    cx.simulate_event(event(OVER_INNER.0, OVER_INNER.1, 0., -20., TouchPhase::Started));
    assert_eq!((y(&inner), y(&outer)), (-40., -20.));
}

// A flick on the page with the pointer parked: the page scrolls and boxes pass under the pointer.
//
// `PARKED` is above the inner box (y 50..150) of `nested(..)`; every event scrolls the page by 30, so from the
// second event on the box is under the pointer. The page must keep the gesture it started.
const PARKED: (f32, f32) = OVER_OUTER_ONLY;

fn flick(cx: &mut VisualTestContext, steps: usize) {
    for _ in 0..steps {
        cx.simulate_event(wheel(PARKED.0, PARKED.1, -30.));
        sleep(cx, ms(16));
    }
}

#[gpui::test]
fn content_that_passes_under_a_parked_pointer_does_not_steal_the_gesture(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    for step in 1..=8 {
        flick(cx, 1);
        assert_eq!(y(&outer), -30. * step as f32, "step {step}: the page keeps the gesture it started");
        assert_eq!(y(&inner), 0., "step {step}: the inner box under the pointer does not move");
    }
}

#[gpui::test]
fn a_whole_flick_to_the_end_of_the_page_with_a_box_sliding_by_and_the_momentum_after_it(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    cx.simulate_event(event(PARKED.0, PARKED.1, 0., -2., TouchPhase::Started));
    flick(cx, 40); // far past the end of the page (650 px)
    assert_eq!((y(&outer), y(&inner)), (-650., 0.));
    // The box is long gone from under the pointer and the page is at its end: the tail does not leak anywhere.
    flick(cx, 5);
    assert_eq!((y(&outer), y(&inner)), (-650., 0.));
}

#[gpui::test]
fn a_uniform_list_that_slides_under_a_parked_pointer_does_not_steal_either(cx: &mut TestAppContext) {
    let (page, ul) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let (_, cx) = open(cx, list_in_page(&page, &ul));
    flick(cx, 6);
    assert_eq!((y(&page), list_y(&ul)), (-180., 0.));
}

#[gpui::test]
fn a_list_state_cannot_be_put_back_so_it_scrolls_along_with_the_page_the_documented_limit(cx: &mut TestAppContext) {
    // A `ListState` has no exact restore (its follow-tail state is part of its position). The page keeps the gesture
    // (it is not stolen), and the list moves with it, as it would without a guard.
    let (page, state) = (ScrollHandle::new(), list_state(30, ListAlignment::Top));
    let (_, cx) = open(cx, list_in_a_page(&page, &state));
    flick(cx, 6);
    assert_eq!(y(&page), -180., "the page keeps scrolling");
    assert!(list_top(&state) < 0., "the list scrolled along (limit)");
}

#[gpui::test]
fn a_custom_scroller_is_put_back_only_when_its_probe_knows_how(cx: &mut TestAppContext) {
    for restoring in [false, true] {
        let (page, offset) = (ScrollHandle::new(), Rc::new(Cell::new(0f32)));
        let (p, o) = (page.clone(), offset.clone());
        let (_, cx) = open(cx, move |_, _| {
            let (read, set, handler) = (o.clone(), o.clone(), o.clone());
            let custom = div().id("custom").w_full().h(px(100.)).on_scroll(move |event, _, _| {
                let dy = f32::from(event.delta.pixel_delta(px(20.)).y);
                handler.set((handler.get() - dy).clamp(0., 400.));
            });
            let mut probe = ScrollProbe::custom(move |_| point(px(0.), px(read.get())));
            if restoring {
                probe = probe.restoring(move |to, _| set.set(f32::from(to.y)));
            }
            div()
                .size(px(300.))
                .child(
                    div()
                        .size(px(300.))
                        .scroll_y("page")
                        .track_scroll(&p)
                        .child(div().h(px(50.)))
                        .child(ScrollGuard::new(custom, probe))
                        .child(div().h(px(800.))),
                )
                .into_any_element()
        });
        flick(cx, 6);
        assert_eq!(y(&page), -180., "restoring={restoring}: the page keeps the gesture");
        assert_eq!(offset.get() == 0., restoring, "restoring={restoring}: offset {}", offset.get());
    }
}

#[gpui::test]
fn a_pointer_that_moves_onto_the_box_in_the_middle_of_a_flick_hands_the_gesture_over(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(&outer, &inner, 500.));
    flick(cx, 1);
    assert_eq!((y(&outer), y(&inner)), (-30., 0.));
    // The user moves the pointer onto the box (80 px down) and goes on: that is a new target.
    cx.simulate_event(wheel(PARKED.0, PARKED.1 + 80., -30.));
    assert_eq!((y(&outer), y(&inner)), (-30., -30.));
}

#[gpui::test]
fn after_a_pause_or_a_new_gesture_the_box_under_a_parked_pointer_takes_the_event(cx: &mut TestAppContext) {
    for new_gesture in [false, true] {
        let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
        let (_, cx) = open(cx, nested(&outer, &inner, 500.));
        flick(cx, 2);
        assert_eq!((y(&outer), y(&inner)), (-60., 0.), "new_gesture={new_gesture}");
        let phase = if new_gesture { TouchPhase::Started } else { sleep(cx, LATCH_GAP); TouchPhase::Moved };
        cx.simulate_event(event(PARKED.0, PARKED.1, 0., -30., phase));
        assert_eq!((y(&outer), y(&inner)), (-60., -30.), "new_gesture={new_gesture}: the box is the target now");
    }
}

/// The owner of a gesture can leave the tree in the middle of it (a popover that closes, a recycled row). The
/// events that follow must not be lost: the container behind it scrolls.
#[gpui::test]
fn an_owner_that_left_the_tree_does_not_swallow_the_events_of_the_container_behind_it(cx: &mut TestAppContext) {
    let page = ScrollHandle::new();
    let with_box = Rc::new(Cell::new(true));
    let (pg, wb) = (page.clone(), with_box.clone());
    let (scene, cx) = open(cx, move |_, _| {
        let boxed = wb.get().then(|| div().w_full().h(px(100.)).scroll_y("box").child(div().h(px(500.))));
        div()
            .size(px(300.))
            .child(div().size(px(300.)).scroll_y("page").track_scroll(&pg).child(div().h(px(50.))).children(boxed).child(div().h(px(800.))))
            .into_any_element()
    });
    // The box (y 50..150) owns a gesture...
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&page), 0.);
    // ...and closes. The page now has the same pointer position to itself.
    with_box.set(false);
    redraw(cx, &scene);
    sleep(cx, ms(10));
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&page), -30., "the page is not made to wait for a latch whose owner is gone");
}

// ── Occlusion (B4) ────────────────────────────────────────────────────────────────────────────────────────

#[gpui::test]
fn a_scroller_in_front_of_a_page_wins_and_the_page_is_not_moved(cx: &mut TestAppContext) {
    let (page, popover) = (ScrollHandle::new(), ScrollHandle::new());
    let (pg, po) = (page.clone(), popover.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .relative()
            .size(px(300.))
            .child(div().size_full().scroll_y("page").track_scroll(&pg).child(div().h(px(1000.))))
            .child(
                div()
                    .absolute()
                    .top(px(100.))
                    .left(px(100.))
                    .w(px(100.))
                    .h(px(100.))
                    .scroll_y("popover")
                    .track_scroll(&po)
                    .child(div().h(px(400.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!((y(&popover), y(&page)), (-30., 0.));
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(20., 20., -30.));
    assert_eq!((y(&popover), y(&page)), (-30., -30.), "outside the popover the page scrolls");
}

#[gpui::test]
fn an_occluding_scroller_in_front_blocks_the_page_even_at_its_own_end(cx: &mut TestAppContext) {
    let (page, panel) = (ScrollHandle::new(), ScrollHandle::new());
    let (pg, pa) = (page.clone(), panel.clone());
    let (scene, cx) = open(cx, move |_, _| {
        div()
            .relative()
            .size(px(300.))
            .child(div().size_full().scroll_y("page").track_scroll(&pg).child(div().h(px(1000.))))
            .child(
                div()
                    .absolute()
                    .top(px(100.))
                    .left(px(100.))
                    .w(px(100.))
                    .h(px(100.))
                    .occlude()
                    .scroll_y("panel")
                    .track_scroll(&pa)
                    .child(div().h(px(140.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!((y(&panel), y(&page)), (-30., 0.));
    at(&panel, 0., -40.);
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!((y(&panel), y(&page)), (-40., 0.), "the panel hides the page from the wheel, at its end as well");
}

/// The panel that occludes is the scroller itself (a popover, a menu): it owns its gestures like any other container,
/// so a box in it that slides under a parked pointer does not take the rest of the flick.
#[gpui::test]
fn an_occluding_scroller_keeps_its_gesture_when_a_box_in_it_slides_under_the_pointer(cx: &mut TestAppContext) {
    let (panel, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (pa, i) = (panel.clone(), inner.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .occlude()
                    .scroll_y("panel")
                    .track_scroll(&pa)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_y("inner").track_scroll(&i).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    for step in 1..=5 {
        flick(cx, 1);
        assert_eq!((y(&panel), y(&inner)), (-30. * step as f32, 0.), "step {step}: the panel keeps the gesture it started");
    }
}

/// The same for a list that occludes: the guard asks the list's own hitbox, not one that the list hides.
#[gpui::test]
fn an_occluding_uniform_list_keeps_its_gesture_too(cx: &mut TestAppContext) {
    let (ul, inner) = (UniformListScrollHandle::new(), ScrollHandle::new());
    let (u, i) = (ul.clone(), inner.clone());
    let (_, cx) = open(cx, move |_, _| {
        let i = i.clone();
        div()
            .size(px(300.))
            .child(
                // Row 0 is empty; row 1 is a box that scrolls. Every row is 60 px tall.
                uniform_list("rows", 30, move |range, _, _| {
                    range
                        .map(|ix| match ix {
                            1 => div().h(px(60.)).child(div().w_full().h(px(60.)).scroll_y("inner").track_scroll(&i).child(div().h(px(500.)))),
                            _ => div().h(px(60.)),
                        })
                        .collect::<Vec<_>>()
                })
                .guard_scroll(&u)
                .occlude()
                .size_full(),
            )
            .into_any_element()
    });
    // The pointer rests at y 40: row 1 is under it from the second event to the third.
    for step in 1..=3 {
        cx.simulate_event(wheel(10., 40., -30.));
        sleep(cx, ms(16));
        assert_eq!((list_y(&ul), y(&inner)), (-30. * step as f32, 0.), "step {step}: the list keeps the gesture it started");
    }
}

#[gpui::test]
fn an_occluding_overlay_without_a_scroller_still_blocks_the_page_behind_it(cx: &mut TestAppContext) {
    let page = ScrollHandle::new();
    let pg = page.clone();
    let (_, cx) = open(cx, move |_, _| {
        div()
            .relative()
            .size(px(300.))
            .child(div().size_full().scroll_y("page").track_scroll(&pg).child(div().h(px(1000.))))
            .child(div().absolute().top(px(100.)).left(px(100.)).w(px(100.)).h(px(100.)).occlude())
            .into_any_element()
    });
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!(y(&page), 0., "the overlay occludes the page");
    // The page was not latched by that event, and it is not stuck: it scrolls where nothing hides it.
    cx.simulate_event(wheel(20., 20., -30.));
    assert_eq!(y(&page), -30.);
    // ...and hidden again, right after: still blocked (the latch does not reach through an occluder).
    sleep(cx, ms(10));
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!(y(&page), -30.);
}

#[gpui::test]
fn block_mouse_except_scroll_does_not_hide_the_page_from_the_wheel(cx: &mut TestAppContext) {
    let page = ScrollHandle::new();
    let pg = page.clone();
    let (_, cx) = open(cx, move |_, _| {
        div()
            .relative()
            .size(px(300.))
            .child(div().size_full().scroll_y("page").track_scroll(&pg).child(div().h(px(1000.))))
            .child(div().absolute().top(px(100.)).left(px(100.)).w(px(100.)).h(px(100.)).block_mouse_except_scroll())
            .into_any_element()
    });
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!(y(&page), -30.);
}

// ── Handles and builder ──────────────────────────────────────────────────────────────────────────────────

/// A scroller with 20 rows of 30 px in a 100 px box. Its handle is the area's own unless `caller` is given.
fn rows(caller: Option<ScrollHandle>) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    move |_, _| {
        let mut area = div().w(px(100.)).h(px(100.)).scroll_y("rows");
        if let Some(handle) = &caller {
            area = area.track_scroll(handle);
        }
        div()
            .size(px(300.))
            .child(area.children((0..20).map(|i| div().h(px(30.)).debug_selector(move || format!("row-{i}")))))
            .into_any_element()
    }
}

#[gpui::test]
fn the_areas_own_handle_survives_every_rerender(cx: &mut TestAppContext) {
    let (scene, cx) = open(cx, rows(None));
    let top = |cx: &mut VisualTestContext| f32::from(cx.debug_bounds("row-0").unwrap().origin.y);
    assert_eq!(top(cx), 0.);
    cx.simulate_event(wheel(10., 10., -45.));
    assert_eq!(top(cx), -45.);
    for _ in 0..5 {
        redraw(cx, &scene);
    }
    assert_eq!(top(cx), -45., "the position is kept in element state, not rebuilt per frame");
    cx.simulate_event(wheel(10., 10., -10.));
    assert_eq!(top(cx), -55.);
}

#[gpui::test]
fn a_handle_made_in_render_resets_every_frame_the_classic_bug_the_area_avoids(cx: &mut TestAppContext) {
    let (scene, cx) = open(cx, |_, _| {
        let per_frame = ScrollHandle::new();
        div()
            .size(px(300.))
            .child(
                plain_scroll_y(div().id("fresh").w(px(100.)).h(px(100.)))
                    .track_scroll(&per_frame)
                    .children((0..20).map(|i| div().h(px(30.)).debug_selector(move || format!("row-{i}")))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 10., -45.));
    redraw(cx, &scene);
    assert_eq!(cx.debug_bounds("row-0").unwrap().origin.y, px(0.), "back at the top after a re-render");
}

#[gpui::test]
fn scroll_to_item_works_through_an_area_with_the_callers_handle(cx: &mut TestAppContext) {
    let handle = ScrollHandle::new();
    let (scene, cx) = open(cx, rows(Some(handle.clone())));
    assert_eq!(handle.children_count(), 20, "the handle's children are the area's own children");
    handle.scroll_to_item(10);
    redraw(cx, &scene);
    // Item 10 is below the box: it is brought into view at the bottom edge.
    let b = cx.debug_bounds("row-10").unwrap();
    assert_eq!(f32::from(b.bottom()), 100.);
    handle.scroll_to_top_of_item(4);
    redraw(cx, &scene);
    assert_eq!(cx.debug_bounds("row-4").unwrap().origin.y, px(0.));
    // And the box still takes part in arbitration after that.
    cx.simulate_event(wheel(10., 10., -30.));
    assert_eq!(y(&handle), -150.);
}

#[gpui::test]
fn a_scroller_with_its_own_on_scroll_handler_keeps_it_and_is_still_arbitrated(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (seen_inner, seen_outer) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let (o, i, si, so) = (outer.clone(), inner.clone(), seen_inner.clone(), seen_outer.clone());
    let (_, cx) = open(cx, move |_, _| {
        let (si, so) = (si.clone(), so.clone());
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .on_scroll(move |_, _, _| so.set(so.get() + 1))
                    .track_scroll(&o)
                    .child(div().h(px(50.)))
                    .child(
                        div()
                            .w_full()
                            .h(px(100.))
                            .scroll_y("inner")
                            .on_scroll(move |_, _, _| si.set(si.get() + 1))
                            .track_scroll(&i)
                            .child(div().h(px(500.))),
                    )
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner), y(&outer)), (-30., 0.));
    assert_eq!(seen_inner.get(), 1, "the container's own handler still runs, after the delta was applied");
    assert_eq!(seen_outer.get(), 0, "an event the inner box consumed does not reach the outer handler (documented)");
    cx.simulate_event(wheel(OVER_OUTER_ONLY.0, OVER_OUTER_ONLY.1, -30.));
    assert_eq!((seen_inner.get(), seen_outer.get()), (1, 1));
    assert_eq!(y(&outer), -30.);
}

#[gpui::test]
fn the_builder_chain_of_a_div_works_on_an_area(cx: &mut TestAppContext) {
    let handle = ScrollHandle::new();
    let shown = Rc::new(Cell::new(true));
    let (h, s) = (handle.clone(), shown.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .w(px(120.))
                    .h(px(100.))
                    .p(px(1.))
                    .scroll_y(("list", 7usize))
                    .when(s.get(), |d| d.bg(gpui::red()))
                    .when_some(Some(h.clone()), |d, handle| d.track_scroll(&handle))
                    .debug_selector(|| "area".into())
                    .key_context("Area")
                    .role(gpui::Role::List)
                    .aria_label("items")
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, _| {})
                    .focusable()
                    .child(div().flex_none().h(px(40.)))
                    .children((0..10).map(|_| div().flex_none().h(px(40.)))),
            )
            .into_any_element()
    });
    assert!(cx.debug_bounds("area").is_some());
    cx.simulate_event(wheel(10., 10., -30.));
    assert_eq!(y(&handle), -30.);
}

#[gpui::test]
fn scrollers_from_one_call_site_keep_separate_positions_per_id(cx: &mut TestAppContext) {
    let (scene, cx) = open(cx, |_, _| {
        div()
            .size(px(300.))
            .flex()
            .children((0..2usize).map(|n| {
                div()
                    .w(px(100.))
                    .h(px(100.))
                    .scroll_y(("col", n))
                    .children((0..20).map(move |i| div().h(px(30.)).debug_selector(move || format!("col{n}-row-{i}"))))
            }))
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 10., -45.));
    redraw(cx, &scene);
    assert_eq!(cx.debug_bounds("col0-row-0").unwrap().origin.y, px(-45.));
    assert_eq!(cx.debug_bounds("col1-row-0").unwrap().origin.y, px(0.));
}

// ── Lists (B6) ───────────────────────────────────────────────────────────────────────────────────────────

fn list_y(handle: &UniformListScrollHandle) -> f32 {
    f32::from(handle.0.borrow().base_handle.offset().y)
}

fn uniform_rows(count: usize, row: f32, handle: &UniformListScrollHandle) -> impl IntoElement + use<> {
    // `guard_scroll` stands where `track_scroll` stood: the rest of the chain is the list's own and plain styling.
    uniform_list("ul", count, move |range, _, _| range.map(|i| div().h(px(row)).child(format!("row {i}"))).collect::<Vec<_>>())
        .guard_scroll(handle)
        .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
        .h(px(200.))
        .w_full()
}

/// A page (300x300) with a 50 px spacer, then a uniform list (y 50..250, 30 rows of 40), then 800 px of page.
fn list_in_page(page: &ScrollHandle, ul: &UniformListScrollHandle) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (page, ul) = (page.clone(), ul.clone());
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("page")
                    .track_scroll(&page)
                    .child(div().h(px(50.)))
                    .child(uniform_rows(30, 40., &ul))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

#[gpui::test]
fn a_uniform_list_inside_a_scroller_moves_alone_and_chains_at_its_end(cx: &mut TestAppContext) {
    let (page, ul) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let (scene, cx) = open(cx, list_in_page(&page, &ul));
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_y(&ul), y(&page)), (-30., 0.));
    // 30 rows of 40 in 200: the end is at -1000.
    ul.0.borrow().base_handle.set_offset(point(px(0.), px(-1000.)));
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_y(&ul), y(&page)), (-1000., -30.));
}

#[gpui::test]
fn a_uniform_list_that_fits_does_not_take_the_event(cx: &mut TestAppContext) {
    let (page, ul) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let p = page.clone();
    let u = ul.clone();
    let (_, cx) = open(cx, move |_, _| {
        div()
            .size(px(300.))
            .child(div().size(px(300.)).scroll_y("page").track_scroll(&p).child(div().h(px(50.))).child(uniform_rows(3, 40., &u)).child(div().h(px(800.))))
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_y(&ul), y(&page)), (0., -30.));
}

#[gpui::test]
fn a_scroller_inside_a_uniform_list_row_moves_alone(cx: &mut TestAppContext) {
    let handles: Vec<ScrollHandle> = (0..10).map(|_| ScrollHandle::new()).collect();
    let ul = UniformListScrollHandle::new();
    let (hs, u) = (handles.clone(), ul.clone());
    let (scene, cx) = open(cx, move |_, _| {
        let hs = hs.clone();
        div()
            .size(px(300.))
            .child(
                uniform_list("rows", 10, move |range, _, _| {
                    range
                        .map(|i| {
                            div().h(px(100.)).child(div().w_full().h(px(100.)).scroll_y(("row", i)).track_scroll(&hs[i]).child(div().h(px(400.))))
                        })
                        .collect::<Vec<_>>()
                })
                .size_full()
                .guard_scroll(&u),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 150., -30.));
    assert_eq!((y(&handles[1]), y(&handles[0]), list_y(&ul)), (-30., 0., 0.));
    // The row's own scroller at its end: the list takes the next gesture.
    at(&handles[1], 0., -300.);
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 150., -30.));
    assert_eq!((y(&handles[1]), list_y(&ul)), (-300., -30.));
}

fn list_state(count: usize, alignment: ListAlignment) -> ListState {
    ListState::new(count, alignment, px(100.)).measure_all()
}

fn rows_list(state: &ListState, key: &'static str) -> impl IntoElement + use<> {
    list(state.clone(), |ix, _, _| div().h(px(40.)).child(format!("row {ix}")).into_any_element())
        .guard_scroll(state, key)
        .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
        .h(px(200.))
        .w_full()
}

fn list_top(state: &ListState) -> f32 {
    f32::from(state.scroll_px_offset_for_scrollbar().y)
}

fn list_in_a_page(page: &ScrollHandle, state: &ListState) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
    let (page, state) = (page.clone(), state.clone());
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("page")
                    .track_scroll(&page)
                    .child(div().h(px(50.)))
                    .child(rows_list(&state, "transcript"))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

#[gpui::test]
fn a_list_state_inside_a_scroller_moves_alone_and_chains_at_its_end(cx: &mut TestAppContext) {
    let (page, state) = (ScrollHandle::new(), list_state(30, ListAlignment::Top));
    let (scene, cx) = open(cx, list_in_a_page(&page, &state));
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_top(&state), y(&page)), (-30., 0.));
    state.scroll_to(ListOffset { item_ix: 25, offset_in_item: px(0.) }); // 25 * 40 = 1000: the end
    redraw(cx, &scene);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_top(&state), y(&page)), (-1000., -30.));
}

#[gpui::test]
fn a_bottom_aligned_list_pinned_to_the_end_chains_downwards_and_scrolls_up_alone(cx: &mut TestAppContext) {
    // The chat transcript: bottom aligned, starts at the end, follows the tail.
    let (page, state) = (ScrollHandle::new(), list_state(30, ListAlignment::Bottom));
    state.set_follow_mode(FollowMode::Tail);
    let seen = Rc::new(Cell::new(0));
    let s = seen.clone();
    state.set_scroll_handler(move |_, _, _| s.set(s.get() + 1));
    let (_, cx) = open(cx, list_in_a_page(&page, &state));
    assert_eq!(list_top(&state), -1000., "pinned to the end");
    // Down at the end: the list cannot move, the page does. (No latch yet: nothing was consumed.)
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_top(&state), y(&page)), (-1000., -30.));
    // The scroll handler still hears events the list could not use.
    assert_eq!(seen.get(), 1);
    sleep(cx, LATCH_GAP);
    // Up: the list scrolls (and leaves follow mode, as its own handler decides), the page stays.
    cx.simulate_event(wheel(10., 100., 30.));
    assert_eq!((list_top(&state), y(&page)), (-970., -30.));
    assert!(!state.is_following_tail(), "the list's own scroll handling is untouched by the guard");
    assert_eq!(seen.get(), 2);
}

#[gpui::test]
fn a_list_state_outside_with_scrollers_in_its_rows(cx: &mut TestAppContext) {
    let state = list_state(10, ListAlignment::Top);
    let handles: Vec<ScrollHandle> = (0..10).map(|_| ScrollHandle::new()).collect();
    let (st, hs) = (state.clone(), handles.clone());
    let (_, cx) = open(cx, move |_, _| {
        let hs = hs.clone();
        div()
            .size(px(300.))
            .child(
                list(st.clone(), move |ix, _, _| {
                    div().h(px(100.)).child(div().w_full().h(px(100.)).scroll_y(("row", ix)).track_scroll(&hs[ix]).child(div().h(px(400.)))).into_any_element()
                })
                .size_full()
                .guard_scroll(&st, "outer-list"),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 150., -30.));
    assert_eq!((y(&handles[1]), list_top(&state)), (-30., 0.));
    // Over a row whose scroller is already at its end the list moves instead (a fresh gesture).
    at(&handles[2], 0., -300.);
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 250., -30.));
    assert_eq!(y(&handles[2]), -300.);
    assert_eq!(list_top(&state), -30.);
}

/// A canvas that scrolls both ways (the dock's viewport in a window that is too small for it), 300x300 with 600x900 of
/// content, and in it one vertical container (`inner`), 300 wide and 200 tall, at y 50..250.
fn canvas_with<F: Fn() -> AnyElement + 'static>(canvas: &ScrollHandle, inner: F) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<F> {
    let canvas = canvas.clone();
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div().size(px(300.)).scroll_xy("canvas").track_scroll(&canvas).child(
                    div().w(px(600.)).h(px(900.)).child(div().h(px(50.))).child(div().w(px(300.)).h(px(200.)).child(inner())),
                ),
            )
            .into_any_element()
    }
}

/// Swipes sideways over a vertical container in `canvas_with`: the jitter of a hand gives most events a small vertical
/// part, the first one included. Everything belongs to the canvas, which can pan; the container keeps its place.
fn swipe_sideways(cx: &mut VisualTestContext) {
    for (dx, dy) in [(-20., -3.), (-30., 0.), (-25., -2.), (-25., 1.)] {
        cx.simulate_event(event(10., 100., dx, dy, TouchPhase::Moved));
        sleep(cx, ms(16));
    }
}

#[gpui::test]
fn a_sideways_swipe_over_a_uniform_list_pans_what_is_behind_it(cx: &mut TestAppContext) {
    let (canvas, ul) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let u = ul.clone();
    let (_, cx) = open(cx, canvas_with(&canvas, move || uniform_rows(30, 40., &u).into_any_element()));
    swipe_sideways(cx);
    assert_eq!((x(&canvas), y(&canvas)), (-100., 0.), "the swipe pans the canvas");
    assert_eq!(list_y(&ul), 0., "a sideways swipe does not scroll the list up or down");
    // A vertical gesture is still the list's.
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_y(&ul), y(&canvas)), (-30., 0.));
}

#[gpui::test]
fn a_sideways_swipe_over_a_list_state_pans_what_is_behind_it(cx: &mut TestAppContext) {
    let (canvas, state) = (ScrollHandle::new(), list_state(30, ListAlignment::Top));
    let st = state.clone();
    let (_, cx) = open(cx, canvas_with(&canvas, move || rows_list(&st, "transcript").into_any_element()));
    swipe_sideways(cx);
    assert_eq!((x(&canvas), y(&canvas)), (-100., 0.), "the swipe pans the canvas");
    assert!(list_top(&state) > -10., "the list moves by no more than the jitter ({})", list_top(&state));
    sleep(cx, LATCH_GAP);
    let before = list_top(&state);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((list_top(&state), y(&canvas)), (before - 30., 0.), "a vertical gesture is still the list's");
}

/// The other way round: a vertical flick over a list has sideways jitter, and it stays the list's.
#[gpui::test]
fn a_vertical_flick_with_sideways_jitter_stays_with_the_list(cx: &mut TestAppContext) {
    let flick = [(-1., -20.), (-2., -30.), (-4., -3.), (0., -25.)];
    let (canvas, ul) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let u = ul.clone();
    let (_, vcx) = open(cx, canvas_with(&canvas, move || uniform_rows(30, 40., &u).into_any_element()));
    for (dx, dy) in flick {
        vcx.simulate_event(event(10., 100., dx, dy, TouchPhase::Moved));
    }
    assert!(list_y(&ul) <= -75., "the uniform list scrolled: {}", list_y(&ul));
    assert_eq!((x(&canvas), y(&canvas)), (0., 0.));

    let (canvas, state) = (ScrollHandle::new(), list_state(30, ListAlignment::Top));
    let st = state.clone();
    let (_, vcx) = open(cx, canvas_with(&canvas, move || rows_list(&st, "transcript").into_any_element()));
    for (dx, dy) in flick {
        vcx.simulate_event(event(10., 100., dx, dy, TouchPhase::Moved));
    }
    assert!(list_top(&state) <= -75., "the list scrolled: {}", list_top(&state));
    assert_eq!((x(&canvas), y(&canvas)), (0., 0.));
}

// ── Anything else that scrolls itself ────────────────────────────────────────────────────────────────────

#[gpui::test]
fn a_custom_scroller_with_its_own_handler_takes_part_through_a_custom_probe(cx: &mut TestAppContext) {
    // Scrolls a value from `on_scroll`, like a text area: not an overflow container, so it needs a probe.
    let (page, offset) = (ScrollHandle::new(), Rc::new(Cell::new(0f32)));
    let (p, o) = (page.clone(), offset.clone());
    let (_, cx) = open(cx, move |_, _| {
        let (probe_offset, handler_offset) = (o.clone(), o.clone());
        let custom = div().id("custom").w_full().h(px(100.)).on_scroll(move |event, _, _| {
            let dy = f32::from(event.delta.pixel_delta(px(20.)).y);
            handler_offset.set((handler_offset.get() - dy).clamp(0., 40.));
        });
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("page")
                    .track_scroll(&p)
                    .child(div().h(px(50.)))
                    .child(ScrollGuard::new(custom, ScrollProbe::custom(move |_| point(px(0.), px(probe_offset.get())))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    });
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((offset.get(), y(&page)), (30., 0.));
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((offset.get(), y(&page)), (40., 0.), "clamped: moved by 10, still consumed");
    sleep(cx, LATCH_GAP);
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!((offset.get(), y(&page)), (40., -30.), "at its end the page takes the next gesture");
}

// ── Neutrality (B5) ──────────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
struct Fingerprint {
    container: Option<Bounds<Pixels>>,
    rows: Vec<Option<Bounds<Pixels>>>,
    handle_bounds: Bounds<Pixels>,
    max_offset: Point<Pixels>,
    children: usize,
    item_bounds: Vec<Option<Bounds<Pixels>>>,
    tab_order: Vec<usize>,
    a11y: String,
}

const ROWS: usize = 8;

/// The same list of focusable rows in a scroll container (itself focusable: `focus[ROWS]`), either built the way
/// GPUI builds it or as an area.
fn focusable_rows(guarded: bool, handle: &ScrollHandle, focus: &[FocusHandle]) -> AnyElement {
    let rows = (0..ROWS).map(|i| {
        div().id(("row", i)).debug_selector(move || format!("row-{i}")).h(px(50.)).track_focus(&focus[i]).role(gpui::Role::ListItem)
    });
    let sized = div().w(px(200.)).h(px(120.));
    let container = if guarded {
        sized
            .scroll_y("sc")
            .debug_selector(|| "sc".into())
            .role(gpui::Role::List)
            .aria_label("rows")
            .track_focus(&focus[ROWS])
            .track_scroll(handle)
            .children(rows)
            .into_any_element()
    } else {
        let mut plain = sized
            .id("sc")
            .debug_selector(|| "sc".into())
            .role(gpui::Role::List)
            .aria_label("rows")
            .track_focus(&focus[ROWS]);
        // What `scroll_y` sets: vertical scroll, restricted to its axis.
        plain.style().overflow.y = Some(gpui::Overflow::Scroll);
        plain.style().restrict_scroll_to_axis = Some(true);
        plain.track_scroll(handle).children(rows).into_any_element()
    };
    div().size(px(300.)).child(container).into_any_element()
}

fn fingerprint(cx: &mut VisualTestContext, handle: &ScrollHandle, focus: &[FocusHandle]) -> Fingerprint {
    cx.update(|window, cx| focus[0].focus(window, cx));
    let mut tab_order = Vec::new();
    for _ in 0..ROWS + 3 {
        let focused = cx.update(|window, _| focus.iter().position(|f| f.is_focused(window)));
        tab_order.extend(focused);
        cx.update(|window, cx| window.focus_next(cx));
    }
    let a11y = cx.update(|window, _| format!("{:?}", window.last_a11y_tree_update().map(|u| (&u.nodes, u.focus))));
    Fingerprint {
        container: cx.debug_bounds("sc"),
        rows: (0..ROWS).map(|i| cx.debug_bounds(Box::leak(format!("row-{i}").into_boxed_str()))).collect(),
        handle_bounds: handle.bounds(),
        max_offset: handle.max_offset(),
        children: handle.children_count(),
        item_bounds: (0..ROWS).map(|i| handle.bounds_for_item(i)).collect(),
        tab_order,
        a11y,
    }
}

#[gpui::test]
fn wrapping_a_scroller_changes_nothing_but_the_arbitration(cx: &mut TestAppContext) {
    let handle = ScrollHandle::new();
    let focus: Vec<FocusHandle> = cx.update(|cx| (0..=ROWS).map(|_| cx.focus_handle().tab_stop(true)).collect());
    let guarded = Rc::new(Cell::new(false));
    let (h, f, g) = (handle.clone(), focus.clone(), guarded.clone());
    let (scene, cx) = open(cx, move |_, _| focusable_rows(g.get(), &h, &f));
    cx.simulate_accessibility_activation();
    redraw(cx, &scene);

    let bare = fingerprint(cx, &handle, &focus);
    assert!(bare.container.is_some() && bare.rows.iter().all(Option::is_some), "the scene is drawn");
    assert_eq!(bare.children, ROWS);
    assert!(bare.a11y.contains("rows"), "the a11y tree carries the label: {}", bare.a11y);

    guarded.set(true);
    redraw(cx, &scene);
    redraw(cx, &scene);
    let wrapped = fingerprint(cx, &handle, &focus);
    assert_eq!(bare, wrapped);
    assert_eq!(wrapped.tab_order.len(), ROWS + 3);
    assert!(wrapped.tab_order.contains(&ROWS), "the container itself is a tab stop in both: {:?}", wrapped.tab_order);

    // scroll_to_item behaves the same through the wrapper (children indexing is untouched).
    let mut offsets = Vec::new();
    for mode in [false, true] {
        guarded.set(mode);
        handle.set_offset(point(px(0.), px(0.)));
        redraw(cx, &scene);
        handle.scroll_to_item(6);
        redraw(cx, &scene);
        offsets.push(handle.offset());
    }
    assert_eq!(offsets[0], offsets[1]);
    assert!(offsets[0].y < px(0.), "item 6 is below the box and was scrolled into view");
}

#[gpui::test]
fn a_scroller_in_a_deferred_popover_wins_over_the_page_behind_it(cx: &mut TestAppContext) {
    let (page, popover) = (ScrollHandle::new(), ScrollHandle::new());
    let (pg, po) = (page.clone(), popover.clone());
    let (_, cx) = open(cx, move |_, _| {
        div()
            .relative()
            .size(px(300.))
            .child(div().size_full().scroll_y("page").track_scroll(&pg).child(div().h(px(1000.))))
            .child(gpui::deferred(
                div()
                    .absolute()
                    .top(px(100.))
                    .left(px(100.))
                    .w(px(100.))
                    .h(px(100.))
                    .scroll_y("popover")
                    .track_scroll(&po)
                    .child(div().h(px(400.))),
            ))
            .into_any_element()
    });
    cx.simulate_event(wheel(150., 150., -30.));
    assert_eq!((y(&popover), y(&page)), (-30., 0.));
}

/// Row bounds of the two list kinds, built plain and built through the guards, must be the same.
#[gpui::test]
fn the_list_guards_do_not_change_the_layout_of_their_rows(cx: &mut TestAppContext) {
    let mut seen: Vec<Vec<Option<Bounds<Pixels>>>> = Vec::new();
    for guarded in [false, true] {
        let ul = UniformListScrollHandle::new();
        let state = list_state(30, ListAlignment::Top);
        let (u, st) = (ul.clone(), state.clone());
        let (_, cx) = open(cx, move |_, _| {
            let plain_u = uniform_list("ul", 30, move |range, _, _| {
                range.map(|i| div().h(px(40.)).debug_selector(move || format!("u-{i}"))).collect::<Vec<_>>()
            })
            .w(px(140.))
            .h(px(200.));
            let plain_l = list(st.clone(), move |i, _, _| div().h(px(40.)).debug_selector(move || format!("l-{i}")).into_any_element())
                .w(px(140.))
                .h(px(200.));
            let (a, b): (AnyElement, AnyElement) = if guarded {
                (plain_u.guard_scroll(&u).into_any_element(), plain_l.guard_scroll(&st, "tx").into_any_element())
            } else {
                (plain_u.track_scroll(&u).into_any_element(), plain_l.into_any_element())
            };
            div().size(px(300.)).flex().child(a).child(b).into_any_element()
        });
        let mut bounds = Vec::new();
        for i in 0..6 {
            bounds.push(cx.debug_bounds(Box::leak(format!("u-{i}").into_boxed_str())));
            bounds.push(cx.debug_bounds(Box::leak(format!("l-{i}").into_boxed_str())));
        }
        assert!(bounds[0].is_some() && bounds[1].is_some(), "both lists are drawn (guarded={guarded})");
        seen.push(bounds);
    }
    assert_eq!(seen[0], seen[1], "the guards add no layout");
}

#[test]
#[should_panic(expected = "needs an element with an id")]
fn guarding_an_element_without_an_id_by_the_id_constructor_is_loud_in_debug_builds() {
    let state = list_state(3, ListAlignment::Top);
    let _ = ScrollGuard::new(list(state.clone(), |_, _, _| div().into_any_element()), &state);
}

// ── No latch can trap the scroll ─────────────────────────────────────────────────────────────────────────

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[gpui::test]
fn after_a_gap_of_silence_the_outer_container_always_scrolls_whatever_came_before(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (scene, cx) = open(cx, nested(&outer, &inner, 140.));
    let mut rng = Rng(0xC0FF_EE00_1234_5678);
    let spots = [OVER_INNER, OVER_OUTER_ONLY, (250., 250.), (299., 120.)];
    let mut consumed_by_latch = 0;
    for round in 0..120 {
        at(&outer, 0., 0.);
        at(&inner, 0., 0.);
        redraw(cx, &scene);
        for _ in 0..(1 + rng.below(14)) {
            sleep(cx, ms(rng.below(2 * LATCH_GAP.as_millis() as u64)));
            let (px_, py) = spots[rng.below(spots.len() as u64) as usize];
            let dy = [-60., -30., -5., 0., 5., 30.][rng.below(6) as usize];
            let phase = match rng.below(12) {
                0 => TouchPhase::Started,
                1 => TouchPhase::Cancelled,
                2 | 3 => TouchPhase::Ended,
                _ => TouchPhase::Moved,
            };
            let before = y(&outer);
            cx.simulate_event(event(px_, py, 0., dy, phase));
            if y(&inner) == -40. && (50.0..150.0).contains(&py) && px_ < 300. && y(&outer) == before && dy != 0. {
                consumed_by_latch += 1;
            }
        }
        // Park the inner box at its end and let a full gap of silence pass.
        at(&inner, 0., -40.);
        at(&outer, 0., 0.);
        redraw(cx, &scene);
        sleep(cx, LATCH_GAP);
        cx.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
        assert_eq!(y(&outer), -30., "round {round}: a latch trapped the scroll after {LATCH_GAP:?} of silence");
    }
    assert!(consumed_by_latch > 20, "the random run should have exercised the latch ({consumed_by_latch})");
}

#[gpui::test]
fn each_window_has_its_own_latch(cx: &mut TestAppContext) {
    let (outer_a, inner_a) = (ScrollHandle::new(), ScrollHandle::new());
    let (outer_b, inner_b) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, vcx) = open(cx, nested(&outer_a, &inner_a, 140.));
    let window_a = vcx.update(|window, _| window.window_handle());
    let (_, vcx) = open(cx, nested(&outer_b, &inner_b, 140.));
    let window_b = vcx.update(|window, _| window.window_handle());
    let mut a = VisualTestContext::from_window(window_a, cx);
    let mut b = VisualTestContext::from_window(window_b, cx);

    // Window A: the inner box is scrolled to its end by a gesture that is still going.
    a.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -40.));
    a.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -40.));
    assert_eq!((y(&inner_a), y(&outer_a)), (-40., 0.));
    // Window B: the same position at its end, at the same instant. A's gesture does not latch B's box.
    at(&inner_b, 0., -40.);
    b.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!((y(&inner_b), y(&outer_b)), (-40., -30.));
    // And A is still latched.
    a.simulate_event(wheel(OVER_INNER.0, OVER_INNER.1, -30.));
    assert_eq!(y(&outer_a), 0.);
}
