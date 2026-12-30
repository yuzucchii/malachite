//! The header as a drag handle, the direction arrows, window-edge
//! drop strips and the dock-wide maximize. The tree logic is pure and lives in
//! [`crate::layout`]; this file wires it to the dock (fit checks, commit, rendering).

use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, Pixels, Point,
    SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, prelude::FluentBuilder, px,
};
use mlc_ui_theme::{ActiveTheme as _, Theme, icons as ic};

use super::header::control;
use super::{Dock, DockTip, DraggedDivider, NoPreview, WidgetDrag, glyph};
use crate::layout::{Direction, Layout, PaneId, SplitId};
use crate::sizing::{self, Minimum};
use crate::tab::Tab;

/// Width of the strips along the dock's edges that accept a dragged widget.
const EDGE_STRIP: f32 = 32.;
/// Size of a direction arrow button in a header.
pub(super) const ARROW_SIZE: f32 = 24.;
/// Panes narrower than this show no arrows (they would crowd out the title).
pub(super) const ARROWS_MIN_PANE: f32 = 300.;
/// The divider's grab area, across it (the gutter itself is `DIVIDER` wide).
const DIVIDER_HIT: f32 = 12.;
/// Keyboard step of a focused divider, as a share of the split: about 16 px of an 800 px split.
const KEY_STEP: f32 = 0.02;
const ARROWS: [(Direction, &str, &str); 4] = [
    (Direction::Left, ic::CHEVRON_LEFT, "left"),
    (Direction::Up, ic::CARET_UP, "up"),
    (Direction::Down, ic::CARET_DOWN, "down"),
    (Direction::Right, ic::CHEVRON_RIGHT, "right"),
];

impl Dock {
    /// After a structural change: leaves fullscreen when it hides the active pane, and forgets the header editor of a pane
    /// that is gone. (`commit` moves focus on right after, so an editor dropped with focus inside it costs nothing.)
    pub(super) fn retidy(&mut self) {
        self.show_active_pane();
        if self.header_editor.as_ref().is_some_and(|e| self.layout.pane(e.pane).is_none()) {
            self.header_editor = None;
        }
        if self.pane_menu.as_ref().is_some_and(|m| self.layout.pane(m.pane).is_none()) {
            self.pane_menu = None;
        }
    }

    // ── maximize ────────────────────────────────────────────────────

    pub fn maximized_pane(&self) -> Option<PaneId> {
        self.maximized
    }

    /// The active pane has the focus, so it is never out of sight: when another pane fills the dock (a view was opened or
    /// focused beside it), the layout comes back. Returns whether it did.
    pub(super) fn show_active_pane(&mut self) -> bool {
        let hidden = self.maximized.is_some_and(|pane| pane != self.layout.active_pane());
        if hidden {
            self.maximized = None;
        }
        hidden
    }

    /// Fills the dock with `pane` (every other pane keeps its place and state), or puts it back.
    pub fn toggle_maximize(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        if self.layout.pane(pane).is_none() {
            return;
        }
        self.maximized = if self.maximized == Some(pane) { None } else { Some(pane) };
        self.layout.set_active_pane(pane);
        cx.notify();
    }

    // ── direction arrows ────────────────────────────────────────────

    /// Whether the arrow `d` of `pane` does anything: there is a step to take that way, and the dock has the room for it.
    pub fn can_pull(&self, pane: PaneId, d: Direction, cx: &App) -> bool {
        let Some(tabs) = self.layout.pane(pane) else { return false };
        match tabs.active_item() {
            Some(tab) if tabs.items.len() > 1 => self.fits_beside(pane, d, tab.kind_str(), Some(tab.id()), cx),
            _ => self.layout.pull_plan(pane, d).is_some() && self.fits_after(cx, |sim| sim.pull(pane, d).is_some()),
        }
    }

