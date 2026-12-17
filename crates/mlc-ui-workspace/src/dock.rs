//! The `Dock` entity: renders a `Layout<AnyWidget>` as splits and tabbed panes.

use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, EntityId, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, MouseButton, MouseUpEvent, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, prelude::FluentBuilder, px, relative,
};
use mlc_ui_theme::{ActiveTheme, Theme};
use serde_json::Value;

use crate::actions::*;
use crate::layout::{Axis, Direction, Layout, Node, PaneId, SplitId, TabsNode};
use crate::widget::{AnyWidget, WidgetRegistry};
use crate::{LayoutSnapshot, WidgetSnapshot};

/// Events emitted by the [`Dock`].
#[derive(Clone, Debug, PartialEq)]
pub enum DockEvent {
    /// The tree, sizes, tab order or active tab changed — persist `Dock::snapshot` (debounce it).
    /// Divider drags emit this once when the drag ends.
    LayoutChanged,
    /// A widget was removed from the dock (and dropped unless the caller kept a handle).
    WidgetClosed(EntityId),
}

/// Where a dragged tab will land within a pane's content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropZone {
    /// Into the pane as a new tab.
    Center,
    /// Into a new pane split off on that side.
    Edge(Direction),
}

impl DropZone {
    /// Zone for a point given as fractions (0..1) of the pane's width/height.
    pub fn from_fractions(x: f32, y: f32) -> DropZone {
        const EDGE: f32 = 0.25;
        let candidates = [(x, Direction::Left), (1.0 - x, Direction::Right), (y, Direction::Up), (1.0 - y, Direction::Down)];
        let (dist, dir) = candidates.into_iter().fold((f32::MAX, Direction::Left), |best, c| if c.0 < best.0 { c } else { best });
        if dist < EDGE { DropZone::Edge(dir) } else { DropZone::Center }
    }
}

/// Drag payload of a split divider.
#[derive(Clone, Copy, Debug)]
struct DraggedDivider {
    dock: EntityId,
    split: SplitId,
    handle: usize,
}

/// Drag payload of a tab.
#[derive(Clone, Debug)]
struct DraggedTab {
    dock: EntityId,
    widget: EntityId,
    title: SharedString,
}

/// Invisible drag preview for dividers.
struct NoPreview;

impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// Floating tab shown while dragging.
struct TabGhost {
    title: SharedString,
}

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .px(t.metrics.gap)
            .py(t.metrics.gap_sm)
            .rounded(t.metrics.radius_sm)
            .bg(t.colors.elevated)
            .border_1()
            .border_color(t.colors.accent)
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.text)
            .shadow_md()
            .child(self.title.clone())
    }
}

const TAB_BAR_HEIGHT: f32 = 32.;
const DIVIDER: f32 = 5.;

/// A dock: a tree of splits whose leaves are tabbed panes of widgets.
pub struct Dock {
    layout: Layout<AnyWidget>,
    focus_handle: FocusHandle,
    /// Pane whose "+" menu is open.
    add_menu: Option<PaneId>,
    /// Current drop target while a tab is dragged over a pane.
    drop_target: Option<(PaneId, DropZone)>,
    /// Minimum pane extent enforced when dragging dividers.
    min_pane_size: Pixels,
    /// A divider drag is in progress (LayoutChanged is emitted when it ends).
    resizing: bool,
}

impl EventEmitter<DockEvent> for Dock {}

