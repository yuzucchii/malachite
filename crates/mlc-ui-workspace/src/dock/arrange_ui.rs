//! The dock's arrangement modes, the header as a drag handle, the direction arrows, window-edge
//! drop strips and the dock-wide maximize. The tree logic is pure and lives in
//! [`crate::layout`]; this file wires it to the dock (fit checks, commit, rendering).

use gpui::{
    Anchor, AnyElement, App, AppContext as _, ClickEvent, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point,
    SharedString, StatefulInteractiveElement, Styled, Window, anchored, deferred, div, prelude::FluentBuilder, px,
};
use mlc_ui_theme::{Theme, icons as ic};

use super::{Dock, DockTip, DraggedDivider, NoPreview, WidgetDrag, glyph};
use crate::layout::{ArrangeOpts, Arrangement, Direction, Layout, Node, PaneId, SplitId};
use crate::sizing::{self, Minimum};
use crate::tab::Tab;

/// Width of the strips along the dock's edges that accept a dragged widget.
const EDGE_STRIP: f32 = 32.;
/// Size of a direction arrow button in a header.
const ARROW_SIZE: f32 = 24.;
/// Panes narrower than this show no arrows (they would crowd out the title).
const ARROWS_MIN_PANE: f32 = 300.;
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

fn shortcut_of(mode: Arrangement) -> String {
    let n = Arrangement::ALL.iter().position(|m| *m == mode).unwrap_or(0) + 1;
    mlc_ui_theme::keys::label(&format!("secondary-alt-{n}"))
}

impl Dock {
    // ── arrangement ────────────────────────────────────────────────

    pub fn arrangement(&self) -> Arrangement {
        self.arrangement
    }

    fn arrange_opts(&self) -> ArrangeOpts {
        let size = self.viewport.bounds().size;
        if size.width <= px(0.) || size.height <= px(0.) {
            return ArrangeOpts::default();
        }
        ArrangeOpts { area: (f32::from(size.width), f32::from(size.height)), ..ArrangeOpts::default() }
    }

    /// Arranges the whole dock: `Tiles` keeps the tree as it is (and frees it for splitting
    /// and dragging); `Grid`, `List` and `Cards` rebuild it from the panes in reading order,
    /// nothing is closed or lost. Choosing a flat mode again re-tiles it.
    pub fn set_arrangement(&mut self, mode: Arrangement, window: &mut Window, cx: &mut Context<Self>) {
        self.arrange_menu = false;
        if mode == self.arrangement && !mode.is_flat() {
            cx.notify();
            return;
        }
        self.maximized = None;
        self.arrangement = mode;
        let opts = self.arrange_opts();
        self.layout.arrange(mode, opts);
        self.commit(window, cx);
    }

    /// After a structural change: a flat arrangement is re-tidied when the number of panes
    /// changed (a widget opened or closed), so the grid or list never ends up half nested.
    pub(super) fn retidy(&mut self) {
        let panes = self.layout.pane_ids().len();
        if self.maximized.is_some_and(|p| self.layout.pane(p).is_none()) {
            self.maximized = None;
        }
        if self.arrangement.is_flat() && panes != self.arranged_panes {
            let opts = self.arrange_opts();
            self.layout.arrange(self.arrangement, opts);
        }
        self.arranged_panes = panes;
    }

    /// The pane in the dock's top-right corner: it carries the arrangement button.
    fn corner_pane(&self) -> Option<PaneId> {
        if let Some(p) = self.maximized {
            return Some(p);
        }
        let mut node = self.layout.root();
        loop {
            match node {
                Node::Tabs(t) => return Some(t.id),
                Node::Split(s) => node = if s.axis == crate::layout::Axis::Horizontal { s.children.last()? } else { s.children.first()? },
            }
        }
    }

    // ── maximize ────────────────────────────────────────────────────

