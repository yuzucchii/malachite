//! A window to scroll in and the events to scroll it with (feature `test-support`), for the tests of everything that
//! holds a scroll container.
//!
//! ```
//! use gpui::{ScrollHandle, TestAppContext, div, prelude::*, px};
//! use mlc_ui_scroll::{ScrollExt, scene::{open, wheel}};
//!
//! // The body of a `#[gpui::test]`:
//! fn a_list_in_a_page_moves_alone(cx: &mut TestAppContext) {
//!     let (page, list) = (ScrollHandle::new(), ScrollHandle::new());
//!     let (p, l) = (page.clone(), list.clone());
//!     let (_, cx) = open(cx, move |_, _| {
//!         let list = div().h(px(200.)).scroll_y("list").track_scroll(&l).child(div().h(px(900.)));
//!         div().size(px(300.)).scroll_y("page").track_scroll(&p).child(list).child(div().h(px(900.))).into_any_element()
//!     });
//!     cx.simulate_event(wheel(100., 150., -30.)); // over the list, scrolling down
//!     assert_eq!((list.offset().y, page.offset().y), (px(-30.), px(0.)));
//! }
//! ```
//!
//! **Events simulated back to back are ONE gesture**, because the virtual clock does not move by itself: the container
//! that took the first one keeps the rest. A test that scrolls one container and then another from the same position puts
//! [`pause`] between them, as a person does (or sends [`event`] with `TouchPhase::Started`, or moves the pointer more
//! than [`POINTER_SLACK`](crate::POINTER_SLACK)).

use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, Render, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, Window,
    point, px,
};

use crate::LATCH_GAP;

type Build = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

/// A window whose content is whatever a closure builds, every frame.
pub struct Scene {
    build: Build,
}

impl Render for Scene {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        (self.build)(window, cx)
    }
}

/// Opens a window that shows what `build` returns. Content that reads the theme needs it installed first
/// (`mlc_ui_kit::test_scene::open` does that).
pub fn open(cx: &mut TestAppContext, build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> (Entity<Scene>, &mut VisualTestContext) {
    let (scene, cx) = cx.add_window_view(|_, _| Scene { build: Rc::new(build) });
    cx.run_until_parked();
    (scene, cx)
}

/// Draws the scene again: after a handle was moved by hand, so that the next event meets the new layout.
pub fn redraw(cx: &mut VisualTestContext, scene: &Entity<Scene>) {
    scene.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

/// A trackpad event with the pointer at (x, y) that moves the content by (dx, dy): negative scrolls down and right.
pub fn event(x: f32, y: f32, dx: f32, dy: f32, touch_phase: TouchPhase) -> ScrollEvent {
    ScrollEvent { position: point(px(x), px(y)), delta: ScrollDelta::Pixels(point(px(dx), px(dy))), touch_phase, ..Default::default() }
}

/// A vertical step at (x, y): negative scrolls down.
pub fn wheel(x: f32, y: f32, dy: f32) -> ScrollEvent {
    event(x, y, 0., dy, TouchPhase::Moved)
}

/// A step to the side at (x, y): negative scrolls to the right.
pub fn swipe(x: f32, y: f32, dx: f32) -> ScrollEvent {
    event(x, y, dx, 0., TouchPhase::Moved)
}

/// One notch of a mouse wheel at (x, y), in lines: negative scrolls down.
pub fn notch(x: f32, y: f32, lines: f32) -> ScrollEvent {
    ScrollEvent { position: point(px(x), px(y)), delta: ScrollDelta::Lines(point(0., lines)), ..Default::default() }
}

/// Lets the gesture end, as a person does between two flicks.
pub fn pause(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(LATCH_GAP);
}