    /// Whether the dock still holds its panes after `apply` ran on a copy of the tree made of
    /// kind minimums. An already overfull dock (it scrolls) may not grow any larger.
    pub(super) fn fits_after(&self, cx: &App, apply: impl FnOnce(&mut Layout<Minimum>) -> bool) -> bool {
        let mut sim = self.layout.map_items(|t| self.widget_minimum(t.kind_str(), cx));
        if !apply(&mut sim) {
            return false;
        }
        let available = self.viewport.bounds().size;
        if available.width <= px(0.) || available.height <= px(0.) {
            return true;
        }
        let before = self.minimum(self.layout.root(), cx);
        let Some(after) = sizing::minimum(sim.root(), &|m: &Minimum| Some(*m), None) else { return false };
        px(after.width) <= available.width.max(px(before.width)) && px(after.height) <= available.height.max(px(before.height))
    }

    /// Pulls the active widget of `pane` one step in `d` (`join`: into the neighbouring pane as
    /// a tab instead). Returns whether it moved.
    pub fn pull_pane(&mut self, pane: PaneId, d: Direction, join: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(tabs) = self.layout.pane(pane) else { return false };
        let Some(tab) = tabs.active_item().map(Tab::id) else { return false };
        let several = tabs.items.len() > 1;
        if join {
            return match self.layout.neighbor(pane, d) {
                Some(n) => self.move_tab(tab, n, usize::MAX, window, cx),
                None => false,
            };
        }
        if several {
            return self.move_tab_to_split(tab, pane, d, window, cx).is_some();
        }
        let moved = self.can_pull(pane, d, cx) && self.layout.pull(pane, d).is_some();
        if moved {
            // Fullscreen hides where it went.
            self.maximized = None;
            self.commit(window, cx);
        }
        moved
    }

    // ── drops of the header handle and onto the window edges ────────