    pub fn maximized_pane(&self) -> Option<PaneId> {
        self.maximized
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

    /// Whether the arrow `d` of `pane` does anything (not yet counting the room check).
    pub fn can_pull(&self, pane: PaneId, d: Direction) -> bool {
        let Some(tabs) = self.layout.pane(pane) else { return false };
        if self.arrangement.is_flat() {
            self.layout.neighbor(pane, d).is_some()
        } else if tabs.items.len() > 1 {
            true
        } else {
            self.layout.pull_plan(pane, d).is_some()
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
    /// a tab instead). Flat arrangements swap with the neighbour. Returns whether it moved.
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
        let moved = if self.arrangement.is_flat() {
            self.layout.swap_with_neighbor(pane, d)
        } else if several {
            return self.move_tab_to_split(tab, pane, d, window, cx).is_some();
        } else if self.layout.pull_plan(pane, d).is_some() && self.fits_after(cx, |sim| sim.pull(pane, d).is_some()) {
            self.layout.pull(pane, d).is_some()
        } else {
            false
        };
        if moved {
            self.commit(window, cx);
        }
        moved
    }

    // ── drops of the header handle and onto the window edges ────────

    /// Dropping a dragged pane (its header) on `target`. A drop on a strip with one widget
    /// moves that widget like a tab. Elsewhere `Center` swaps the two panes and an edge puts the
    /// pane before or after (flat arrangements) or beside (tiles) the target.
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
            super::DropZone::Edge(d) if self.arrangement.is_flat() => self.layout.reorder_pane(source, target, d.is_after()),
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
        if self.arrangement.is_flat() {
            return false;
        }
        let b = self.viewport.bounds();
        let strip = px(EDGE_STRIP);
        b.contains(&p) && (p.x - b.origin.x < strip || b.right() - p.x < strip || p.y - b.origin.y < strip || b.bottom() - p.y < strip)
    }

    // ── rendering ───────────────────────────────────────────────────

    /// The four edge strips, shown (highlighted) only while a compatible drag hovers them.
    pub(super) fn render_edge_strips(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.arrangement.is_flat() || self.maximized.is_some() {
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

    /// The four arrows at the right end of a header: always visible 24 px buttons with
    /// tooltips, dimmed when the move is not possible. Hidden while a drag is out and in panes
    /// too narrow to show them next to the title.
    pub(super) fn render_arrows(&self, pane: PaneId, title: &SharedString, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if cx.has_active_drag() {
            return gpui::Empty.into_any_element();
        }
        let narrow = self.pane_sizes.borrow().get(&pane.0).is_some_and(|s| s.width < px(ARROWS_MIN_PANE));
        if narrow {
            return gpui::Empty.into_any_element();
        }
        let c = &t.colors;
        let (hover, accent, text) = (c.hover, c.accent, c.text);
        let flat = self.arrangement.is_flat();
        let mut row = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .mr(px(4.))
            // Pressing an arrow is a click, never the start of a header drag.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for (i, (d, icon, name)) in ARROWS.into_iter().enumerate() {
            let enabled = self.can_pull(pane, d);
            let tip = SharedString::from(match (flat, enabled) {
                (true, true) => format!("Swap {name}"),
                (false, true) => format!("Move {name} (hold Shift to join the neighbour)"),
                (_, false) => format!("Nothing to move {name}"),
            });
            row = row.child(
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
                    .child(glyph(icon, 16.))
                    .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.pull_pane(pane, d, ev.modifiers().shift, window, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// The arrangement button of the corner pane and, when open, its menu.
    pub(super) fn render_arrange_control(&self, pane: PaneId, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.corner_pane() != Some(pane) {
            return None;
        }
        let c = &t.colors;
        let open = self.arrange_menu;
        let (hover, accent, text, selected) = (c.hover, c.accent, c.text, c.selected);
        let mode = self.arrangement;
        let tip = SharedString::from(format!("Arrange widgets: {}", mode.label()));
        let button = div()
            .id(("arrange", pane.0))
            .debug_selector(|| "dock-arrange".to_string())
            .role(gpui::Role::Button)
            .aria_label(format!("Arrange widgets, now {}", mode.label()))
            .aria_expanded(open)
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .h(px(24.))
            .px(px(6.))
            .mr(px(6.))
            .rounded(t.metrics.radius_sm)
            .text_size(t.metrics.text_xs)
            .text_color(if open { accent } else { c.text_muted })
            .bg(if open { c.accent_subtle } else { gpui::transparent_black() })
            .cursor_pointer()
            .hover(move |s| s.bg(hover).text_color(text))
            .focus_visible(move |s| s.bg(selected).text_color(accent))
            .child(glyph(ic::LAYOUT, 14.))
            .child(mode.label())
            // A press outside the menu closes it on mouse down; without a handler while it is
            // open, the same press cannot reopen it on mouse up.
            .when(!open, |d| {
                d.tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into()).on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.arrange_menu = true;
                    cx.notify();
                }))
            });
        let menu = open.then(|| {
            let rows = Arrangement::ALL.into_iter().map(|m| {
                let current = m == mode;
                div()
                    .id(("arrange-mode", m as u64))
                    .debug_selector(move || format!("dock-arrange:{}", m.label()))
                    .role(gpui::Role::MenuItem)
                    .aria_label(m.label())
                    .aria_selected(current)
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(t.metrics.row_height)
                    .px(px(8.))
                    .rounded(t.metrics.radius_sm)
                    .cursor_pointer()
                    .text_color(if current { accent } else { text })
                    .hover(move |s| s.bg(hover))
                    .child(div().w(px(14.)).children(current.then(|| glyph(ic::CHECK, 14.))))
                    .child(div().flex_1().child(m.label()))
                    .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(shortcut_of(m)))
                    .on_click(cx.listener(move |this, _, window, cx| this.set_arrangement(m, window, cx)))
            });
            let menu = div()
                .id("arrange-menu")
                .role(gpui::Role::Menu)
                .aria_label("Arrange widgets")
                .occlude()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.arrange_menu = false;
                    cx.notify();
                }))
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .w(px(220.))
                .p(px(6.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(c.border_strong)
                .bg(c.surface)
                .shadow_md()
                .font(t.ui_font())
                .text_size(t.metrics.text_base)
                .children(rows);
            div()
                .absolute()
                .top(px(30.))
                .right(px(8.))
                .w(px(0.))
                .h(px(0.))
                .child(deferred(anchored().anchor(Anchor::TopRight).snap_to_window_with_margin(px(10.)).child(menu)).priority(8))
        });
        Some(div().relative().flex_none().child(button).children(menu).into_any_element())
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
        let (hover_bg, accent, selected) = (c.accent_subtle, c.accent, c.selected);
        let line =
            div().bg(gpui::transparent_black()).when(horizontal, |d| d.w(px(1.)).h_full()).when(!horizontal, |d| d.h(px(1.)).w_full());
        let hit = div()
            .id(("divider-hit", (split.0 << 8) | handle as u64))
            .debug_selector(move || format!("dock-divider:{}:{}", split.0, handle))
            .role(gpui::Role::Splitter)
            .aria_label("Resize panels")
            .focusable()
            .tab_stop(true)
            .absolute()
            .occlude()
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
