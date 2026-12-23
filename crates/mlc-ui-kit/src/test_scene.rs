//! A window for the tests of things that scroll (feature `test-support`): the scene of `mlc-ui-scroll` with the kit's
//! theme and key bindings installed, and ways to read back where things were drawn.
//!
//! The rule that surprises people is that events simulated back to back are ONE gesture: a test that scrolls one
//! container and then another at the same position puts [`pause`] between them (see [`mlc_ui_scroll::scene`]).

use gpui::{AnyElement, App, Entity, ScrollHandle, TestAppContext, VisualTestContext, Window};

pub use mlc_ui_scroll::scene::{Scene, event, notch, pause, redraw, swipe, wheel};

/// Opens a window (with the kit's key bindings and theme) that shows what `build` returns.
pub fn open(cx: &mut TestAppContext, build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> (Entity<Scene>, &mut VisualTestContext) {
    cx.update(crate::init);
    mlc_ui_scroll::scene::open(cx, build)
}

/// The vertical offset of a handle, in pixels.
pub fn y(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().y)
}

/// How far the element drawn with debug selector `content` is scrolled inside the one drawn with `viewport`:
/// its left minus the viewport's left, and its top minus the viewport's top.
pub fn scrolled(cx: &mut VisualTestContext, viewport: &'static str, content: &'static str) -> (f32, f32) {
    let v = cx.debug_bounds(viewport).unwrap_or_else(|| panic!("`{viewport}` was not drawn"));
    let c = cx.debug_bounds(content).unwrap_or_else(|| panic!("`{content}` was not drawn"));
    (f32::from(c.origin.x - v.origin.x), f32::from(c.origin.y - v.origin.y))
}

/// Turns accessibility on for the window and draws it once: from now on every frame builds the accessibility tree.
pub fn a11y_on(cx: &mut VisualTestContext) {
    cx.simulate_accessibility_activation();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// The bounds, in window pixels, of the accessibility node labelled `label` (with `role`, if given) in the LAST frame
/// drawn, without drawing another one (see [`a11y_on`]): for the things that have no debug selector (menu rows, books
/// on a shelf, a popup). As (left, top, right, bottom).
pub fn a11y_rect(cx: &mut VisualTestContext, role: Option<gpui::accesskit::Role>, label: &str) -> Option<(f32, f32, f32, f32)> {
    let scale = cx.update(|window, _| window.scale_factor());
    let update = cx.update(|window, _| window.last_a11y_tree_update().cloned())?;
    update
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some(label) && role.is_none_or(|r| node.role() == r))
        .and_then(|(_, node)| node.bounds().map(|b| (b.x0 as f32 / scale, b.y0 as f32 / scale, b.x1 as f32 / scale, b.y1 as f32 / scale)))
}

/// [`a11y_on`] and then the top-left corner of [`a11y_rect`]: where a labelled node is when the scene is at rest.
pub fn a11y_pos(cx: &mut VisualTestContext, label: &str) -> Option<(f32, f32)> {
    a11y_on(cx);
    a11y_rect(cx, None, label).map(|(left, top, _, _)| (left, top))
}

/// The top of the accessibility node labelled `label` (see [`a11y_pos`]).
pub fn a11y_top(cx: &mut VisualTestContext, label: &str) -> Option<f32> {
    a11y_pos(cx, label).map(|(_, top)| top)
}