    /// Dropping a dragged pane (its header) on `target`. A drop on a strip with one widget
    /// moves that widget like a tab. Elsewhere `Center` swaps the two panes and an edge puts the
    /// pane beside the target.
    pub(super) fn apply_pane_drop(
        &mut self,
        source: PaneId,
        target: PaneId,
        zone: super::DropZone,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(src), Some(_)) = (self.layout.pane(source), self.layout.pane(target)) else { return false };
        if index.is_some() {
            return match (src.items.len(), src.active_item().map(Tab::id)) {
                (1, Some(tab)) => {
                    let drag = WidgetDrag::Tab { dock: cx.entity_id(), tab, title: SharedString::default() };
                    self.apply_drop(&drag, target, zone, index, window, cx)
                }
                _ => false,
            };
        }
        if source == target {
            return false;
        }
        let done = match zone {
            super::DropZone::Center => self.layout.swap_panes(source, target),
            super::DropZone::Edge(d) => {
                self.fits_after(cx, |sim| sim.move_pane_to_split(source, target, d)) && self.layout.move_pane_to_split(source, target, d)
            }
        };
        if done {
            self.layout.set_active_pane(source);
            self.commit(window, cx);
        }
        done
    }

    /// Dropping a tab or a pane on one of the strips along the dock's edge: it becomes a strip
    /// along the whole edge (tiles only).
    fn drop_at_edge(&mut self, drag: &WidgetDrag, edge: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let dock_id = cx.entity_id();
        self.drop_target = None;
        let done = match drag {
            WidgetDrag::Pane { dock, pane, .. } if *dock == dock_id => {
                self.fits_after(cx, |sim| sim.dock_pane_to_edge(*pane, edge)) && self.layout.dock_pane_to_edge(*pane, edge)
            }
            WidgetDrag::Tab { dock, tab, .. } if *dock == dock_id => match self.locate_tab(*tab) {
                Some((from, ix)) => {
                    self.fits_after(cx, |sim| sim.dock_item_to_edge(from, ix, edge).is_some())
                        && self.layout.dock_item_to_edge(from, ix, edge).is_some()
                }
                None => false,
            },
            _ => false,
        };
        if done {
            self.commit(window, cx);
        } else {
            cx.notify();
        }
    }

    /// Whether `p` is within an edge strip of the dock (where a drop docks to the edge).
    pub(super) fn near_window_edge(&self, p: Point<Pixels>) -> bool {
        let b = self.viewport.bounds();
        let strip = px(EDGE_STRIP);
        b.contains(&p) && (p.x - b.origin.x < strip || b.right() - p.x < strip || p.y - b.origin.y < strip || b.bottom() - p.y < strip)
    }

    // ── rendering ───────────────────────────────────────────────────

    /// The four edge strips, shown (highlighted) only while a compatible drag hovers them.
    pub(super) fn render_edge_strips(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.maximized.is_some() {
            return Vec::new();
        }
        let dock_id = cx.entity_id();
        let (fill, line) = (t.colors.accent.opacity(0.35), t.colors.accent);
        [Direction::Left, Direction::Right, Direction::Up, Direction::Down]
            .into_iter()
            .enumerate()
            .map(|(i, edge)| {
                let strip = div().id(("dock-edge", i)).absolute();
                let strip = match edge {
                    Direction::Left => strip.left_0().top_0().bottom_0().w(px(EDGE_STRIP)),
                    Direction::Right => strip.right_0().top_0().bottom_0().w(px(EDGE_STRIP)),
                    Direction::Up => strip.top_0().left_0().right_0().h(px(EDGE_STRIP)),
                    Direction::Down => strip.bottom_0().left_0().right_0().h(px(EDGE_STRIP)),
                };
                strip
                    .drag_over::<WidgetDrag>(move |s, drag, _, _| {
                        let ours = matches!(drag, WidgetDrag::Tab { dock, .. } | WidgetDrag::Pane { dock, .. } if *dock == dock_id);
                        if ours { s.bg(fill).border_2().border_color(line) } else { s }
                    })
                    .on_drop(cx.listener(move |this, drag: &WidgetDrag, window, cx| this.drop_at_edge(drag, edge, window, cx)))
                    .into_any_element()
            })
            .collect()
    }

    /// One direction arrow of a header. The header decides whether the arrows are shown at all (not while a drag is out,
    /// not in panes too narrow to show them next to the title).
    pub(super) fn arrow_button(&self, pane: PaneId, d: Direction, title: &SharedString, cx: &mut Context<Self>) -> AnyElement {
        let (dock, title) = (cx.entity(), title.clone());
        // Built once the frame is laid out: whether there is room for the move depends on the size the dock has now.
        let arrow = gpui::container_query(move |_, _, cx| dock.update(cx, |dock, cx| dock.arrow(pane, d, &title, cx)));
        // A press is a click, never the start of a header drag (`control`).
        control(arrow.flex_none().size(px(ARROW_SIZE))).pr(px(super::header::ARROW_SLOT - ARROW_SIZE)).into_any_element()
    }

    /// The arrow itself: a 24 px button with a tooltip, dimmed when the move is not possible.
    fn arrow(&self, pane: PaneId, d: Direction, title: &SharedString, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = &cx.theme().clone();
        let (i, (_, icon, name)) =
            ARROWS.into_iter().enumerate().find(|(_, (dir, _, _))| *dir == d).expect("every direction has an arrow");
        let c = &t.colors;
        let (hover, accent, text) = (c.hover, c.focus, c.text);
        let enabled = self.can_pull(pane, d, cx);
        let join = if self.layout.neighbor(pane, d).is_some() { " (hold Shift to join the neighbour)" } else { "" };
        let step = self.layout.pane(pane).is_some_and(|p| p.items.len() > 1) || self.layout.pull_plan(pane, d).is_some();
        let tip = SharedString::from(match (enabled, step) {
            (true, _) => format!("Move {name}{join}"),
            (false, true) => format!("No room to move {name}{join}"),
            (false, false) => format!("Nothing to move {name}{join}"),
        });
        div()
            .id(("pull", pane.0 * 4 + i as u64))
            .debug_selector(move || format!("dock-arrow:{}:{name}", pane.0))
            .role(gpui::Role::Button)
            .aria_label(format!("Move {title} {name}"))
            .aria_disabled(!enabled)
            .focusable()
            .tab_stop(true)
            .flex()
            .items_center()
            .justify_center()
            .size(px(ARROW_SIZE))
            .rounded(t.metrics.radius_sm)
            .text_color(if enabled { c.text_muted } else { c.text_faint })
            .when(!enabled, |d| d.opacity(0.45))
            .focus_visible(move |s| s.bg(hover).text_color(accent))
            .when(enabled, |d| d.cursor_pointer().hover(move |s| s.bg(hover).text_color(text)))
            .child(
                glyph(icon, 16.)
                    .debug_selector(move || format!("dock-arrow-glyph:{}:{name}:{}", pane.0, if enabled { "on" } else { "off" })),
            )
            .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.pull_pane(pane, d, ev.modifiers().shift, window, cx);
            }))
    }

    /// A divider: a gutter of `DIVIDER` px that shows the line, with a wider invisible grab
    /// area on top (it also takes keyboard focus: arrows resize, double-click equalizes).
    pub(super) fn render_divider_handle(
        &self,
        dock: gpui::EntityId,
        split: SplitId,
        handle: usize,
        horizontal: bool,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &t.colors;
        let (hover_bg, accent, selected) = (c.accent_subtle, c.focus, c.selected);
        let line =
            div().bg(c.border).when(horizontal, |d| d.w(px(1.)).h_full()).when(!horizontal, |d| d.h(px(1.)).w_full());
        let hit = div()
            .id(("divider-hit", (split.0 << 8) | handle as u64))
            .debug_selector(move || format!("dock-divider:{}:{}", split.0, handle))
            .role(gpui::Role::Splitter)
            .aria_label("Resize panels")
            .focusable()
            .tab_stop(true)
            .absolute()
            // The grab area lies over the edges of both neighbours. It takes their presses, but the wheel is not for a
            // divider: it goes on to what is under the pointer there, or to the dock.
            .block_mouse_except_scroll()
            .when(horizontal, |d| d.top_0().bottom_0().left(px(-(DIVIDER_HIT - crate::sizing::DIVIDER) / 2.)).w(px(DIVIDER_HIT)).cursor_col_resize())
            .when(!horizontal, |d| d.left_0().right_0().top(px(-(DIVIDER_HIT - crate::sizing::DIVIDER) / 2.)).h(px(DIVIDER_HIT)).cursor_row_resize())
            .focus_visible(move |s| s.bg(selected))
            .on_drag(DraggedDivider { dock, split, handle }, |_, _, _, cx| cx.new(|_| NoPreview))
            // A widget released over a divider lands where its preview is.
            .on_drop(cx.listener(|this, drag: &WidgetDrag, window, cx| this.drop_current(drag, None, window, cx)))
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                if ev.click_count() >= 2 && this.layout.equalize_split(split) {
                    this.changed(cx);
                }
            }))
            .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, _, cx| {
                let (less, more) = if horizontal { ("left", "right") } else { ("up", "down") };
                let key = ev.keystroke.key.as_str();
                let step = if ev.keystroke.modifiers.shift { 4. * KEY_STEP } else { KEY_STEP };
                let delta = match key {
                    k if k == less => -step,
                    k if k == more => step,
                    _ => return,
                };
                cx.stop_propagation();
                if this.layout.resize_by(split, handle, delta, 0.08) {
                    this.changed(cx);
                }
            }));
        div()
            .id(("divider", handle))
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(horizontal, |d| d.w(px(crate::sizing::DIVIDER)).h_full())
            .when(!horizontal, |d| d.h(px(crate::sizing::DIVIDER)).w_full())
            .rounded_full()
            .hover(move |s| s.bg(hover_bg))
            .group("pane-divider")
            .child(line.group_hover("pane-divider", move |s| s.bg(accent)))
            // Deferred: painted (and hit) after the neighbouring panes, so the part of the grab
            // area that overlaps them still catches the pointer.
            .child(deferred(hit).priority(2))
            .into_any_element()
    }
}
