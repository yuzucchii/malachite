//! Dragging widgets around the dock: the pure geometry (which of the four sides a point
//! falls on, how big the ghost is, what the preview covers), the ghost that follows the
//! cursor, the drop preview, and the dock's drag state (pointer tracking, drop, cancel).
//!
//! A drag over a pane has exactly four targets, the pane's left, right, upper and lower
//! half (the nearest edge); there is no "merge as tab" target. Tab strips of several tabs
//! keep their own insertion gaps for reordering ([`Dock::render_tab`]).

use gpui::{
    AnyElement, App, AppContext as _, Context, CursorStyle, DragMoveEvent, Entity, FontWeight, IntoElement,
    ParentElement, Pixels, Point, Render, SharedString, Styled, Window, div, prelude::FluentBuilder, px, relative,
};
use mlc_ui_theme::{ActiveTheme, Theme, icons as ic};

use super::{Dock, DropZone, TAB_BAR_HEIGHT, WidgetDrag, glyph};
use crate::layout::{Direction, PaneId};

/// Share of the window the ghost may cover, per side.
const GHOST_MAX_SHARE: f32 = 0.6;
/// The ghost never gets smaller than this (a tiny widget is still easy to see and to grab).
const GHOST_MIN: (f32, f32) = (180., 120.);
/// Size used when a pane has not been painted yet.
const GHOST_FALLBACK: (f32, f32) = (360., 240.);
/// The original pane while its ghost is out.
pub(super) const DRAGGED_OPACITY: f32 = 0.35;
/// The ghost (whole widget, semi-transparent).
const GHOST_OPACITY: f32 = 0.8;

/// Where and how large the ghost is drawn, in pixels relative to the cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GhostGeometry {
    pub width: f32,
    pub height: f32,
    /// Offset of the ghost's top-left from where the original widget's top-left would be
    /// (non-zero only when the ghost is smaller than the widget): keeps the grab point
    /// under the cursor.
    pub shift_x: f32,
    pub shift_y: f32,
}

/// The ghost for a widget of `pane` px, grabbed at `grab` px from its top-left corner, in a
/// window of `window` px: same size as the widget, capped to 60 % of the window, and the grab
/// point scaled with it so the ghost is held where the user took hold of it.
pub(super) fn ghost_geometry(pane: (f32, f32), grab: (f32, f32), window: (f32, f32)) -> GhostGeometry {
    let (pw, ph) = if pane.0 > 1. && pane.1 > 1. { pane } else { GHOST_FALLBACK };
    let cap_w = (window.0 * GHOST_MAX_SHARE).max(GHOST_MIN.0);
    let cap_h = (window.1 * GHOST_MAX_SHARE).max(GHOST_MIN.1);
    let (width, height) = (pw.min(cap_w).max(GHOST_MIN.0.min(pw)), ph.min(cap_h).max(GHOST_MIN.1.min(ph)));
    let (gx, gy) = (grab.0.clamp(0., pw), grab.1.clamp(0., ph));
    GhostGeometry { width, height, shift_x: gx - gx * width / pw, shift_y: gy - gy * height / ph }
}

/// The part of a pane (as fractions `(left, top, width, height)`) a drop on `zone` takes.
pub(super) fn preview_fractions(zone: DropZone) -> (f32, f32, f32, f32) {
    match zone {
        DropZone::Edge(Direction::Left) => (0., 0., 0.5, 1.),
        DropZone::Edge(Direction::Right) => (0.5, 0., 0.5, 1.),
        DropZone::Edge(Direction::Up) => (0., 0., 1., 0.5),
        DropZone::Edge(Direction::Down) => (0., 0.5, 1., 0.5),
        DropZone::Center => (0., 0., 1., 1.),
    }
}

/// The preview's label: "Left of Chat". Flat arrangements order panes instead of nesting.
pub(super) fn zone_label(zone: DropZone, flat: bool, target: &str) -> String {
    let target = if target.is_empty() { "this widget" } else { target };
    match zone {
        DropZone::Edge(Direction::Left | Direction::Up) if flat => format!("Before {target}"),
        DropZone::Edge(Direction::Right | Direction::Down) if flat => format!("After {target}"),
        DropZone::Edge(Direction::Left) => format!("Left of {target}"),
        DropZone::Edge(Direction::Right) => format!("Right of {target}"),
        DropZone::Edge(Direction::Up) => format!("Above {target}"),
        DropZone::Edge(Direction::Down) => format!("Below {target}"),
        DropZone::Center => format!("Into {target}"),
    }
}

