//! The harness of the kit's own scroll tests (compiled for tests only): a window whose content is whatever a closure
//! builds each frame, and the wheel events the tests send into it. It has the shapes of
//! `tests/scroll.rs`, which tests the scroll primitive itself; these tests are about the kit's own scroll containers
//! (code blocks, tables, the modal body, the select list, the shelf, text areas ...) living inside other scrollers.
//!
//! Events simulated back to back are ONE gesture (the virtual clock does not move by itself, see
//! `docs/specs/scroll.md` §8): a test that scrolls one container and then another at the same position puts
//! [`pause`] between them.

use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, Modifiers, Pixels, Render, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext,
    TouchPhase, VisualTestContext, Window, point, px,
};

use crate::LATCH_GAP;

type Build = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

/// A window whose content is built by a closure, every frame.
pub(crate) struct Scene {
    build: Build,
}

impl Render for Scene {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        (self.build)(window, cx)
    }
}

/// Opens a window (with the kit's key bindings and theme) that shows what `build` returns.
pub(crate) fn open(cx: &mut TestAppContext, build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> (Entity<Scene>, &mut VisualTestContext) {
    cx.update(crate::init);
    let (scene, cx) = cx.add_window_view(|_, _| Scene { build: Rc::new(build) });
    cx.run_until_parked();
    (scene, cx)
}

/// Draws the scene again (after a handle was moved by hand, so hit testing sees the new layout).
pub(crate) fn redraw(cx: &mut VisualTestContext, scene: &Entity<Scene>) {
    scene.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

pub(crate) fn event(x: f32, y: f32, dx: f32, dy: f32, phase: TouchPhase) -> ScrollEvent {
    ScrollEvent {
        position: point(px(x), px(y)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::none(),
        touch_phase: phase,
        ..Default::default()
    }
}

/// A vertical trackpad / wheel step at (x, y): negative scrolls down.
pub(crate) fn wheel(x: f32, y: f32, dy: f32) -> ScrollEvent {
    event(x, y, 0., dy, TouchPhase::Moved)
}

/// A horizontal trackpad step at (x, y): negative scrolls to the right.
pub(crate) fn swipe(x: f32, y: f32, dx: f32) -> ScrollEvent {
    event(x, y, dx, 0., TouchPhase::Moved)
}

/// Lets the gesture end, as a person does between two flicks.
pub(crate) fn pause(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(LATCH_GAP);
}

/// The vertical offset of a handle, in pixels.
pub(crate) fn y(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().y)
}

fn f(p: Pixels) -> f32 {
    f32::from(p)
}

/// How far the element drawn with debug selector `content` is scrolled inside the one drawn with `viewport`:
/// its top minus the viewport's top, and its left minus the viewport's left.
pub(crate) fn scrolled(cx: &mut VisualTestContext, viewport: &'static str, content: &'static str) -> (f32, f32) {
    let v = cx.debug_bounds(viewport).unwrap_or_else(|| panic!("`{viewport}` was not drawn"));
    let c = cx.debug_bounds(content).unwrap_or_else(|| panic!("`{content}` was not drawn"));
    (f(c.origin.x - v.origin.x), f(c.origin.y - v.origin.y))
}

/// Turns accessibility on for the window and draws it once: from now on every frame builds the accessibility tree.
pub(crate) fn a11y_on(cx: &mut VisualTestContext) {
    cx.simulate_accessibility_activation();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// The bounds, in window pixels, of the accessibility node labelled `label` (with `role`, if given) in the LAST frame
/// drawn, without drawing another one (see [`a11y_on`]): for the things that have no debug selector (menu rows, books
/// on a shelf, a popup). As (left, top, right, bottom).
pub(crate) fn a11y_rect(cx: &mut VisualTestContext, role: Option<gpui::accesskit::Role>, label: &str) -> Option<(f32, f32, f32, f32)> {
    let scale = cx.update(|window, _| window.scale_factor());
    let update = cx.update(|window, _| window.last_a11y_tree_update().cloned())?;
    update
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some(label) && role.is_none_or(|r| node.role() == r))
        .and_then(|(_, node)| node.bounds().map(|b| (b.x0 as f32 / scale, b.y0 as f32 / scale, b.x1 as f32 / scale, b.y1 as f32 / scale)))
}

/// The top-left corner of [`a11y_rect`].
pub(crate) fn a11y_read(cx: &mut VisualTestContext, role: Option<gpui::accesskit::Role>, label: &str) -> Option<(f32, f32)> {
    a11y_rect(cx, role, label).map(|(left, top, _, _)| (left, top))
}

/// [`a11y_on`] and then [`a11y_read`]: the position of a labelled node when the scene is at rest.
pub(crate) fn a11y_pos(cx: &mut VisualTestContext, label: &str) -> Option<(f32, f32)> {
    a11y_on(cx);
    a11y_read(cx, None, label)
}

/// The top of the accessibility node labelled `label` (see [`a11y_pos`]).
pub(crate) fn a11y_top(cx: &mut VisualTestContext, label: &str) -> Option<f32> {
    a11y_pos(cx, label).map(|(_, top)| top)
}