impl Focusable for Dock {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Dock {
    /// An empty dock (one empty pane).
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            layout: Layout::new(),
            focus_handle: cx.focus_handle(),
            add_menu: None,
            drop_target: None,
            min_pane_size: px(120.),
            resizing: false,
        }
    }

    /// A dock restored from `snapshot`, building widgets through the [`WidgetRegistry`].
    pub fn from_snapshot(snapshot: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut dock = Self::new(window, cx);
        dock.layout = Self::build_layout(snapshot, window, cx);
        dock
    }

    fn build_layout(snapshot: LayoutSnapshot, window: &mut Window, cx: &mut App) -> Layout<AnyWidget> {
        let tree = snapshot.root.map(&mut |w: WidgetSnapshot| WidgetRegistry::build(&w.kind, w.state, window, cx));
        Layout::from_snapshot(tree, snapshot.active_pane)
    }

    /// Serializable snapshot of the current layout (calls every widget's `save_state`).
    pub fn snapshot(&self, cx: &App) -> LayoutSnapshot {
        let (root, active_pane) = self.layout.to_snapshot(|w| w.snapshot(cx));
        LayoutSnapshot { version: LayoutSnapshot::VERSION, root, active_pane }
    }

    /// Replaces the whole layout (all current widgets are dropped).
    pub fn restore(&mut self, snapshot: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) {
        let old: Vec<EntityId> = self.layout.items().into_iter().map(|(_, _, w)| w.entity_id()).collect();
        self.layout = Self::build_layout(snapshot, window, cx);
        self.add_menu = None;
        self.drop_target = None;
        for id in old {
            cx.emit(DockEvent::WidgetClosed(id));
        }
        self.changed(cx);
    }

    /// Read access to the tree.
    pub fn layout(&self) -> &Layout<AnyWidget> {
        &self.layout
    }

    pub fn active_pane(&self) -> PaneId {
        self.layout.active_pane()
    }

    /// The active widget of the active pane.
    pub fn active_widget(&self) -> Option<AnyWidget> {
        self.layout.active_item().cloned()
    }

    /// All widgets, depth first.
    pub fn widgets(&self) -> Vec<AnyWidget> {
        self.layout.items().into_iter().map(|(_, _, w)| w.clone()).collect()
    }

    /// First widget of the given kind.
    pub fn find_widget_by_kind(&self, kind: &str, cx: &App) -> Option<AnyWidget> {
        self.layout.items().into_iter().find(|(_, _, w)| w.kind(cx).as_ref() == kind).map(|(_, _, w)| w.clone())
    }

    /// Location of a widget.
    pub fn locate(&self, widget: EntityId) -> Option<(PaneId, usize)> {
        self.layout.find(|w| w.entity_id() == widget)
    }

    /// Minimum pane size enforced while dragging dividers (default 120px).
    pub fn set_min_pane_size(&mut self, size: Pixels) {
        self.min_pane_size = size;
    }

    /// Adds a widget as a new tab in `pane` (default: the active pane), activates and focuses it.
    pub fn add_widget(&mut self, widget: AnyWidget, pane: Option<PaneId>, window: &mut Window, cx: &mut Context<Self>) -> PaneId {
        let pane = pane.unwrap_or(self.layout.active_pane());
        let (pane, _) = self.layout.add_item(pane, widget, true);
        self.focus_active(window, cx);
        self.changed(cx);
        pane
    }

    /// Adds a widget in a new pane split off `pane` (default: the active pane) in `direction`.
    pub fn add_widget_split(
        &mut self,
        widget: AnyWidget,
        pane: Option<PaneId>,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let pane = pane.unwrap_or(self.layout.active_pane());
        let new = match self.layout.split(pane, direction, widget.clone()) {
            Some(new) => new,
            None => self.layout.add_item(self.layout.active_pane(), widget, true).0,
        };
        self.focus_active(window, cx);
        self.changed(cx);
        new
    }

    /// Builds a widget of `kind` via the registry and adds it as a tab.
    pub fn open_kind(&mut self, kind: &str, state: Value, pane: Option<PaneId>, window: &mut Window, cx: &mut Context<Self>) -> AnyWidget {
        let widget = WidgetRegistry::build(kind, state, window, cx);
        self.add_widget(widget.clone(), pane, window, cx);
        widget
    }

    /// Activates (and focuses) the first widget of `kind`, or opens one with `state` if none exists.
    pub fn activate_or_open_kind(&mut self, kind: &str, state: Value, window: &mut Window, cx: &mut Context<Self>) -> AnyWidget {
        if let Some(w) = self.find_widget_by_kind(kind, cx) {
            self.activate_widget(w.entity_id(), window, cx);
            w
        } else {
            self.open_kind(kind, state, None, window, cx)
        }
    }

    /// Activates the tab holding `widget`, makes its pane active and focuses it.
    pub fn activate_widget(&mut self, widget: EntityId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((pane, ix)) = self.locate(widget) else { return false };
        self.activate_tab(pane, ix, window, cx);
        true
    }

    fn activate_tab(&mut self, pane: PaneId, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.layout.pane(pane).map(|p| p.active);
        if self.layout.activate_item(pane, ix) {
            self.focus_active(window, cx);
            if before != Some(ix) {
                self.changed(cx);
            } else {
                cx.notify();
            }
        }
    }

    /// Removes a widget from the dock. Returns false if it isn't in this dock.
    pub fn close_widget(&mut self, widget: EntityId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((pane, ix)) = self.locate(widget) else { return false };
        self.layout.remove_item(pane, ix);
        cx.emit(DockEvent::WidgetClosed(widget));
        self.focus_active(window, cx);
        self.changed(cx);
        true
    }

    /// Closes a pane and all its widgets (the root pane is just emptied).
    pub fn close_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let removed = self.layout.close_pane(pane);
        for w in &removed {
            cx.emit(DockEvent::WidgetClosed(w.entity_id()));
        }
        self.focus_active(window, cx);
        self.changed(cx);
    }

    /// Duplicates the active widget (rebuilt from its kind + saved state) into a new pane.
    pub fn split_active(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) -> Option<PaneId> {
        let active = self.layout.active_item()?.clone();
        let snap = active.snapshot(cx);
        let copy = WidgetRegistry::build_snapshot(snap, window, cx);
        Some(self.add_widget_split(copy, None, direction, window, cx))
    }

    /// Moves a widget to `pane` at `index` (clamped).
    pub fn move_widget(&mut self, widget: EntityId, pane: PaneId, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((from, ix)) = self.locate(widget) else { return false };
        if !self.layout.move_item(from, ix, pane, index) {
            return false;
        }
        self.focus_active(window, cx);
        self.changed(cx);
        true
    }

    /// Moves a widget into a new pane split off `target` in `direction`.
    pub fn move_widget_to_split(
        &mut self,
        widget: EntityId,
        target: PaneId,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let (from, ix) = self.locate(widget)?;
        let new = self.layout.move_item_to_split(from, ix, target, direction)?;
        self.focus_active(window, cx);
        self.changed(cx);
        Some(new)
    }

    /// Makes `pane` active and focuses its active widget.
    pub fn focus_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.layout.set_active_pane(pane) {
            return false;
        }
        self.focus_active(window, cx);
        cx.notify();
        true
    }

    /// Focuses the active widget's focus handle, or the dock itself.
    pub fn focus_active(&self, window: &mut Window, cx: &mut App) {
        let handle = self.layout.active_item().and_then(|w| w.focus_handle(cx)).unwrap_or_else(|| self.focus_handle.clone());
        if !handle.contains_focused(window, cx) {
            window.focus(&handle, cx);
        }
    }

    /// Finish a divider drag: the new sizes count as one layout change.
    fn end_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing {
            self.resizing = false;
            self.changed(cx);
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(DockEvent::LayoutChanged);
        cx.notify();
    }

    // ── actions ─────────────────────────────────────────────────────

    fn split_dir(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.split_active(d, window, cx);
    }

    fn move_active_tab(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.active_pane();
        let Some(tabs) = self.layout.pane(pane) else { return };
        let Some(w) = tabs.active_item().map(|w| w.entity_id()) else { return };
        if tabs.items.len() > 1 {
            self.move_widget_to_split(w, pane, d, window, cx);
        } else if let Some(n) = self.layout.neighbor(pane, d) {
            self.move_widget(w, n, usize::MAX, window, cx);
        }
    }

    fn focus_dir(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(n) = self.layout.neighbor(self.layout.active_pane(), d) {
            self.focus_pane(n, window, cx);
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(w) = self.layout.active_item().cloned()
            && w.closable(cx)
        {
            self.close_widget(w.entity_id(), window, cx);
        }
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout.activate_relative(self.layout.active_pane(), delta) {
            self.focus_active(window, cx);
            self.changed(cx);
        }
    }

    // ── drag & drop ────────────────────────────────────────────────

    fn drop_tab(&mut self, tab: &DraggedTab, pane: PaneId, zone: DropZone, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_target = None;
        if tab.dock != cx.entity_id() {
            cx.notify();
            return;
        }
        match zone {
            DropZone::Center => {
                if self.locate(tab.widget).map(|(p, _)| p) != Some(pane) {
                    self.move_widget(tab.widget, pane, usize::MAX, window, cx);
                }
            }
            DropZone::Edge(d) => {
                self.move_widget_to_split(tab.widget, pane, d, window, cx);
            }
        }
        cx.notify();
    }

    // ── rendering ──────────────────────────────────────────────────

    fn render_node(&self, node: &Node<AnyWidget>, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match node {
            Node::Tabs(tabs) => self.render_pane(tabs, t, window, cx),
            Node::Split(s) => {
                let split_id = s.id;
                let axis = s.axis;
                let horizontal = axis == Axis::Horizontal;
                let dock_id = cx.entity_id();
                let mut container = div()
                    .id(("split", split_id.0))
                    .flex()
                    .size_full()
                    .overflow_hidden()
                    .when(horizontal, |d| d.flex_row())
                    .when(!horizontal, |d| d.flex_col())
                    .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<DraggedDivider>, _window, cx| {
                        let d = *e.drag(cx);
                        if d.dock != dock_id || d.split != split_id {
                            return;
                        }
                        let (pos, origin, extent) = if horizontal {
                            (e.event.position.x, e.bounds.origin.x, e.bounds.size.width)
                        } else {
                            (e.event.position.y, e.bounds.origin.y, e.bounds.size.height)
                        };
                        let extent = f32::from(extent);
                        if extent <= 1.0 {
                            return;
                        }
                        let frac = f32::from(pos - origin) / extent;
                        let min = (f32::from(this.min_pane_size) / extent).min(0.45);
                        this.resizing = true;
                        if this.layout.set_split_position(split_id, d.handle, frac, min) {
                            cx.notify();
                        }
                    }));
                let n = s.children.len();
                for (i, (child, size)) in s.children.iter().zip(&s.sizes).enumerate() {
                    container = container.child(
                        div()
                            .flex()
                            .flex_basis(relative(*size))
                            .flex_shrink(1.)
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .overflow_hidden()
                            .when(horizontal, |d| d.h_full())
                            .when(!horizontal, |d| d.w_full())
                            .child(self.render_node(child, t, window, cx)),
                    );
                    if i + 1 < n {
                        container = container.child(self.render_divider(dock_id, split_id, i, horizontal, t));
                    }
                }
                container.into_any_element()
            }
        }
    }

    fn render_divider(&self, dock: EntityId, split: SplitId, handle: usize, horizontal: bool, t: &Theme) -> AnyElement {
        let line = div().bg(t.colors.border).when(horizontal, |d| d.w(px(1.)).h_full()).when(!horizontal, |d| d.h(px(1.)).w_full());
        let hover_bg = t.colors.accent_subtle;
        div()
            .id(("divider", handle))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(horizontal, |d| d.w(px(DIVIDER)).h_full().cursor_col_resize())
            .when(!horizontal, |d| d.h(px(DIVIDER)).w_full().cursor_row_resize())
            .bg(t.colors.background)
            .hover(move |s| s.bg(hover_bg))
            .child(line)
            .on_drag(DraggedDivider { dock, split, handle }, |_, _, _, cx| cx.new(|_| NoPreview))
            .into_any_element()
    }

    fn render_pane(&self, pane: &TabsNode<AnyWidget>, t: &Theme, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let pane_id = pane.id;
        let is_active_pane = pane_id == self.layout.active_pane();
        let dock_id = cx.entity_id();
        let multi_pane = self.layout.pane_ids().len() > 1;

        // ── tab bar ──
        let mut tabs_row = div().id(("tabs", pane_id.0)).flex().flex_row().h_full().overflow_x_scroll();
        for (ix, w) in pane.items.iter().enumerate() {
            tabs_row = tabs_row.child(self.render_tab(pane_id, ix, w, ix == pane.active, is_active_pane, t, cx));
        }
        let drop_area = div()
            .id(("tab-drop", pane_id.0))
            .flex_1()
            .h_full()
            .min_w(px(16.))
            .drag_over::<DraggedTab>({
                let bg = t.colors.accent_subtle;
                move |s, _, _, _| s.bg(bg)
            })
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                this.drop_tab(tab, pane_id, DropZone::Center, window, cx);
            }));

        let menu_open = self.add_menu == Some(pane_id);
        let add_button = div()
            .relative()
            .child(self.icon_button(("add", pane_id.0), "+", "Open widget", t).on_click(cx.listener(move |this, _, _, cx| {
                this.add_menu = if this.add_menu == Some(pane_id) { None } else { Some(pane_id) };
                cx.stop_propagation();
                cx.notify();
            })))
            .when(menu_open, |d| d.child(self.render_add_menu(pane_id, t, cx)));

        let tab_bar = div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .h(px(TAB_BAR_HEIGHT))
            .w_full()
            .bg(t.colors.sidebar)
            .border_b_1()
            .border_color(t.colors.border)
            .child(tabs_row)
            .child(drop_area)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(t.metrics.gap_xs)
                    .px(t.metrics.gap_sm)
                    .child(add_button)
                    .when(!pane.items.is_empty(), |d| {
                        d.child(self.icon_button(("split-r", pane_id.0), "\u{25eb}", "Split right", t).on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.layout.set_active_pane(pane_id);
                                this.split_active(Direction::Right, window, cx);
                            },
                        )))
                        .child(self.icon_button(("split-d", pane_id.0), "\u{229f}", "Split down", t).on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.layout.set_active_pane(pane_id);
                                this.split_active(Direction::Down, window, cx);
                            },
                        )))
                    })
                    .when(multi_pane, |d| {
                        d.child(self.icon_button(("close-pane", pane_id.0), "\u{2715}", "Close pane", t).on_click(cx.listener(
                            move |this, _, window, cx| this.close_pane(pane_id, window, cx),
                        )))
                    }),
            );

        // ── content ──
        let dragging_tab = cx.has_active_drag() && self.drop_target.is_some_and(|(p, _)| p == pane_id);
        let content = div()
            .id(("content", pane_id.0))
            .relative()
            .flex()
            .flex_1()
            .w_full()
            .min_h(px(0.))
            .overflow_hidden()
            .bg(t.colors.background)
            .map(|d| match pane.active_item() {
                Some(w) => d.child(div().size_full().flex().child(w.view())),
                None => d.child(self.render_empty_pane(pane_id, t, cx)),
            })
            .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<DraggedTab>, _window, cx| {
                if e.drag(cx).dock != dock_id {
                    return;
                }
                let pos = e.event.position;
                let b = e.bounds;
                let inside = b.contains(&pos);
                let target = if inside {
                    let x = f32::from(pos.x - b.origin.x) / f32::from(b.size.width).max(1.0);
                    let y = f32::from(pos.y - b.origin.y) / f32::from(b.size.height).max(1.0);
                    Some((pane_id, DropZone::from_fractions(x, y)))
                } else if this.drop_target.is_some_and(|(p, _)| p == pane_id) {
                    None
                } else {
                    return;
                };
                if this.drop_target != target {
                    this.drop_target = target;
                    cx.notify();
                }
            }))
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                let zone = match this.drop_target {
                    Some((p, z)) if p == pane_id => z,
                    _ => DropZone::Center,
                };
                this.drop_tab(tab, pane_id, zone, window, cx);
            }))
            .when(dragging_tab, |d| {
                let zone = self.drop_target.map(|(_, z)| z).unwrap_or(DropZone::Center);
                let overlay = div().absolute().bg(t.colors.accent_subtle).border_2().border_color(t.colors.accent);
                let overlay = match zone {
                    DropZone::Center => overlay.inset_0(),
                    DropZone::Edge(Direction::Left) => overlay.left_0().top_0().bottom_0().w(relative(0.5)),
                    DropZone::Edge(Direction::Right) => overlay.right_0().top_0().bottom_0().w(relative(0.5)),
                    DropZone::Edge(Direction::Up) => overlay.left_0().right_0().top_0().h(relative(0.5)),
                    DropZone::Edge(Direction::Down) => overlay.left_0().right_0().bottom_0().h(relative(0.5)),
                };
                d.child(overlay)
            });

        div()
            .id(("pane", pane_id.0))
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                if this.layout.active_pane() != pane_id {
                    this.layout.set_active_pane(pane_id);
                    cx.notify();
                }
                this.focus_active(window, cx);
            }))
            .child(tab_bar)
            .child(content)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tab(
        &self,
        pane: PaneId,
        ix: usize,
        w: &AnyWidget,
        active: bool,
        pane_active: bool,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let widget_id = w.entity_id();
        let title = w.title(cx);
        let icon = w.icon(cx);
        let closable = w.closable(cx);
        let dock = cx.entity_id();
        let hover_bg = t.colors.hover;
        let drop_bg = t.colors.accent_subtle;
        let underline = if active && pane_active { t.colors.accent } else if active { t.colors.border_strong } else { t.colors.sidebar };
        div()
            .id(("tab", widget_id))
            .group("tab")
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(t.metrics.gap_sm)
            .h_full()
            .pl(t.metrics.gap)
            .pr(if closable { t.metrics.gap_sm } else { t.metrics.gap })
            .max_w(px(220.))
            .border_b_2()
            .border_color(underline)
            .text_size(t.metrics.text_sm)
            .text_color(if active { t.colors.text } else { t.colors.text_muted })
            .when(active, |d| d.bg(t.colors.background))
            .hover(move |s| s.bg(hover_bg))
            .cursor_pointer()
            .when_some(icon, |d, icon| d.child(div().flex_none().text_color(t.colors.text_faint).child(icon)))
            .child(div().truncate().child(title.clone()))
            .when(closable, |d| {
                d.child(
                    div()
                        .id(("tab-close", widget_id))
                        .flex_none()
                        .px(t.metrics.gap_xs)
                        .rounded(t.metrics.radius_sm)
                        .text_color(t.colors.text_faint)
                        .when(!active, |d| d.invisible().group_hover("tab", |s| s.visible()))
                        .hover({
                            let bg = t.colors.hover;
                            let fg = t.colors.text;
                            move |s| s.bg(bg).text_color(fg)
                        })
                        .child("\u{00d7}")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_widget(widget_id, window, cx);
                        })),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| this.activate_tab(pane, ix, window, cx)))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    if closable {
                        this.close_widget(widget_id, window, cx);
                    }
                }),
            )
            .on_drag(DraggedTab { dock, widget: widget_id, title }, |tab, _, _, cx| {
                let title = tab.title.clone();
                cx.new(|_| TabGhost { title })
            })
            .drag_over::<DraggedTab>(move |s, _, _, _| s.bg(drop_bg))
            .on_drop(cx.listener(move |this, tab: &DraggedTab, window, cx| {
                this.drop_target = None;
                if tab.dock == cx.entity_id() {
                    this.move_widget(tab.widget, pane, ix, window, cx);
                }
            }))
            .into_any_element()
    }

    fn icon_button(&self, id: (&'static str, u64), glyph: &'static str, _tooltip: &'static str, t: &Theme) -> gpui::Stateful<gpui::Div> {
        let hover_bg = t.colors.hover;
        let hover_fg = t.colors.text;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.))
            .rounded(t.metrics.radius_sm)
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.text_muted)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(glyph)
    }

    fn render_add_menu(&self, pane: PaneId, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let kinds = cx.try_global::<WidgetRegistry>().map(|r| r.kinds()).unwrap_or_default();
        let mut menu = div()
            .id(("add-menu", pane.0))
            .flex()
            .flex_col()
            .min_w(px(180.))
            .py(t.metrics.gap_sm)
            .rounded(t.metrics.radius)
            .bg(t.colors.elevated)
            .border_1()
            .border_color(t.colors.border_strong)
            .shadow_lg()
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.text)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.add_menu = None;
                cx.notify();
            }));
        if kinds.is_empty() {
            menu = menu.child(div().px(t.metrics.gap).py(t.metrics.gap_sm).text_color(t.colors.text_faint).child("No widgets registered"));
        }
        for info in kinds {
            let kind = info.kind.clone();
            let hover_bg = t.colors.hover;
            menu = menu.child(
                div()
                    .id(SharedString::from(format!("add-{}", info.kind)))
                    .px(t.metrics.gap)
                    .py(t.metrics.gap_sm)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .child(info.label.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_menu = None;
                        this.open_kind(&kind, Value::Null, Some(pane), window, cx);
                    })),
            );
        }
        deferred(anchored().anchor(gpui::Anchor::TopRight).snap_to_window_with_margin(px(8.)).child(div().mt(px(24.)).child(menu)))
            .with_priority(1)
            .into_any_element()
    }

    fn render_empty_pane(&self, pane: PaneId, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let kinds = cx.try_global::<WidgetRegistry>().map(|r| r.kinds()).unwrap_or_default();
        let mut col = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(t.metrics.gap)
            .text_color(t.colors.text_muted)
            .text_size(t.metrics.text_sm)
            .child("Nothing open in this pane");
        let mut row = div().flex().flex_row().flex_wrap().justify_center().gap(t.metrics.gap_sm).max_w(px(420.));
        for info in kinds {
            let kind = info.kind.clone();
            let hover_bg = t.colors.hover;
            row = row.child(
                div()
                    .id(SharedString::from(format!("open-{}", info.kind)))
                    .px(t.metrics.gap)
                    .py(t.metrics.gap_sm)
                    .rounded(t.metrics.radius_sm)
                    .border_1()
                    .border_color(t.colors.border)
                    .text_color(t.colors.text)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .child(info.label.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_kind(&kind, Value::Null, Some(pane), window, cx);
                    })),
            );
        }
        col = col.child(row);
        col.into_any_element()
    }
}

