//! Where a NEW widget lands (the placement style chosen in Settings). The tree logic is pure
//! and lives in [`crate::layout`] (`Layout::place`); this wires it to the dock: the room
//! check, commit and the carousel's re-centring. Existing widgets are never moved by it.

use gpui::{Context, Window};

use super::Dock;
use crate::layout::{Direction, PaneId, PlacementStyle};
use crate::tab::Tab;

impl Dock {
    pub fn placement(&self) -> PlacementStyle {
        self.placement
    }

    /// Chooses where new widgets open. Nothing that is already open moves, except that the
    /// carousel centres the focused column as soon as it is chosen.
    pub fn set_placement(&mut self, style: PlacementStyle, cx: &mut Context<Self>) {
        if self.placement == style {
            return;
        }
        self.placement = style;
        self.carousel_centre = None;
        if self.recentre() {
            self.changed(cx);
        } else {
            cx.notify();
        }
    }

    /// Carousel: widens the column of the active pane when the focus moved to another one.
    /// Returns whether sizes changed. A no-op in every other style.
    pub(super) fn recentre(&mut self) -> bool {
        if self.placement != PlacementStyle::Carousel || self.maximized.is_some() {
            return false;
        }
        let active = self.layout.active_pane();
        if self.carousel_centre == Some(active) {
            return false;
        }
        self.carousel_centre = Some(active);
        self.layout.carousel_focus(active)
    }

    /// Opens a NEW widget `tab` according to the placement style, relative to `focus` (the
    /// active pane when `None` or gone). With the `Split` style the opener's own choice
    /// stands: `legacy` splits beside the pane in that direction, `None` makes it a tab. Any
    /// style falls back to a tab of the focused pane when the dock has no room for another one.
    pub(super) fn place_tab(
        &mut self,
        tab: Tab,
        focus: Option<PaneId>,
        legacy: Option<Direction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let focus = focus.filter(|p| self.layout.pane(*p).is_some()).unwrap_or(self.layout.active_pane());
        let style = self.placement;
        if style == PlacementStyle::Split {
            return match legacy {
                Some(d) => self.split_tab(tab, focus, d, window, cx),
                None => self.insert_tab(tab, focus, usize::MAX, window, cx).0,
            };
        }
        if let Some(d) = self.layout.placement_direction(focus, style)
            && !self.fits_beside(focus, d, tab.kind_str(), None, cx)
        {
            return self.insert_tab(tab, focus, usize::MAX, window, cx).0;
        }
        let pane = self.layout.place(tab, focus, style);
        self.carousel_centre = None;
        self.recentre();
        self.commit(window, cx);
        pane
    }

    /// Adds a live `widget` as a new widget (see [`Dock::place_tab`]); `legacy` is what the
    /// `Split` style does with it.
    pub fn add_widget_placed(
        &mut self,
        widget: crate::widget::AnyWidget,
        focus: Option<PaneId>,
        legacy: Option<Direction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let tab = self.live_tab(widget, cx);
        self.place_tab(tab, focus, legacy, window, cx)
    }

    /// Opens a new widget from a saved `snapshot` (a pinned room, say) as a new widget.
    pub fn open_snapshot_placed(
        &mut self,
        snapshot: crate::WidgetSnapshot,
        focus: Option<PaneId>,
        legacy: Option<Direction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let tab = Tab::dormant(self.alloc_tab(), snapshot);
        self.place_tab(tab, focus, legacy, window, cx)
    }
}
