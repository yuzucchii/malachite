//! The `Dock` entity: renders a `Layout<Tab>` as splits and tabbed panes. Only the active
//! tab of each pane holds a live (memoized) widget; see [`crate::Tab`].
//!
//! Every structural mutation ends in `commit()` (or `select_at()` for keyboard moves in a
//! tab strip, which must keep focus on the strip): hidden tabs are discarded, shown ones are
//! (re)built, so the active tab of each pane is always live.

use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, EntityId, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, MouseButton, MouseUpEvent, ParentElement, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement, StyleRefinement, Styled, Window, anchored, deferred, div, prelude::FluentBuilder, px, relative,
};
use mlc_ui_theme::{ActiveTheme, Theme, icons as ic};
use serde_json::Value;

use crate::actions::*;
use crate::layout::{Arrangement, Axis, Direction, Layout, Node, PaneId, SplitId, TabsNode};
use crate::sizing::{self, Minimum};
use crate::tab::{Tab, TabId};
use crate::widget::{AnyWidget, WidgetRegistry};
use crate::{LayoutSnapshot, WidgetSnapshot};

mod arrange_ui;
mod launcher;
pub use launcher::{LauncherCommand, LauncherCommands, WidgetTarget, WidgetTargets, matches_target};

/// Events emitted by the [`Dock`].
#[derive(Clone, Debug, PartialEq)]
pub enum DockEvent {
    /// The tree, sizes, tab order or active tab changed — persist `Dock::snapshot` (debounce it).
    /// Divider drags emit this once when the drag ends.
    LayoutChanged,
    /// A live widget was removed from the dock (and dropped unless the caller kept a handle).
    /// Not emitted when a hidden tab's widget is merely discarded (the tab stays).
    WidgetClosed(EntityId),
    /// A tab (live or hidden) was removed from the dock.
    TabClosed(TabId),
    /// Secondary click on a tab (the tab is already active): the app shows its tab menu at
    /// `position` (window coordinates).
    TabMenu { tab: TabId, position: Point<Pixels> },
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

/// Whether widgets of `kind` survive being hidden ([`crate::KindTraits::keep_alive`]).
fn kept_alive(kind: &str, cx: &App) -> bool {
    cx.try_global::<WidgetRegistry>().and_then(|r| r.traits_ref(kind)).is_some_and(|k| k.keep_alive)
}

/// Drag payload of a split divider.
#[derive(Clone, Copy, Debug)]
struct DraggedDivider {
    dock: EntityId,
    split: SplitId,
    handle: usize,
}

/// Drag payload the dock accepts: one of its own tabs, or a destination dragged out of
/// another widget (a sidebar row, a forum post, an agent row) that opens or focuses a view.
#[derive(Clone, Debug)]
pub enum WidgetDrag {
    /// A tab of the dock `dock` (tab ids are per dock).
    Tab { dock: EntityId, tab: TabId, title: SharedString },
    /// A whole pane (its tab group), dragged by the empty part of its header.
    Pane { dock: EntityId, pane: PaneId, title: SharedString },
    /// A view to open. Dropping it focuses (or moves) a tab of `snapshot.kind` whose saved
    /// state matches `snapshot.state` ([`matches_target`]), or opens a new tab from the
    /// snapshot. `row` is set by tree rows (`(group, key, index)`); frameless panes (the
    /// sidebar) handle those drops themselves.
    View { snapshot: WidgetSnapshot, title: SharedString, row: Option<(String, String, usize)> },
}

impl WidgetDrag {
    /// Drag preview for `.on_drag(drag, WidgetDrag::preview)`.
    pub fn preview(&self, _: Point<Pixels>, _: &mut Window, cx: &mut App) -> gpui::Entity<TabGhost> {
        let title = match self {
            Self::Tab { title, .. } | Self::Pane { title, .. } | Self::View { title, .. } => title.clone(),
        };
        cx.new(|_| TabGhost { title })
    }

    fn allowed(&self, dock_id: EntityId, frameless: bool) -> bool {
        match self {
            Self::Tab { dock, .. } | Self::Pane { dock, .. } => *dock == dock_id,
            Self::View { row, .. } => !frameless || row.is_none(),
        }
    }
}

/// Invisible drag preview for dividers.
struct NoPreview;

impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// An icon glyph (Phosphor code point, or any unicode text) in a square box.
fn glyph(icon: impl Into<SharedString>, size: f32) -> gpui::Div {
    let icon: SharedString = icon.into();
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size))
        .font_family(ic::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(px(size))
        .line_height(px(size))
        .child(icon)
}

/// Floating tab shown while dragging a [`WidgetDrag`].
pub struct TabGhost {
    title: SharedString,
}

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .flex()
            .items_center()
            .gap(t.metrics.gap)
            .px(px(10.))
            .h(t.metrics.row_height + px(4.))
            .rounded(t.metrics.radius)
            .bg(t.colors.elevated)
            .border_1()
            .border_color(t.colors.border_strong)
            .font(t.ui_font())
            .font_weight(FontWeight::MEDIUM)
            .text_size(t.metrics.text_base)
            .text_color(t.colors.text)
            .shadow_md()
            .max_w(px(280.))
            .child(glyph(ic::LAYOUT, 17.).text_color(t.colors.accent))
            .child(div().min_w_0().truncate().child(self.title.clone()))
    }
}

// The workspace crate depends only on the theme, independently of the widget kit.
struct DockTip(SharedString);

impl Render for DockTip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .mt(t.metrics.gap_sm)
            .max_w(px(360.))
            .px(t.metrics.gap)
            .py(t.metrics.gap_sm)
            .rounded(t.metrics.radius_sm)
            .bg(t.colors.elevated)
            .border_1()
            .border_color(t.colors.border_strong)
            .shadow_md()
            .font(t.ui_font())
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.text)
            .child(self.0.clone())
    }
}

const TAB_BAR_HEIGHT: f32 = 50.;
const CLOSE_SIZE: f32 = 28.;
const PICKER_WIDTH: f32 = 32.;
const PICKER_GUTTER: f32 = 6.;

fn tab_width_limit(minimum: Minimum) -> Pixels {
    px((minimum.width - PICKER_WIDTH - 2. * PICKER_GUTTER).min(240.))
}

/// Per-pane tab-strip state (keyed by pane id across frames).
struct TabStrip {
    scroll: gpui::ScrollHandle,
    /// (active index, active tab, text size) last rendered: scroll the selection into view
    /// when it changes. Tab ids survive the widget being rebuilt; entity ids don't.
    previous: std::cell::Cell<Option<(usize, TabId, Pixels)>>,
    bar: FocusHandle,
    selection: FocusHandle,
    _focus: gpui::Subscription,
}

// A drop marker describes the gap in the original row. Layout::move_item
// expects the destination index *after* taking the source out.
fn insertion_index(source: Option<(PaneId, usize)>, pane: PaneId, gap: usize) -> usize {
    if source.is_some_and(|(from, ix)| from == pane && ix < gap) { gap - 1 } else { gap }
}

/// Screen-reader shortcut notation for the platform's command modifier.
fn aria_shortcut(key: &str) -> String {
    let modifier = if cfg!(target_os = "macos") { "Meta" } else { "Control" };
    format!("{modifier}+{key}")
}

/// Shortcut texts shown in tooltips, hints and the launcher, from the live key bindings.
#[derive(Clone, Debug, PartialEq)]
struct ShortcutLabels {
    open: SharedString,
    close: SharedString,
}

impl Default for ShortcutLabels {
    fn default() -> Self {
        Self { open: mlc_ui_theme::keys::label("secondary-t").into(), close: mlc_ui_theme::keys::label("secondary-w").into() }
    }
}