impl Render for Dock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        if !cx.has_active_drag() {
            self.drop_target = None;
        }
        let root = self.render_node(self.layout.root(), &t, window, cx);
        div()
            .id("dock")
            .key_context("Dock")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .overflow_hidden()
            .bg(t.colors.background)
            .text_color(t.colors.text)
            .font_family(t.fonts.ui.clone())
            .on_action(cx.listener(|this, _: &SplitRight, w, cx| this.split_dir(Direction::Right, w, cx)))
            .on_action(cx.listener(|this, _: &SplitLeft, w, cx| this.split_dir(Direction::Left, w, cx)))
            .on_action(cx.listener(|this, _: &SplitUp, w, cx| this.split_dir(Direction::Up, w, cx)))
            .on_action(cx.listener(|this, _: &SplitDown, w, cx| this.split_dir(Direction::Down, w, cx)))
            .on_action(cx.listener(|this, _: &CloseActiveTab, w, cx| this.close_active_tab(w, cx)))
            .on_action(cx.listener(|this, _: &ClosePane, w, cx| {
                let p = this.layout.active_pane();
                this.close_pane(p, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ActivateNextTab, w, cx| this.cycle_tab(1, w, cx)))
            .on_action(cx.listener(|this, _: &ActivatePrevTab, w, cx| this.cycle_tab(-1, w, cx)))
            .on_action(cx.listener(|this, _: &FocusPaneLeft, w, cx| this.focus_dir(Direction::Left, w, cx)))
            .on_action(cx.listener(|this, _: &FocusPaneRight, w, cx| this.focus_dir(Direction::Right, w, cx)))
            .on_action(cx.listener(|this, _: &FocusPaneUp, w, cx| this.focus_dir(Direction::Up, w, cx)))
            .on_action(cx.listener(|this, _: &FocusPaneDown, w, cx| this.focus_dir(Direction::Down, w, cx)))
            .on_action(cx.listener(|this, _: &MoveTabLeft, w, cx| this.move_active_tab(Direction::Left, w, cx)))
            .on_action(cx.listener(|this, _: &MoveTabRight, w, cx| this.move_active_tab(Direction::Right, w, cx)))
            .on_action(cx.listener(|this, _: &MoveTabUp, w, cx| this.move_active_tab(Direction::Up, w, cx)))
            .on_action(cx.listener(|this, _: &MoveTabDown, w, cx| this.move_active_tab(Direction::Down, w, cx)))
            .on_drop(cx.listener(|this, _: &DraggedDivider, _, cx| this.end_resize(cx)))
            // A divider drag released outside the dock (status bar, overlay,
            // outside the window) never reaches `on_drop`: end it here too.
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_resize(cx)))
            .child(root)
    }
}