/// The pointer's position in `bounds` as fractions of its width and height.
pub(super) fn fractions(pos: Point<Pixels>, bounds: gpui::Bounds<Pixels>) -> (f32, f32) {
    let x = f32::from(pos.x - bounds.origin.x) / f32::from(bounds.size.width).max(1.0);
    let y = f32::from(pos.y - bounds.origin.y) / f32::from(bounds.size.height).max(1.0);
    (x, y)
}

/// The floating copy of the widget that follows the cursor: a card of the widget's own size
/// with its real header (grip, icon, title) and a frosted body. The live widget is never
/// rendered a second time (a terminal or an editor would lose its state and focus).
pub struct WidgetGhost {
    title: SharedString,
    icon: Option<SharedString>,
    geometry: GhostGeometry,
    dock: gpui::WeakEntity<Dock>,
}

impl Render for WidgetGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let g = self.geometry;
        // The ghost itself says where the widget will land (the preview may be hidden under it).
        let label = self.dock.upgrade().and_then(|dock| dock.read(cx).drop_label(cx));
        div()
            .relative()
            .left(px(g.shift_x))
            .top(px(g.shift_y))
            .w(px(g.width))
            .h(px(g.height))
            .opacity(GHOST_OPACITY)
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(t.metrics.radius_lg)
            .border_2()
            .border_color(c.accent)
            .bg(c.surface)
            .shadow_lg()
            .font(t.ui_font())
            .text_color(c.text)
            .cursor_grabbing()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .h(px(TAB_BAR_HEIGHT))
                    .px(px(12.))
                    .bg(c.elevated)
                    .border_b_1()
                    .border_color(c.border)
                    .child(grip(c.text_muted))
                    .when_some(self.icon.clone(), |d, icon| d.child(glyph(icon, 18.).text_color(c.accent)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(t.metrics.text_base + px(1.))
                            .child(self.title.clone()),
                    )
                    .children(label.map(|label| {
                        div()
                            .ml_auto()
                            .flex_none()
                            .px(px(10.))
                            .py(px(4.))
                            .rounded_full()
                            .bg(c.accent)
                            .text_color(c.accent_text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(t.metrics.text_sm)
                            .child(label)
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(c.accent_subtle)
                    .text_color(c.text_faint)
                    .child(glyph(self.icon.clone().unwrap_or_else(|| ic::LAYOUT.into()), 40.)),
            )
    }
}

/// Six dots in two columns: the "you can grab this" mark at the left of a header.
pub(super) fn grip(color: gpui::Hsla) -> gpui::Div {
    let dot = move || div().size(px(3.)).rounded_full().bg(color);
    let column = move || div().flex().flex_col().gap(px(3.)).child(dot()).child(dot()).child(dot());
    div().flex().flex_none().items_center().gap(px(3.)).px(px(2.)).child(column()).child(column())
}

impl Dock {
    /// The drag preview for the header of `pane`: the ghost of its widget. `dim` marks the
    /// pane as the one being moved (a whole-pane drag).
    pub(super) fn ghost_constructor(
        &self,
        pane: PaneId,
        title: SharedString,
        icon: Option<SharedString>,
        dim: bool,
        cx: &Context<Self>,
    ) -> impl Fn(&WidgetDrag, Point<Pixels>, &mut Window, &mut App) -> Entity<WidgetGhost> + 'static {
        let size = self.pane_sizes.borrow().get(&pane.0).copied();
        let dock = cx.weak_entity();
        move |_, grab, window, cx| {
            let window_size = window.viewport_size();
            let pane_size = size.map_or((0., 0.), |s| (f32::from(s.width), f32::from(s.height)));
            let geometry =
                ghost_geometry(pane_size, (f32::from(grab.x), f32::from(grab.y)), (f32::from(window_size.width), f32::from(window_size.height)));
            if dim {
                let _ = dock.update(cx, |this, cx| {
                    this.dragging = Some(pane);
                    cx.notify();
                });
            }
            let (title, icon) = (title.clone(), icon.clone());
            cx.new(|_| WidgetGhost { title, icon, geometry, dock: dock.clone() })
        }
    }

    /// The translucent rectangle showing where the dragged widget will land, with its label.
    pub(super) fn render_drop_preview(&self, zone: DropZone, target: &str, t: &Theme) -> AnyElement {
        let c = &t.colors;
        let (left, top, width, height) = preview_fractions(zone);
        let flat = self.arrangement.is_flat();
        div()
            .absolute()
            .left(relative(left))
            .top(relative(top))
            .w(relative(width))
            .h(relative(height))
            .p(px(6.))
            .child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(t.metrics.radius_lg)
                    .border_2()
                    .border_color(c.accent)
                    .bg(c.accent.opacity(0.26))
                    .child(
                        div()
                            .px(px(14.))
                            .py(px(7.))
                            .rounded_full()
                            .bg(c.accent)
                            .text_color(c.accent_text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(t.metrics.text_base)
                            .shadow_md()
                            .child(zone_label(zone, flat, target)),
                    ),
            )
            .into_any_element()
    }

    /// Pointer tracking while a widget is dragged over `pane`: keeps exactly one drop target
    /// (or none), identical for the preview and the drop.
    pub(super) fn drag_over_pane(
        &mut self,
        e: &DragMoveEvent<WidgetDrag>,
        pane: PaneId,
        frameless: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dock_id = cx.entity_id();
        let drag = e.drag(cx).clone();
        if !drag.allowed(dock_id, frameless) {
            // E.g. a tree row over the sidebar: that pane takes it itself, so no target here.
            if e.bounds.contains(&e.event.position) {
                self.set_drop_target(None, false, cx);
            }
            return;
        }
        if let WidgetDrag::Pane { pane: source, .. } = &drag
            && self.dragging != Some(*source)
        {
            self.dragging = Some(*source);
            cx.notify();
        }
        let _ = cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
        let pos = e.event.position;
        let inside = e.bounds.contains(&pos);
        // The strips along the dock's edge take the drop (window edge zones).
        if !matches!(drag, WidgetDrag::View { .. }) && self.near_window_edge(pos) {
            self.set_drop_target(None, false, cx);
            return;
        }
        let own = matches!(drag, WidgetDrag::Pane { pane: source, .. } if source == pane);
        if own {
            // Over its own pane there is nothing to drop on. Only that pane may say so: the
            // pointer can be over another pane whose handler already ran.
            if inside {
                self.set_drop_target(None, false, cx);
            }
            return;
        }
        let is_pane = matches!(drag, WidgetDrag::Pane { .. });
        if inside {
            let (x, y) = fractions(pos, e.bounds);
            let zone = DropZone::from_fractions(x, y);
            let DropZone::Edge(dir) = zone else { return };
            let target = self.can_drop_beside(&drag, pane, dir, dock_id, cx).then_some((pane, zone));
            self.set_drop_target(target, is_pane, cx);
        } else if self.drop_target.is_some_and(|(p, _)| p == pane) {
            self.set_drop_target(None, false, cx);
        }
    }

    fn set_drop_target(&mut self, target: Option<(PaneId, DropZone)>, is_pane: bool, cx: &mut Context<Self>) {
        if self.drop_target != target || (target.is_some() && self.drop_is_pane != is_pane) {
            self.drop_target = target;
            self.drop_is_pane = is_pane;
            cx.notify();
        }
    }

    /// A drop on the dock: lands where the preview was. `over` is the pane the pointer is
    /// released on (`None` over a divider or the gap between cards: the preview decides). No
    /// preview, or a preview on another pane, means nothing happens and the drag state ends.
    pub(super) fn drop_current(&mut self, drag: &WidgetDrag, over: Option<PaneId>, window: &mut Window, cx: &mut Context<Self>) {
        self.dragging = None;
        match self.drop_target {
            Some((pane, zone)) if over.is_none_or(|p| p == pane) => self.drop_drag(drag, pane, zone, None, window, cx),
            _ => {
                self.drop_target = None;
                cx.notify();
            }
        }
    }

    /// Forgets all drag state (the drag was released outside the dock or cancelled with
    /// Escape). The layout is never touched.
    pub(super) fn cancel_drag(&mut self, cx: &mut Context<Self>) {
        if self.drop_target.take().is_some() | self.dragging.take().is_some() {
            cx.notify();
        }
    }

    /// Escape during a drag: ends it without dropping.
    pub(super) fn escape_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !cx.has_active_drag() {
            return false;
        }
        cx.stop_active_drag(window);
        self.cancel_drag(cx);
        true
    }

    /// "Left of Chat": what dropping right now would do, if anything.
    pub(super) fn drop_label(&self, cx: &App) -> Option<String> {
        let (pane, zone) = self.drop_target?;
        let title = self.layout.pane(pane)?.active_item().map(|tab| tab.title(cx)).unwrap_or_default();
        Some(zone_label(zone, self.arrangement.is_flat(), &title))
    }

    /// Where the dragged widget would land right now (pane, side), while a drag is out.
    pub fn drop_preview(&self) -> Option<(PaneId, DropZone)> {
        self.drop_target
    }

    /// The pane whose header is being dragged (it is drawn dimmed meanwhile).
    pub fn dragged_pane(&self) -> Option<PaneId> {
        self.dragging
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_point_has_exactly_one_of_four_sides() {
        let edge = |x, y| DropZone::from_fractions(x, y);
        assert_eq!(edge(0.05, 0.5), DropZone::Edge(Direction::Left));
        assert_eq!(edge(0.95, 0.5), DropZone::Edge(Direction::Right));
        assert_eq!(edge(0.5, 0.05), DropZone::Edge(Direction::Up));
        assert_eq!(edge(0.5, 0.95), DropZone::Edge(Direction::Down));
        // The outer third of each side is that side, also near the corners' shorter axis.
        assert_eq!(edge(0.30, 0.5), DropZone::Edge(Direction::Left));
        assert_eq!(edge(0.5, 0.30), DropZone::Edge(Direction::Up));
        assert_eq!(edge(0.10, 0.20), DropZone::Edge(Direction::Left));
        assert_eq!(edge(0.20, 0.10), DropZone::Edge(Direction::Up));
        // The middle is never a "tab" zone, and every point of a grid is some edge.
        for i in 0..=20 {
            for j in 0..=20 {
                assert!(matches!(edge(i as f32 / 20., j as f32 / 20.), DropZone::Edge(_)));
            }
        }
        // Out-of-range input (a pointer a pixel outside) is clamped, not a panic.
        assert_eq!(edge(-3., 0.5), DropZone::Edge(Direction::Left));
        assert_eq!(edge(4., 0.5), DropZone::Edge(Direction::Right));
        // Exactly the centre: a stable answer.
        assert_eq!(edge(0.5, 0.5), DropZone::Edge(Direction::Left));
    }

    #[test]
    fn the_preview_covers_the_half_that_the_widget_will_take() {
        assert_eq!(preview_fractions(DropZone::Edge(Direction::Left)), (0., 0., 0.5, 1.));
        assert_eq!(preview_fractions(DropZone::Edge(Direction::Right)), (0.5, 0., 0.5, 1.));
        assert_eq!(preview_fractions(DropZone::Edge(Direction::Up)), (0., 0., 1., 0.5));
        assert_eq!(preview_fractions(DropZone::Edge(Direction::Down)), (0., 0.5, 1., 0.5));
    }

    #[test]
    fn labels_name_the_target_and_the_side() {
        assert_eq!(zone_label(DropZone::Edge(Direction::Left), false, "Chat"), "Left of Chat");
        assert_eq!(zone_label(DropZone::Edge(Direction::Down), false, "Chat"), "Below Chat");
        assert_eq!(zone_label(DropZone::Edge(Direction::Up), true, "Chat"), "Before Chat");
        assert_eq!(zone_label(DropZone::Edge(Direction::Right), true, ""), "After this widget");
    }

    #[test]
    fn the_ghost_is_as_big_as_the_widget_but_at_most_sixty_percent_of_the_window() {
        let g = ghost_geometry((400., 300.), (40., 20.), (1600., 1000.));
        assert_eq!((g.width, g.height, g.shift_x, g.shift_y), (400., 300., 0., 0.));
        // A widget bigger than 60 % of the window is capped; the grab point scales with it.
        let g = ghost_geometry((1500., 900.), (750., 450.), (1600., 1000.));
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert!(near(g.width, 960.) && near(g.height, 600.), "{g:?}");
        assert!(near(g.shift_x, 750. - 750. * 960. / 1500.) && near(g.shift_y, 450. - 450. * 600. / 900.), "{g:?}");
        assert!(g.shift_x >= 0. && g.shift_y >= 0.);
        // The cursor stays inside the ghost.
        assert!(750. - g.shift_x <= g.width && 450. - g.shift_y <= g.height);
        // Not painted yet: a sensible default. A tiny window never makes it vanish.
        let g = ghost_geometry((0., 0.), (5., 5.), (300., 200.));
        assert!(g.width >= 180. && g.height >= 120.);
    }
}