impl ShortcutLabels {
    /// The bindings that would fire with focus inside the dock. Falls back to the default
    /// bindings' text when none is bound or nothing has been rendered yet (first frame).
    fn new(window: &Window, focus: &FocusHandle, cx: &App) -> Self {
        let os = cx.platform_info().os;
        let fallback = Self::default();
        let label = |action: &dyn gpui::Action, fallback: SharedString| -> SharedString {
            window
                .highest_precedence_binding_for_action_in(action, focus)
                .map(|b| b.keystrokes().iter().map(|k| k.display(os).to_string()).collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty())
                .map(SharedString::from)
                .unwrap_or(fallback)
        };
        Self { open: label(&OpenWidgetPicker, fallback.open), close: label(&CloseActiveTab, fallback.close) }
    }
}

/// A dock: a tree of splits whose leaves are tabbed panes of widgets.
///
/// Only the active tab of each pane holds a live widget (except kinds declared `keep_alive`,
/// which stay live while hidden). Hidden tabs keep just their kind,
/// saved state and tab-strip data ([`Tab`]); their widget is rebuilt through the
/// [`WidgetRegistry`] when the tab is shown again. Shown widgets are rendered through
/// `AnyView::cached`, so a pane re-renders only when its widget notifies.
///
/// Widget-handle methods (`locate`, `activate_widget`, `close_widget`, `move_widget`,
/// `widgets`, `find_widget_by_kind`) only see live widgets; their [`TabId`] counterparts
/// (`locate_tab`, `activate_tab`, `close_tab`, `move_tab`, `tabs`, `find_tab_by_kind`)
/// see every tab.
///
/// Sizing: each kind has a minimum pane size ([`crate::KindTraits::min_size`], every tab of
/// a pane counts). Dividers stop at the minimums, splits that would not fit the dock become
/// tabs, and the dock scrolls when the window is smaller than the tree's minimum.
pub struct Dock {
    layout: Layout<Tab>,
    next_tab: u64,
    focus_handle: FocusHandle,
    /// The open view launcher / switcher (at most one per dock).
    add_menu: Option<launcher::Launcher>,
    /// Current drop target while a tab is dragged over a pane.
    drop_target: Option<(PaneId, DropZone)>,
    /// Floor added to the per-kind minimums (default 120px).
    min_pane_size: Pixels,
    /// Scroll viewport of the whole tree (its bounds are the space available to panes).
    viewport: gpui::ScrollHandle,
    /// Shortcut texts, refreshed every render.
    labels: ShortcutLabels,
    /// A divider drag is in progress (LayoutChanged is emitted when it ends).
    resizing: bool,
    /// How the panes are arranged (saved with the layout).
    arrangement: Arrangement,
    /// Pane count when the arrangement was last applied or checked.
    arranged_panes: usize,
    /// The pane that fills the dock, if any (not saved).
    maximized: Option<PaneId>,
    /// The arrangement menu is open.
    arrange_menu: bool,
    /// The drag over `drop_target` is a whole pane (the overlay says "swap", not "open as tab").
    drop_is_pane: bool,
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
            next_tab: 1,
            focus_handle: cx.focus_handle(),
            add_menu: None,
            drop_target: None,
            min_pane_size: px(120.),
            viewport: gpui::ScrollHandle::new(),
            labels: ShortcutLabels::default(),
            resizing: false,
            arrangement: Arrangement::Tiles,
            arranged_panes: 1,
            maximized: None,
            arrange_menu: false,
            drop_is_pane: false,
        }
    }

    /// A dock restored from `snapshot`. Only the active tab of each pane is built (through
    /// the [`WidgetRegistry`]); the other tabs stay dormant until shown.
    pub fn from_snapshot(snapshot: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut dock = Self::new(window, cx);
        dock.arrangement = snapshot.arrangement;
        dock.layout = dock.dormant_layout(snapshot);
        dock.arranged_panes = dock.layout.pane_ids().len();
        dock.sync_tabs(window, cx);
        dock
    }

    fn alloc_tab(&mut self) -> TabId {
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        id
    }

    fn dormant_layout(&mut self, snapshot: LayoutSnapshot) -> Layout<Tab> {
        let mut next = self.next_tab;
        let tree = snapshot.root.map(&mut |w: WidgetSnapshot| {
            next += 1;
            Tab::dormant(TabId(next - 1), w)
        });
        self.next_tab = next;
        Layout::from_snapshot(tree, snapshot.active_pane)
    }

    fn live_tab(&mut self, widget: AnyWidget, cx: &App) -> Tab {
        let id = self.alloc_tab();
        Tab::live(id, widget, cx)
    }

    /// Enforces "only what is rendered is alive": discards every hidden tab's widget, then
    /// builds the active tab of each pane if it is dormant. Returns true if anything changed.
    fn sync_tabs(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let panes = self.layout.pane_ids();
        let mut changed = false;
        for &pane in &panes {
            if let Some(tabs) = self.layout.pane_mut(pane) {
                let active = tabs.active;
                for (ix, tab) in tabs.items.iter_mut().enumerate() {
                    // A `keep_alive` kind (the terminal) stays live while hidden: its widget owns
                    // running processes that a discard would kill.
                    if ix != active && !kept_alive(tab.kind_str(), cx) {
                        changed |= tab.discard(cx).is_some();
                    }
                }
            }
        }
        for &pane in &panes {
            if let Some(tabs) = self.layout.pane_mut(pane) {
                let active = tabs.active;
                if let Some(tab) = tabs.items.get_mut(active) {
                    changed |= tab.materialize(window, cx);
                }
            }
        }
        changed
    }

    /// Serializable snapshot of the current layout (live widgets' `save_state`, hidden
    /// tabs' saved state).
    pub fn snapshot(&self, cx: &App) -> LayoutSnapshot {
        let (root, active_pane) = self.layout.to_snapshot(|t| t.snapshot(cx));
        LayoutSnapshot { version: LayoutSnapshot::VERSION, root, active_pane, arrangement: self.arrangement }
    }

    /// Replaces the whole layout (all current widgets are dropped).
    pub fn restore(&mut self, snapshot: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) {
        self.arrangement = snapshot.arrangement;
        self.maximized = None;
        self.arrange_menu = false;
        let new = self.dormant_layout(snapshot);
        self.arranged_panes = new.pane_ids().len();
        let old = std::mem::replace(&mut self.layout, new);
        self.drop_launcher(window, cx);
        self.drop_target = None;
        for (_, _, tab) in old.items() {
            Self::emit_closed(tab, cx);
        }
        drop(old);
        self.commit(window, cx);
    }

    fn emit_closed(tab: &Tab, cx: &mut Context<Self>) {
        if let Some(id) = tab.entity_id() {
            cx.emit(DockEvent::WidgetClosed(id));
        }
        cx.emit(DockEvent::TabClosed(tab.id()));
    }

    /// Read access to the tree.
    pub fn layout(&self) -> &Layout<Tab> {
        &self.layout
    }

    pub fn active_pane(&self) -> PaneId {
        self.layout.active_pane()
    }

    /// The active widget of the active pane.
    pub fn active_widget(&self) -> Option<AnyWidget> {
        self.layout.active_item().and_then(|t| t.widget().cloned())
    }

    /// The active tab of the active pane.
    pub fn active_tab(&self) -> Option<TabId> {
        self.layout.active_item().map(|t| t.id())
    }

    /// Live widgets (the active tab of each pane), depth first. See [`Dock::tabs`] for all.
    pub fn widgets(&self) -> Vec<AnyWidget> {
        self.layout.items().into_iter().filter_map(|(_, _, t)| t.widget().cloned()).collect()
    }

    /// Every tab, live or hidden, depth first.
    pub fn tabs(&self) -> Vec<&Tab> {
        self.layout.items().into_iter().map(|(_, _, t)| t).collect()
    }

    pub fn tab(&self, tab: TabId) -> Option<&Tab> {
        self.layout.items().into_iter().find(|(_, _, t)| t.id() == tab).map(|(_, _, t)| t)
    }

    /// First live widget of the given kind. Hidden tabs have no widget: use
    /// [`Dock::find_tab_by_kind`] to find those too.
    pub fn find_widget_by_kind(&self, kind: &str, _cx: &App) -> Option<AnyWidget> {
        self.layout.items().into_iter().filter(|(_, _, t)| t.kind_str() == kind).find_map(|(_, _, t)| t.widget().cloned())
    }

    /// First tab (live or hidden) of the given kind.
    pub fn find_tab_by_kind(&self, kind: &str) -> Option<TabId> {
        self.layout.items().into_iter().find(|(_, _, t)| t.kind_str() == kind).map(|(_, _, t)| t.id())
    }

    /// First tab (live or hidden) of `kind` whose saved state matches `target` (every field
    /// of the `target` object is equal in the state; see [`matches_target`]). A `null` or
    /// empty target matches nothing.
    pub fn find_tab_matching(&self, kind: &str, target: &Value, cx: &App) -> Option<TabId> {
        self.layout
            .items()
            .into_iter()
            .find(|(_, _, t)| t.kind_str() == kind && matches_target(&t.save_state(cx), target))
            .map(|(_, _, t)| t.id())
    }

    /// Location of a live widget.
    pub fn locate(&self, widget: EntityId) -> Option<(PaneId, usize)> {
        self.layout.find(|t| t.entity_id() == Some(widget))
    }

    /// Location of a tab.
    pub fn locate_tab(&self, tab: TabId) -> Option<(PaneId, usize)> {
        self.layout.find(|t| t.id() == tab)
    }

    /// Whether `tab` is shown (the active tab of its pane).
    pub fn is_tab_visible(&self, tab: TabId) -> bool {
        self.locate_tab(tab).and_then(|(pane, ix)| self.layout.pane(pane).map(|p| p.active == ix)).unwrap_or(false)
    }

    fn tab_of(&self, widget: EntityId) -> Option<TabId> {
        self.layout.items().into_iter().find(|(_, _, t)| t.entity_id() == Some(widget)).map(|(_, _, t)| t.id())
    }

    /// Floor added to every kind's minimum pane size (default 120px). Never lowers a
    /// kind's own minimum.
    pub fn set_min_pane_size(&mut self, size: Pixels) {
        self.min_pane_size = size;
    }

    /// Adds a widget as a new tab in `pane` (default: the active pane), activates and focuses it.
    pub fn add_widget(&mut self, widget: AnyWidget, pane: Option<PaneId>, window: &mut Window, cx: &mut Context<Self>) -> PaneId {
        let pane = pane.unwrap_or(self.layout.active_pane());
        let tab = self.live_tab(widget, cx);
        self.insert_tab(tab, pane, usize::MAX, window, cx).0
    }

    /// Adds a widget in a new pane split off `pane` (default: the active pane) in `direction`.
    /// If the new pane would not fit the dock (kind minimums), it becomes a tab of `pane`.
    pub fn add_widget_split(
        &mut self,
        widget: AnyWidget,
        pane: Option<PaneId>,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let pane = pane.unwrap_or(self.layout.active_pane());
        let tab = self.live_tab(widget, cx);
        self.split_tab(tab, pane, direction, window, cx)
    }

    /// Inserts `tab` into `pane` at `index` (clamped; the active pane if `pane` is gone) and
    /// shows it.
    fn insert_tab(&mut self, tab: Tab, pane: PaneId, index: usize, window: &mut Window, cx: &mut Context<Self>) -> (PaneId, TabId) {
        let id = tab.id();
        let (pane, _) = self.layout.insert_item(pane, index, tab, true);
        self.commit(window, cx);
        (pane, id)
    }

    /// Opens `tab` in a new pane split off `pane`, or as a tab of `pane` when another pane
    /// would not fit the dock. Returns the pane holding it.
    fn split_tab(&mut self, tab: Tab, pane: PaneId, direction: Direction, window: &mut Window, cx: &mut Context<Self>) -> PaneId {
        if self.layout.pane(pane).is_none() || !self.fits_beside(pane, direction, tab.kind_str(), None, cx) {
            return self.insert_tab(tab, pane, usize::MAX, window, cx).0;
        }
        let new = self.layout.split(pane, direction, tab).expect("pane exists");
        self.commit(window, cx);
        new
    }

    /// Opens a new tab from `snapshot` (built once, through the registry, as it is shown):
    /// `Center` inserts it into `pane` (default: the active pane) at `index` (default: the
    /// end), `Edge(d)` splits `pane` (falling back to a tab when it would not fit).
    pub fn open_snapshot(
        &mut self,
        snapshot: WidgetSnapshot,
        pane: Option<PaneId>,
        zone: DropZone,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabId {
        let pane = pane.unwrap_or(self.layout.active_pane());
        let tab = Tab::dormant(self.alloc_tab(), snapshot);
        let id = tab.id();
        match zone {
            DropZone::Center => {
                self.insert_tab(tab, pane, index.unwrap_or(usize::MAX), window, cx);
            }
            DropZone::Edge(direction) => {
                self.split_tab(tab, pane, direction, window, cx);
            }
        }
        id
    }

    /// Opens a copy of `tab` (its kind + saved state; a hidden tab is not rebuilt for this):
    /// right after it in its pane, or in a new pane split off in `split`.
    pub fn duplicate_tab(&mut self, tab: TabId, split: Option<Direction>, window: &mut Window, cx: &mut Context<Self>) -> Option<TabId> {
        let (pane, ix) = self.locate_tab(tab)?;
        let snapshot = self.layout.pane(pane)?.items.get(ix)?.snapshot(cx);
        Some(match split {
            None => self.open_snapshot(snapshot, Some(pane), DropZone::Center, Some(ix + 1), window, cx),
            Some(direction) => self.open_snapshot(snapshot, Some(pane), DropZone::Edge(direction), None, window, cx),
        })
    }

    /// Builds a widget of `kind` via the registry and adds it as a tab.
    pub fn open_kind(&mut self, kind: &str, state: Value, pane: Option<PaneId>, window: &mut Window, cx: &mut Context<Self>) -> AnyWidget {
        let widget = WidgetRegistry::build(kind, state, window, cx);
        self.add_widget(widget.clone(), pane, window, cx);
        widget
    }

    /// Activates (and focuses) the first tab of `kind` (rebuilding its widget if it was
    /// hidden), or opens one with `state` if none exists. Returns the live widget.
    pub fn activate_or_open_kind(&mut self, kind: &str, state: Value, window: &mut Window, cx: &mut Context<Self>) -> AnyWidget {
        if let Some(tab) = self.find_tab_by_kind(kind) {
            self.activate_tab(tab, window, cx);
            if let Some(w) = self.tab(tab).and_then(|t| t.widget().cloned()) {
                return w;
            }
        }
        self.open_kind(kind, state, None, window, cx)
    }

    /// Activates the tab holding the live `widget` and focuses it (it is already shown;
    /// this makes its pane active).
    pub fn activate_widget(&mut self, widget: EntityId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.tab_of(widget) {
            Some(tab) => self.activate_tab(tab, window, cx),
            None => false,
        }
    }

    /// Shows `tab` (rebuilding its widget from its saved state if it was hidden), makes its
    /// pane active and focuses it. The tab it replaces is discarded.
    pub fn activate_tab(&mut self, tab: TabId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((pane, ix)) = self.locate_tab(tab) else { return false };
        self.activate_at(pane, ix, window, cx);
        true
    }

    /// Shows tab `ix` of `pane`, makes the pane active and focuses it. Returns true if the
    /// dock changed (and notified).
    fn activate_at(&mut self, pane: PaneId, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let pane_before = self.layout.active_pane();
        let tab_before = self.layout.pane(pane).map(|p| p.active);
        if !self.layout.activate_item(pane, ix) {
            return false;
        }
        if tab_before != Some(ix) {
            self.commit(window, cx);
            true
        } else {
            self.focus_active(window, cx);
            if pane_before != pane {
                cx.notify();
            }
            pane_before != pane
        }
    }

    /// Keyboard selection inside a tab strip: shows tab `ix` of `pane` without moving focus
    /// off the strip.
    fn select_at(&mut self, pane: PaneId, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.layout.pane(pane).map(|p| p.active);
        if self.layout.activate_item(pane, ix) && before != Some(ix) {
            // Discard the old, build the new; focus stays where it is.
            self.sync_tabs(window, cx);
            self.changed(cx);
        }
    }

    /// Removes a live widget from the dock. Returns false if it isn't live in this dock.
    pub fn close_widget(&mut self, widget: EntityId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.tab_of(widget) {
            Some(tab) => self.close_tab(tab, window, cx),
            None => false,
        }
    }

    /// Removes a tab (live or hidden). Returns false if it isn't in this dock.
    pub fn close_tab(&mut self, tab: TabId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((pane, ix)) = self.locate_tab(tab) else { return false };
        if let Some(removed) = self.layout.remove_item(pane, ix) {
            Self::emit_closed(&removed, cx);
        }
        self.commit(window, cx);
        true
    }

    /// Closes a pane and all its widgets (the root pane is just emptied).
    pub fn close_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let removed = self.layout.close_pane(pane);
        for tab in &removed {
            Self::emit_closed(tab, cx);
        }
        drop(removed);
        self.commit(window, cx);
    }

    /// Duplicates the active tab (rebuilt from its kind + saved state) into a new pane, or
    /// into a new tab of its pane when another pane would not fit. Returns the copy's pane.
    pub fn split_active(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) -> Option<PaneId> {
        let tab = self.active_tab()?;
        let copy = self.duplicate_tab(tab, Some(direction), window, cx)?;
        self.locate_tab(copy).map(|(pane, _)| pane)
    }

    /// Moves a live widget to `pane` at `index` (clamped).
    pub fn move_widget(&mut self, widget: EntityId, pane: PaneId, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.tab_of(widget) {
            Some(tab) => self.move_tab(tab, pane, index, window, cx),
            None => false,
        }
    }

    /// Moves a tab to `pane` at `index` (clamped). The tab becomes active there.
    pub fn move_tab(&mut self, tab: TabId, pane: PaneId, index: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((from, ix)) = self.locate_tab(tab) else { return false };
        if !self.layout.move_item(from, ix, pane, index) {
            return false;
        }
        self.commit(window, cx);
        true
    }

    /// Moves a live widget into a new pane split off `target` in `direction`.
    pub fn move_widget_to_split(
        &mut self,
        widget: EntityId,
        target: PaneId,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let tab = self.tab_of(widget)?;
        self.move_tab_to_split(tab, target, direction, window, cx)
    }

    /// Moves a tab into a new pane split off `target` in `direction`. When another pane would
    /// not fit the dock, the tab moves into `target` instead (returns `target`), or stays put
    /// if it is already there (returns None).
    pub fn move_tab_to_split(
        &mut self,
        tab: TabId,
        target: PaneId,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let (from, ix) = self.locate_tab(tab)?;
        let kind = self.layout.pane(from)?.items.get(ix)?.kind_str().to_string();
        if !self.fits_beside(target, direction, &kind, Some(tab), cx) {
            if from == target {
                return None;
            }
            return self.move_tab(tab, target, usize::MAX, window, cx).then_some(target);
        }
        let new = self.layout.move_item_to_split(from, ix, target, direction)?;
        self.commit(window, cx);
        Some(new)
    }

    /// Makes `pane` active and focuses its active widget.
    pub fn focus_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let before = self.layout.active_pane();
        if !self.layout.set_active_pane(pane) {
            return false;
        }
        self.focus_active(window, cx);
        if before != pane {
            cx.notify();
        }
        true
    }

    /// Focuses the active widget's focus handle, or the dock itself.
    pub fn focus_active(&self, window: &mut Window, cx: &mut App) {
        let handle = self.layout.active_item().and_then(|t| t.focus_handle(cx)).unwrap_or_else(|| self.focus_handle.clone());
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

    /// After a structural change: discard hidden widgets, build shown ones, focus, persist.
    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.add_menu.as_ref().is_some_and(|m| self.layout.pane(m.pane).is_none()) {
            self.drop_launcher(window, cx);
        }
        self.retidy();
        self.sync_tabs(window, cx);
        self.focus_active(window, cx);
        self.changed(cx);
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(DockEvent::LayoutChanged);
        cx.notify();
    }

    // ── actions ─────────────────────────────────────────────────────

    fn split_dir(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.split_active(d, window, cx);
    }

    /// The arrows' keyboard form: several tabs split the active one out, one widget is pulled
    /// a step (see [`Layout::pull_plan`]); flat arrangements swap with the neighbour.
    fn move_active_tab(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.active_pane();
        self.pull_pane(pane, d, false, window, cx);
    }

    /// The active widget becomes a tab of the neighbouring pane in `d`.
    fn join_active_tab(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.active_pane();
        self.pull_pane(pane, d, true, window, cx);
    }

    fn focus_dir(&mut self, d: Direction, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(n) = self.layout.neighbor(self.layout.active_pane(), d) {
            self.focus_pane(n, window, cx);
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.layout.active_item()
            && t.closable(cx)
        {
            let id = t.id();
            self.close_tab(id, window, cx);
        }
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.layout.active_pane();
        let before = self.layout.pane(pane).map(|p| p.active);
        if self.layout.activate_relative(pane, delta) && self.layout.pane(pane).map(|p| p.active) != before {
            self.commit(window, cx);
        }
    }

    // ── sizing & drag and drop ─────────────────────────────────────

    fn widget_minimum(&self, kind: &str, cx: &App) -> Minimum {
        let base = cx.try_global::<WidgetRegistry>().and_then(|r| r.traits_ref(kind).and_then(|t| t.min_size));
        Minimum::of(base, f32::from(self.min_pane_size), f32::from(cx.theme().metrics.text_base))
    }

    fn minimum(&self, node: &Node<Tab>, cx: &App) -> Minimum {
        sizing::minimum(node, &|t: &Tab| Some(self.widget_minimum(t.kind_str(), cx)), None).unwrap_or_else(|| self.widget_minimum("", cx))
    }

    /// Simulate the proposed layout, including the removal of the dragged tab.
    /// When the viewport is already too small, keep existing views reachable
    /// by scrolling; don't create additional off-screen panels.
    fn fits_beside(&self, pane: PaneId, direction: Direction, kind: &str, moving: Option<TabId>, cx: &App) -> bool {
        let Some(target) = self.layout.pane(pane) else { return false };
        if target.items.len() == 1 && Some(target.items[0].id()) == moving {
            return false;
        }
        let available = self.viewport.bounds().size;
        if available.width <= px(0.) || available.height <= px(0.) {
            // Pre-layout API calls (and headless use): sizing is enforced on the first frame.
            return true;
        }
        let size = sizing::minimum(
            self.layout.root(),
            &|t: &Tab| (Some(t.id()) != moving).then(|| self.widget_minimum(t.kind_str(), cx)),
            Some((pane, direction.axis(), self.widget_minimum(kind, cx))),
        );
        size.is_some_and(|min| px(min.width) <= available.width && px(min.height) <= available.height)
    }

    /// Whether the pane is drawn without its card (its active kind is `frameless`).
    fn frameless(&self, pane: &TabsNode<Tab>, cx: &App) -> bool {
        pane.active_item()
            .is_some_and(|t| cx.try_global::<WidgetRegistry>().and_then(|r| r.traits_ref(t.kind_str())).is_some_and(|k| k.frameless))
    }

    /// The tab a drag refers to: the dragged tab itself, or the first tab whose kind and
    /// saved state match a dragged view.
    fn dragged_tab(&self, drag: &WidgetDrag, dock_id: EntityId, cx: &App) -> Option<&Tab> {
        let (pane, ix) = self.layout.find(|t| match drag {
            WidgetDrag::Tab { dock, tab, .. } => *dock == dock_id && t.id() == *tab,
            WidgetDrag::View { snapshot, .. } => t.kind_str() == snapshot.kind && matches_target(&t.save_state(cx), &snapshot.state),
            WidgetDrag::Pane { .. } => false,
        })?;
        self.layout.pane(pane)?.items.get(ix)
    }

    fn can_drop_beside(&self, drag: &WidgetDrag, pane: PaneId, dir: Direction, dock_id: EntityId, cx: &App) -> bool {
        match drag {
            // A flat arrangement reorders panes instead of nesting them.
            WidgetDrag::Pane { pane: source, .. } if self.arrangement.is_flat() => return *source != pane,
            WidgetDrag::Pane { pane: source, .. } => {
                return *source != pane && self.fits_after(cx, |sim| sim.move_pane_to_split(*source, pane, dir));
            }
            WidgetDrag::Tab { .. } if self.arrangement.is_flat() => return false,
            _ => {}
        }
        if let Some(tab) = self.dragged_tab(drag, dock_id, cx) {
            self.fits_beside(pane, dir, tab.kind_str(), Some(tab.id()), cx)
        } else if let WidgetDrag::View { snapshot, .. } = drag {
            self.fits_beside(pane, dir, &snapshot.kind, None, cx)
        } else {
            false
        }
    }

    /// What dropping `drag` on `pane` does. `index` is a gap in the tab strip (a drop on the
    /// strip), `None` a drop on the content area (`zone`). An existing tab moves there (or is
    /// just shown when dropped on its own pane's content); a dragged view with no matching
    /// tab opens a new one. Notifies only when something changed or an overlay was shown.
    pub fn drop_drag(
        &mut self,
        drag: &WidgetDrag,
        pane: PaneId,
        zone: DropZone,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_target = self.drop_target.take().is_some();
        let changed = self.apply_drop(drag, pane, zone, index, window, cx);
        // A change already notified; otherwise only the drop overlay went away.
        if had_target && !changed {
            cx.notify();
        }
    }

    /// Returns true if the dock changed (and notified).
    fn apply_drop(
        &mut self,
        drag: &WidgetDrag,
        pane: PaneId,
        zone: DropZone,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let dock_id = cx.entity_id();
        if let WidgetDrag::Pane { dock, pane: source, .. } = drag {
            return *dock == dock_id && self.apply_pane_drop(*source, pane, zone, index, window, cx);
        }
        let Some(tabs) = self.layout.pane(pane) else { return false };
        let frameless = index.is_none() && self.frameless(tabs, cx);
        if !drag.allowed(dock_id, frameless) {
            return false;
        }
        if let Some(id) = self.dragged_tab(drag, dock_id, cx).map(Tab::id) {
            let Some((from, ix)) = self.locate_tab(id) else { return false };
            match zone {
                DropZone::Center if from == pane && index.is_none() => self.activate_at(from, ix, window, cx),
                DropZone::Center => {
                    let at = index.map_or(usize::MAX, |gap| insertion_index(Some((from, ix)), pane, gap));
                    if from == pane && at.min(tabs.items.len() - 1) == ix {
                        // Dropped back into its own gap: just show it.
                        return self.activate_at(from, ix, window, cx);
                    }
                    self.move_tab(id, pane, at, window, cx)
                }
                DropZone::Edge(dir) => match self.move_tab_to_split(id, pane, dir, window, cx) {
                    Some(_) => true,
                    None => self.locate_tab(id).is_some_and(|(p, i)| self.activate_at(p, i, window, cx)),
                },
            }
        } else if let WidgetDrag::View { snapshot, .. } = drag {
            self.open_snapshot(snapshot.clone(), Some(pane), zone, index, window, cx);
            true
        } else {
            false
        }
    }

    // ── rendering ──────────────────────────────────────────────────

    fn render_node(&self, node: &Node<Tab>, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match node {
            Node::Tabs(tabs) => self.render_pane(tabs, t, window, cx),
            Node::Split(s) => {
                let split_id = s.id;
                let axis = s.axis;
                let horizontal = axis == Axis::Horizontal;
                let dock_id = cx.entity_id();
                let minimums: Vec<_> = s.children.iter().map(|child| self.minimum(child, cx)).collect();
                let along_axis: Vec<_> = minimums.iter().map(|size| size.along(axis)).collect();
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
                        if this.layout.drag_divider(split_id, d.handle, f32::from(extent), f32::from(pos - origin), &along_axis) {
                            this.resizing = true;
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
                            .min_w(px(minimums[i].width))
                            .min_h(px(minimums[i].height))
                            .overflow_hidden()
                            .when(horizontal, |d| d.h_full())
                            .when(!horizontal, |d| d.w_full())
                            .child(self.render_node(child, t, window, cx)),
                    );
                    if i + 1 < n {
                        container = container.child(self.render_divider_handle(dock_id, split_id, i, horizontal, t, cx));
                    }
                }
                container.into_any_element()
            }
        }
    }

    fn render_pane(&self, pane: &TabsNode<Tab>, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let pane_id = pane.id;
        let is_active_pane = pane_id == self.layout.active_pane();
        let dock_id = cx.entity_id();
        let c = &t.colors;
        // A pair of documents can sit side by side. Tool groups and larger sets use the same switcher.
        let compact = {
            let registry = cx.try_global::<WidgetRegistry>();
            let is_tool = |tab: &Tab| registry.and_then(|r| r.traits_ref(tab.kind_str())).is_some_and(|k| k.tool);
            pane.items.len() > 2
                || pane.items.len() == 2 && pane.items.iter().any(|tab| tab.title(cx).chars().count() > 16)
                || pane.items.len() == 2 && pane.items.iter().all(is_tool)
        };
        // Arrow navigation keeps focus on the selection as it moves. Tabbing
        // into another pane also changes the destination of dock shortcuts.
        let dock = cx.weak_entity();
        let strip = window.use_keyed_state(("tab-strip", pane_id.0), cx, |window, cx| {
            let bar = cx.focus_handle();
            let focus = cx.on_focus_in(&bar, window, move |strip: &mut TabStrip, window, cx| {
                let _ = dock.update(cx, |this, cx| {
                    if this.layout.active_pane() != pane_id && this.layout.set_active_pane(pane_id) {
                        cx.notify();
                    }
                    if strip.selection.contains_focused(window, cx)
                        && let Some(tabs) = this.layout.pane(pane_id)
                    {
                        strip.scroll.scroll_to_item(tabs.active);
                    }
                });
            });
            TabStrip {
                scroll: gpui::ScrollHandle::new(),
                previous: std::cell::Cell::new(None),
                bar,
                selection: cx.focus_handle().tab_stop(true),
                _focus: focus,
            }
        });
        let strip = strip.read(cx);
        let active = pane.active_item().map(|tab| (pane.active, tab.id(), t.metrics.text_base));
        if (strip.previous.replace(active) != active || self.resizing) && active.is_some() {
            strip.scroll.scroll_to_item(pane.active);
        }

        let selection = strip.selection.clone();
        let bar = strip.bar.clone();
        let mut tabs_row = div()
            .id(("tabs", pane_id.0))
            .role(gpui::Role::TabList)
            .aria_label("Views")
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .pl(px(8.))
            .gap(px(2.))
            .track_scroll(&strip.scroll)
            .overflow_x_scroll();
        for (ix, tab) in pane.items.iter().enumerate() {
            if compact && ix != pane.active {
                continue;
            }
            let focus = (ix == pane.active).then_some(&selection);
            tabs_row = tabs_row.child(self.render_tab(pane_id, ix, tab, focus, is_active_pane, pane.items.len() == 1, compact, t, cx));
        }
        let end = pane.items.len();
        let (drop_bg, accent) = (c.accent_subtle, c.accent);
        let active_title = pane.active_item().map(|tab| tab.title(cx));
        let drop_area = div()
            .id(("tab-drop", pane_id.0))
            .debug_selector(move || format!("dock-header:{}", pane_id.0))
            .flex_1()
            .flex()
            .items_center()
            .justify_end()
            .overflow_hidden()
            .h_full()
            .min_w(px(2.))
            // The empty part of the header is the handle of the whole pane (like the empty
            // part of a browser's tab strip): drag it to move the widget, double-click it to
            // fill the dock or put it back.
            .when_some(active_title.clone(), |d, title| {
                d.on_drag(WidgetDrag::Pane { dock: dock_id, pane: pane_id, title }, WidgetDrag::preview)
            })
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                if ev.click_count() >= 2 {
                    this.toggle_maximize(pane_id, cx);
                }
            }))
            .child(self.render_arrows(pane_id, &active_title.unwrap_or_default(), t, cx))
            .drag_over::<WidgetDrag>(move |s, drag, _, _| if drag.allowed(dock_id, false) { s.bg(drop_bg).border_l_2().border_color(accent) } else { s })
            .on_drop(cx.listener(move |this, drag: &WidgetDrag, window, cx| {
                this.drop_drag(drag, pane_id, DropZone::Center, Some(end), window, cx);
            }));

        let menu_open = self.add_menu.as_ref().is_some_and(|m| m.pane == pane_id);
        let (text, selected) = (c.text, c.selected);
        let open_tip = SharedString::from(format!("Open view · {}", self.labels.open));
        let add_button = div().relative().flex_none().mx(px(PICKER_GUTTER)).child(
            div()
                // A press outside the menu dismisses it on mouse down.
                // Keep that press from reopening it on mouse up.
                .id(("add", pane_id.0))
                .role(gpui::Role::Button)
                .aria_label("Open view")
                .aria_keyshortcuts(aria_shortcut("t"))
                .aria_expanded(menu_open)
                .focusable()
                .tab_stop(true)
                .flex()
                .items_center()
                .justify_center()
                .w(px(PICKER_WIDTH))
                .h(px(32.))
                .rounded_full()
                .border_1()
                .border_color(if menu_open { accent } else { gpui::transparent_black() })
                .bg(if menu_open { drop_bg } else { gpui::transparent_black() })
                .text_color(if menu_open { accent } else { c.text_muted })
                .cursor_pointer()
                .focus_visible(move |s| s.border_color(accent).text_color(accent))
                .hover(move |s| s.bg(selected).text_color(text))
                .active(move |s| s.bg(drop_bg))
                .child(glyph(ic::CARET_DOWN, 16.))
                .when(!menu_open, |d| {
                    d.tooltip(move |_, cx| cx.new(|_| DockTip(open_tip.clone())).into()).on_click(cx.listener(move |this, _, w, cx| {
                        cx.stop_propagation();
                        this.launcher(pane_id, None, w, cx);
                    }))
                }),
        );

        // A single view or a collapsed tab group uses the title as a switcher.
        // Keep its close target outside that switcher and the scrolling strip.
        let header_close = pane.active_item().filter(|tab| (compact || pane.items.len() == 1) && tab.closable(cx));
        let tab_bar = div()
            .id(("tab-bar", pane_id.0))
            .group("pane-header")
            .relative()
            .track_focus(&bar)
            .flex()
            .flex_none()
            .items_center()
            .h(px(TAB_BAR_HEIGHT))
            .w_full()
            .child(tabs_row.child(drop_area))
            // Fetched from the live widget every frame: the dock never keeps it.
            .children(pane.active_item().and_then(|tab| tab.toolbar(cx)))
            .children(self.render_arrange_control(pane_id, t, cx))
            .when_some(header_close, |d, tab| d.child(self.close_button(tab.id(), &tab.title(cx), t, cx).mr(px(10.))))
            .when(!compact && pane.items.len() == 2, |d| d.child(add_button))
            .when(menu_open, |d| d.child(self.render_add_menu(pane_id, t, window, cx)));

        // ── content ──
        let frameless = self.frameless(pane, cx);
        let dragging_tab = cx.has_active_drag() && self.drop_target.is_some_and(|(p, _)| p == pane_id);
        let flat = self.arrangement.is_flat();
        let content = div()
            .id(("content", pane_id.0))
            .relative()
            .flex()
            .flex_1()
            .w_full()
            .min_h(px(0.))
            .overflow_hidden()
            .map(|d| match pane.active_item() {
                // Memoized: re-rendered only when the widget itself notifies.
                Some(tab) => match tab.widget() {
                    Some(w) => d.child(w.view().cached(StyleRefinement::default().size_full())),
                    // Not reachable: every mutation re-syncs, so the active tab is live.
                    None => d,
                },
                None => d.child(self.render_empty_pane(pane_id, t, cx)),
            })
            .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<WidgetDrag>, _window, cx| {
                if !e.drag(cx).allowed(dock_id, frameless) {
                    return;
                }
                let pos = e.event.position;
                // The strips along the dock's edge take the drop (window edge zones).
                if !matches!(e.drag(cx), WidgetDrag::View { .. }) && this.near_window_edge(pos) {
                    if this.drop_target.take().is_some() {
                        cx.notify();
                    }
                    return;
                }
                let is_pane = matches!(e.drag(cx), WidgetDrag::Pane { .. });
                if is_pane && matches!(e.drag(cx), WidgetDrag::Pane { pane: source, .. } if *source == pane_id) {
                    // Over its own pane: nothing to drop on.
                    if this.drop_target.take().is_some() {
                        cx.notify();
                    }
                    return;
                }
                this.drop_is_pane = is_pane;
                let b = e.bounds;
                let inside = b.contains(&pos);
                let target = if inside {
                    let x = f32::from(pos.x - b.origin.x) / f32::from(b.size.width).max(1.0);
                    let y = f32::from(pos.y - b.origin.y) / f32::from(b.size.height).max(1.0);
                    let zone = match DropZone::from_fractions(x, y) {
                        DropZone::Edge(dir) if !this.can_drop_beside(e.drag(cx), pane_id, dir, dock_id, cx) => DropZone::Center,
                        zone => zone,
                    };
                    Some((pane_id, zone))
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
            .on_drop(cx.listener(move |this, drag: &WidgetDrag, window, cx| {
                let zone = match this.drop_target {
                    Some((p, z)) if p == pane_id => z,
                    _ => DropZone::Center,
                };
                this.drop_drag(drag, pane_id, zone, None, window, cx);
            }))
            .when(dragging_tab, |d| {
                let zone = self.drop_target.map(|(_, z)| z).unwrap_or(DropZone::Center);
                let overlay = div()
                    .absolute()
                    .bg(c.accent_subtle)
                    .flex()
                    .justify_center()
                    .items_start()
                    .pt(t.metrics.gap_lg)
                    .child(
                        div()
                            .bg(c.elevated)
                            .shadow_md()
                            .font_weight(FontWeight::MEDIUM)
                            .rounded(t.metrics.radius)
                            .px(px(11.))
                            .py(px(6.))
                            .text_color(c.accent)
                            .text_size(t.metrics.text_sm)
                            .child(match zone {
                                DropZone::Center if self.drop_is_pane => "Swap places",
                                DropZone::Edge(Direction::Left | Direction::Up) if self.drop_is_pane && flat => "Move before",
                                DropZone::Edge(Direction::Right | Direction::Down) if self.drop_is_pane && flat => "Move after",
                                DropZone::Center => "Open as tab",
                                DropZone::Edge(Direction::Left) => "Place left",
                                DropZone::Edge(Direction::Right) => "Place right",
                                DropZone::Edge(Direction::Up) => "Place above",
                                DropZone::Edge(Direction::Down) => "Place below",
                            }),
                    )
                    .border_2()
                    .border_color(c.accent);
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
            .when(!frameless, |d| {
                let d = d.bg(c.background);
                match self.arrangement {
                    Arrangement::Tiles => d.rounded(t.metrics.radius_lg),
                    Arrangement::Grid => d.rounded(t.metrics.radius).border_1().border_color(c.border),
                    // The focused row of a list is marked by its border.
                    Arrangement::List => {
                        d.rounded(t.metrics.radius).border_1().border_color(if is_active_pane { c.accent } else { c.border })
                    }
                    Arrangement::Cards => d.rounded(t.metrics.radius_lg).border_1().border_color(c.border_strong).shadow_md(),
                }
            })
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                if menu_open {
                    return;
                }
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

    fn close_button(&self, tab: TabId, title: &str, t: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let c = &t.colors;
        let (selected, accent, text) = (c.selected, c.accent, c.text);
        let tip = SharedString::from(format!("Close view · {}", self.labels.close));
        div()
            .id(("tab-close", tab.0))
            .role(gpui::Role::Button)
            .aria_label(format!("Close {title}"))
            .aria_keyshortcuts(format!("{} Delete", aria_shortcut("w")))
            .focusable()
            .tab_stop(true)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(CLOSE_SIZE))
            .cursor_pointer()
            .rounded(t.metrics.radius_sm)
            .text_color(c.text_faint)
            .focus_visible(move |s| s.bg(selected).text_color(accent).border_1().border_color(accent))
            .hover(move |s| s.bg(selected).text_color(text))
            .child(glyph(ic::CLOSE, 14.))
            .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_tab(tab, window, cx);
            }))
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tab(
        &self,
        pane: PaneId,
        ix: usize,
        tab: &Tab,
        focus: Option<&FocusHandle>,
        pane_active: bool,
        single: bool,
        compact: bool,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab_id = tab.id();
        let title = tab.title(cx);
        let icon = tab.icon(cx);
        let closable = tab.closable(cx);
        let heading = single || compact;
        let menu_open = self.add_menu.is_some();
        let active = focus.is_some();
        let dock = cx.entity_id();
        let c = &t.colors;
        let (hover, text, accent, selected) = (c.hover, c.text, c.accent, c.selected);
        let highlight = active && pane_active;
        // Even the narrowest supported widget can show the start of its
        // title and its close button together, without scrolling sideways.
        let width_limit = tab_width_limit(self.widget_minimum(tab.kind_str(), cx));
        let open_hint = SharedString::from(format!("Open view · {}", self.labels.open));
        let tip = if single {
            open_hint.clone()
        } else if compact {
            SharedString::from("Switch view")
        } else {
            title.clone()
        };
        div()
            .id(("tab", tab_id.0))
            .debug_selector(|| format!("dock-tab:{title}"))
            .role(gpui::Role::Tab)
            .aria_label(title.clone())
            .aria_selected(active)
            .when_some(focus, |d, handle| {
                d.track_focus(handle)
                    .aria_description("Use Left and Right to switch tabs. Press Enter to focus the view.")
                    .focus_visible(move |s| s.bg(selected).border_color(accent).text_color(accent))
                    .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, window, cx| {
                        if ev.keystroke.modifiers.modified() {
                            return;
                        }
                        let Some(tabs) = this.layout.pane(pane) else { return };
                        let n = tabs.items.len();
                        if n == 0 {
                            return;
                        }
                        let to = match ev.keystroke.key.as_str() {
                            "left" => (ix + n - 1) % n,
                            "right" => (ix + 1) % n,
                            "home" => 0,
                            "end" => n - 1,
                            "enter" | "space" | "down" if heading => {
                                cx.stop_propagation();
                                this.switch_inspector(pane, window, cx);
                                return;
                            }
                            "enter" => {
                                // Into the view (the dock itself when the widget takes no focus).
                                cx.stop_propagation();
                                let handle = tabs.active_item().and_then(|t| t.focus_handle(cx)).unwrap_or_else(|| this.focus_handle.clone());
                                window.focus(&handle, cx);
                                return;
                            }
                            "delete" if closable => {
                                cx.stop_propagation();
                                this.close_tab(tab_id, window, cx);
                                return;
                            }
                            _ => return,
                        };
                        cx.stop_propagation();
                        this.select_at(pane, to, window, cx);
                    }))
            })
            .when(self.add_menu.is_none(), |d| d.tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into()))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    this.activate_at(pane, ix, w, cx);
                    cx.emit(DockEvent::TabMenu { tab: tab_id, position: ev.position });
                }),
            )
            .relative()
            .flex()
            .min_w_0()
            .when(!heading, |d| d.flex_none())
            .items_center()
            .gap(px(8.))
            .h(px(36.))
            .pl(px(7.))
            .pr(if !heading && active && closable { px(4.) } else { px(9.) })
            .max_w(width_limit)
            .rounded(px(11.))
            .border_1()
            .border_color(gpui::transparent_black())
            .text_size(if heading { t.metrics.text_base + px(1.) } else { t.metrics.text_base })
            .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
            .text_color(if active { text } else { c.text_muted })
            .when(active && !single && !compact, |d| d.bg(if highlight { c.selected } else { c.hover }))
            .when(!active || heading, |d| d.hover(move |s| s.bg(hover).text_color(text)))
            .cursor_pointer()
            .when_some(icon, |d, icon| {
                d.child(glyph(icon, if heading { 18. } else { 16. }).text_color(if highlight { accent } else { c.text_muted }))
            })
            .child(div().min_w_0().truncate().child(title.clone()))
            .when(heading, |d| {
                d.aria_description(if single { open_hint.clone() } else { SharedString::from("Switch view") })
                    .aria_expanded(self.add_menu.as_ref().is_some_and(|menu| menu.pane == pane))
                    .child(glyph(ic::CARET_DOWN, 13.).text_color(c.text_muted))
            })
            .when(active && closable && !heading, |d| d.child(self.close_button(tab_id, &title, t, cx)))
            .on_click(cx.listener(move |this, _, window, cx| {
                if heading {
                    if !menu_open {
                        this.switch_inspector(pane, window, cx);
                    }
                } else {
                    this.activate_at(pane, ix, window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    if closable {
                        this.close_tab(tab_id, window, cx);
                    }
                }),
            )
            .on_drag(WidgetDrag::Tab { dock, tab: tab_id, title }, WidgetDrag::preview)
            // Use the same hit regions for the preview and the actual drop.
            // Absolute children avoid shifting tabs when the marker appears.
            .children([false, true].map(|after| {
                let gap = ix + usize::from(after);
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .w(relative(0.5))
                    .when(after, |d| d.right_0())
                    .when(!after, |d| d.left_0())
                    .drag_over::<WidgetDrag>(move |s, drag, _, _| {
                        if !drag.allowed(dock, false) {
                            return s;
                        }
                        let marker = if after { s.border_r_2() } else { s.border_l_2() };
                        marker.border_color(accent)
                    })
                    .on_drop(cx.listener(move |this, drag: &WidgetDrag, window, cx| {
                        this.drop_drag(drag, pane, DropZone::Center, Some(gap), window, cx);
                    }))
            }))
            .into_any_element()
    }

    fn render_empty_pane(&self, pane: PaneId, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let (hover, accent, text) = (c.accent_hover, c.accent, c.text);
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(t.metrics.gap)
            .text_color(c.text_muted)
            .text_size(t.metrics.text_sm)
            .child(glyph(ic::LAYOUT, 24.))
            .child(div().font_weight(FontWeight::MEDIUM).text_size(t.metrics.text_base).text_color(text).child("No views open"))
            .child(
                div()
                    .id(("open-widget", pane.0))
                    .debug_selector(|| "dock-open-view".to_string())
                    .role(gpui::Role::Button)
                    .aria_label("Open view")
                    .aria_keyshortcuts(aria_shortcut("t"))
                    .focusable()
                    .tab_stop(true)
                    .flex()
                    .items_center()
                    .gap(t.metrics.gap_sm)
                    .px(t.metrics.gap)
                    .h(t.metrics.row_height + px(4.))
                    .rounded(t.metrics.radius)
                    .bg(accent)
                    .text_color(c.accent_text)
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .focus_visible(move |s| s.border_2().border_color(text))
                    .child(glyph(ic::PLUS, 16.))
                    .child("Open view")
                    .child(div().ml(t.metrics.gap_sm).font_weight(FontWeight::MEDIUM).text_size(t.metrics.text_xs).child(self.labels.open.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| this.launcher(pane, None, window, cx))),
            )
            .into_any_element()
    }
}

impl Render for Dock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        self.labels = ShortcutLabels::new(window, &self.focus_handle, cx);
        if !cx.has_active_drag() {
            self.drop_target = None;
        }
        let shown = self.maximized.and_then(|p| self.layout.pane(p));
        let min = match shown {
            Some(pane) => pane.items.iter().map(|tab| self.widget_minimum(tab.kind_str(), cx)).fold(
                self.widget_minimum("", cx),
                |a, b| Minimum { width: a.width.max(b.width), height: a.height.max(b.height) },
            ),
            None => self.minimum(self.layout.root(), cx),
        };
        let root = match shown {
            Some(pane) => self.render_pane(pane, &t, window, cx),
            None => self.render_node(self.layout.root(), &t, window, cx),
        };
        // Cards float on the frame, a little apart from its edge.
        let pad = if self.arrangement == Arrangement::Cards && shown.is_none() { 8. } else { 0. };
        let strips = self.render_edge_strips(&t, cx);
        // No background: panes are cards on the app's frame (frameless panes show it).
        div()
            .id("dock")
            .key_context("Dock")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .track_scroll(&self.viewport)
            .overflow_x_scroll()
            .overflow_y_scroll()
            .text_color(t.colors.text)
            .font(t.ui_font())
            .on_action(cx.listener(|this, _: &OpenWidgetPicker, w, cx| {
                if this.add_menu.is_some() {
                    this.dismiss_launcher(w, cx);
                } else {
                    this.launcher(this.active_pane(), None, w, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SplitRight, w, cx| this.split_dir(Direction::Right, w, cx)))
            .on_action(cx.listener(|this, _: &SplitLeft, w, cx| this.split_dir(Direction::Left, w, cx)))
            .on_action(cx.listener(|this, _: &SplitUp, w, cx| this.split_dir(Direction::Up, w, cx)))
            .on_action(cx.listener(|this, _: &SplitDown, w, cx| this.split_dir(Direction::Down, w, cx)))
            .on_action(cx.listener(|this, _: &CloseActiveTab, w, cx| {
                if this.add_menu.is_some() {
                    this.dismiss_launcher(w, cx);
                } else {
                    this.close_active_tab(w, cx);
                }
            }))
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
            .on_action(cx.listener(|this, _: &JoinTabLeft, w, cx| this.join_active_tab(Direction::Left, w, cx)))
            .on_action(cx.listener(|this, _: &JoinTabRight, w, cx| this.join_active_tab(Direction::Right, w, cx)))
            .on_action(cx.listener(|this, _: &JoinTabUp, w, cx| this.join_active_tab(Direction::Up, w, cx)))
            .on_action(cx.listener(|this, _: &JoinTabDown, w, cx| this.join_active_tab(Direction::Down, w, cx)))
            .on_action(cx.listener(|this, _: &ArrangeTiles, w, cx| this.set_arrangement(Arrangement::Tiles, w, cx)))
            .on_action(cx.listener(|this, _: &ArrangeGrid, w, cx| this.set_arrangement(Arrangement::Grid, w, cx)))
            .on_action(cx.listener(|this, _: &ArrangeList, w, cx| this.set_arrangement(Arrangement::List, w, cx)))
            .on_action(cx.listener(|this, _: &ArrangeCards, w, cx| this.set_arrangement(Arrangement::Cards, w, cx)))
            .on_action(cx.listener(|this, _: &ToggleMaximizePane, _, cx| {
                let pane = this.layout.active_pane();
                this.toggle_maximize(pane, cx);
            }))
            .on_drop(cx.listener(|this, _: &DraggedDivider, _, cx| this.end_resize(cx)))
            // A divider drag released outside the dock (status bar, overlay,
            // outside the window) never reaches `on_drop`: end it here too.
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_resize(cx)))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex_none()
                    .p(px(pad))
                    .min_w(px(min.width + 2. * pad))
                    .min_h(px(min.height + 2. * pad))
                    .child(root)
                    .children(strips),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_marker_uses_the_gap_before_removal() {
        let mut layout = Layout::new();
        let pane = layout.active_pane();
        for title in ["Agents", "Diff", "Symbols"] {
            layout.add_item(pane, title, true);
        }
        let at = insertion_index(Some((pane, 0)), pane, 2);
        assert!(layout.move_item(pane, 0, pane, at));
        assert_eq!(layout.pane(pane).unwrap().items, ["Diff", "Agents", "Symbols"]);

        let at = insertion_index(Some((pane, 2)), pane, 0);
        assert!(layout.move_item(pane, 2, pane, at));
        assert_eq!(layout.pane(pane).unwrap().items, ["Symbols", "Diff", "Agents"]);
        assert_eq!(insertion_index(Some((pane, 1)), pane, 1), 1);
        assert_eq!(insertion_index(Some((pane, 1)), pane, 2), 1);
        assert_eq!(insertion_index(Some((pane, 0)), pane, 3), 2);
        assert_eq!(insertion_index(Some((pane, 0)), PaneId(pane.0 + 1), 3), 3);
        assert_eq!(insertion_index(None, pane, 3), 3);
    }

    #[test]
    fn minimum_width_reserves_title_icon_close_and_picker() {
        for kind in ["", "sidebar", "chat", "agents", "diff", "symbols", "files"] {
            for size in [13., 14., 15., 18.] {
                let min = Minimum::of(sizing::preview_base(kind), 120., size);
                let limit = f32::from(tab_width_limit(min));
                let fixed = 7. + 16. + 2. * 8. + CLOSE_SIZE + 4. + 2.;
                assert!(limit - fixed >= 5. * size);
                assert!(limit + PICKER_WIDTH + 2. * PICKER_GUTTER <= min.width);
            }
        }
    }

    #[test]
    fn aria_shortcuts_use_the_platform_modifier() {
        let expected = if cfg!(target_os = "macos") { "Meta+t" } else { "Control+t" };
        assert_eq!(aria_shortcut("t"), expected);
        let labels = ShortcutLabels::default();
        assert_eq!(labels.open.as_ref(), mlc_ui_theme::keys::label("secondary-t"));
        assert!(!labels.close.is_empty());
    }
}
