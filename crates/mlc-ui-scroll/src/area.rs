//! [`ScrollArea`]: a `div` scroll container that takes part in scroll arbitration, and the [`ScrollExt`] methods
//! that make one.

use std::panic::Location;

use gpui::{
    A11ySubtreeBuilder, AnyElement, App, Bounds, Div, Element, ElementId, GlobalElementId, InspectorElementId,
    Hitbox, Hsla, InteractiveElement, Interactivity, LayoutId, Overflow, ParentElement, Pixels, ScrollHandle, StatefulInteractiveElement, Stateful,
    StyleRefinement, Styled, Window,
};

use super::bar::{Bar, Scroller, ThumbDrag};
use super::guard::{GuardCore, ScrollProbe};

/// A scroll container that is arbitrated: one wheel or trackpad event moves it **or** the container behind it,
/// never both. Made by [`ScrollExt::scroll_y`], [`scroll_x`](ScrollExt::scroll_x),
/// [`scroll_xy`](ScrollExt::scroll_xy) or [`scroll_axes`](ScrollExt::scroll_axes) on a `Div`, and used like the
/// `div` it wraps: it forwards `Styled`, `ParentElement`, `InteractiveElement` and `StatefulInteractiveElement`,
/// so the rest of the builder chain (`.flex_1()`, `.child(..)`, `.on_scroll(..)`, `.when(..)`, `.debug_selector(..)`,
/// `.role(..)`, ...) is unchanged.
///
/// It owns a [`ScrollHandle`] and persists it in element state under the element id, so the scroll position
/// survives re-renders. A handle recreated on every frame is the classic bug that resets a scroller to the top
/// whenever its view re-renders; that cannot happen here. Pass your own with [`ScrollArea::track_scroll`] when
/// you need to read the offset or call `scroll_to_item`.
pub struct ScrollArea {
    /// Always `Some`; taken apart only while the area is laid out.
    div: Option<Stateful<Div>>,
    /// The caller's handle, if it gave one.
    handle: Option<ScrollHandle>,
    /// False when no axis scrolls (`scroll_axes(id, false, false)`): then this is the plain container.
    scrolls: bool,
    /// See [`ScrollArea::wheel_pans`].
    any_axis: bool,
    core: Option<GuardCore>,
    /// See [`ScrollArea::scrollbar`].
    bar_color: Option<Hsla>,
    /// Made while the area is laid out, with the hitbox of its rail once that is placed.
    bar: Option<(Bar, Option<Hitbox>)>,
}

struct AutoHandle(ScrollHandle);
struct AutoDrag(ThumbDrag);

impl ScrollArea {
    fn div(&self) -> &Stateful<Div> {
        self.div.as_ref().expect("a ScrollArea is only taken apart while it is being laid out")
    }

    fn div_mut(&mut self) -> &mut Stateful<Div> {
        self.div.as_mut().expect("a ScrollArea is only taken apart while it is being laid out")
    }

    /// Tracks the scroll position with `handle` instead of the handle the area keeps for itself: for
    /// `scroll_to_item`, `offset()`, `set_offset(..)`, `max_offset()`, `bounds()`. The handle's children are this
    /// area's direct children, as with `div().track_scroll(..)`.
    ///
    /// This shadows `StatefulInteractiveElement::track_scroll` on purpose: do not call the trait method on a
    /// `ScrollArea` through generics, it would not tell the guard which handle to watch.
    pub fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.handle = Some(handle.clone());
        self
    }

    /// For a container that scrolls along one axis only (a tab strip, a shelf row, a chip row): let input along the
    /// *other* axis pan it too. A vertical mouse wheel (or vertical trackpad movement) then scrolls a horizontal
    /// strip, which is how people expect a row of tabs to behave. (GPUI maps it so; the guard lets it stand.)
    ///
    /// Without it (the default of [`ScrollExt::scroll_x`] and [`ScrollExt::scroll_y`]) only input along the
    /// container's own axis moves it and the rest passes on to the container behind it: a vertical wheel over a
    /// wide code block or table scrolls the page, not the block. Arbitration is unchanged either way: when the
    /// container cannot move for an event, the event passes on.
    pub fn wheel_pans(mut self) -> Self {
        self.any_axis = true;
        self
    }

    /// Paint a scrollbar over the right edge while the content does not fit: it is seen without scrolling, and its thumb
    /// can be dragged. Leave [`RAIL`](crate::RAIL) pixels of padding at the right, or it covers content.
    pub fn scrollbar(mut self, color: impl Into<Hsla>) -> Self {
        self.bar_color = Some(color.into());
        self
    }
}

impl Styled for ScrollArea {
    fn style(&mut self) -> &mut StyleRefinement {
        self.div_mut().style()
    }
}

impl InteractiveElement for ScrollArea {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.div_mut().interactivity()
    }
}

impl StatefulInteractiveElement for ScrollArea {}

impl ParentElement for ScrollArea {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.div_mut().extend(elements);
    }
}

impl Element for ScrollArea {
    type RequestLayoutState = (<Stateful<Div> as Element>::RequestLayoutState, Option<GlobalElementId>);
    /// The div's own hitbox.
    type PrepaintState = <Stateful<Div> as Element>::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.div().id()
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        self.div().source_location()
    }

    fn a11y_role(&self) -> Option<gpui::accesskit::Role> {
        self.div().a11y_role()
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        self.div().write_a11y_info(node);
    }

    fn a11y_synthetic_children(&mut self, prepaint: &mut Self::PrepaintState, builder: &mut A11ySubtreeBuilder) {
        self.div_mut().a11y_synthetic_children(prepaint, builder);
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut identity = None;
        if self.scrolls || self.handle.is_some() {
            let handle = match (&self.handle, id) {
                (Some(handle), _) => handle.clone(),
                // The handle lives in element state under the id of this element: the same one every frame for
                // as long as the element keeps being drawn.
                (None, Some(id)) => window.with_element_state(id, |state: Option<AutoHandle>, _| {
                    let state = state.unwrap_or_else(|| AutoHandle(ScrollHandle::new()));
                    (state.0.clone(), state)
                }),
                (None, None) => {
                    // A ScrollArea is built from a div with an id, so this does not happen. Without an id there is no
                    // element state to keep the handle in: scroll anyway, from the top on every frame.
                    debug_assert!(false, "a ScrollArea needs an element id for its scroll handle");
                    ScrollHandle::new()
                }
            };
            let div = self.div.take().expect("a ScrollArea is only taken apart while it is being laid out");
            self.div = Some(div.track_scroll(&handle));
            if self.scrolls {
                let core = GuardCore { probe: ScrollProbe::from(&handle), key: None, any_axis: self.any_axis };
                identity = core.identity(id, window);
                self.core = Some(core);
            }
            self.bar = self.bar_color.zip(id).map(|(color, id)| {
                let drag = window.with_element_state(id, |state: Option<AutoDrag>, _| {
                    let state = state.unwrap_or_else(|| AutoDrag(ThumbDrag::default()));
                    (state.0.clone(), state)
                });
                (Bar { scroller: Scroller::Area(handle), color, drag }, None)
            });
        }
        let (layout_id, state) = self.div_mut().request_layout(id, inspector_id, window, cx);
        (layout_id, (state, identity))
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = self.div_mut().prepaint(id, inspector_id, bounds, &mut state.0, window, cx);
        if let Some((bar, rail)) = &mut self.bar {
            *rail = bar.prepaint(None, window);
        }
        hitbox
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // A div that scrolls always has a hitbox, and its scroll listener asks this very one, so "the pointer is over
        // this container" means the same to GPUI and to the guard, also when the container occludes.
        if let (Some(core), Some(hitbox)) = (self.core.as_ref(), prepaint.as_ref()) {
            core.paint(state.1.clone(), hitbox, window);
        }
        self.div_mut().paint(id, inspector_id, bounds, &mut state.0, prepaint, window, cx);
        if let Some((bar, Some(rail))) = &self.bar {
            bar.paint(rail, window);
        }
    }
}

/// Makes a scroll container out of a `Div`. The id moves from `.id(..)` into the call, because the area keeps
/// its own scroll handle in element state under it. (That is also why this is not offered on `Stateful<Div>`: a
/// `.track_scroll(..)` applied before the area existed would be replaced by the area's own handle without a
/// word. From a plain `Div` that cannot happen, and the compiler points at every site that has to move.)
///
/// ```text
/// before                                                      after
/// div().id("list").flex_col().overflow_y_scroll()             div().flex_col().scroll_y("list")
/// div().id("strip").overflow_x_scroll()                       div().scroll_x("strip")
/// div().id("tabs").track_scroll(&h).overflow_x_scroll()       div().scroll_x("tabs").wheel_pans().track_scroll(&h)
/// div().id("v").overflow_x_scroll().overflow_y_scroll()       div().scroll_xy("v")
/// div().id("b").when(c, |d| d.overflow_y_scroll())            div().scroll_axes("b", false, c)
/// ```
///
/// ```
/// use gpui::{ScrollHandle, div, prelude::*, px};
/// use mlc_ui_scroll::ScrollExt;
///
/// let handle = ScrollHandle::new();
/// let _list = div().flex_col().gap(px(4.)).scroll_y("list").track_scroll(&handle).child(div().h(px(900.)));
/// let _maybe = div().scroll_axes("body", false, true);
/// ```
pub trait ScrollExt: Sized {
    /// A container that scrolls vertically. Horizontal input passes on to the container behind it (see
    /// [`ScrollArea::wheel_pans`] to opt out).
    fn scroll_y(self, id: impl Into<ElementId>) -> ScrollArea {
        self.scroll_axes(id, false, true)
    }

    /// A container that scrolls horizontally. Vertical input passes on to the container behind it (see
    /// [`ScrollArea::wheel_pans`] to opt out).
    fn scroll_x(self, id: impl Into<ElementId>) -> ScrollArea {
        self.scroll_axes(id, true, false)
    }

    /// A container that scrolls both ways, like `overflow_scroll()`.
    fn scroll_xy(self, id: impl Into<ElementId>) -> ScrollArea {
        self.scroll_axes(id, true, true)
    }

    /// Scrolls on the axes that are `true`. With both `false` this is a plain container that does not scroll
    /// (and takes no part in arbitration): the replacement for `.when(cond, |d| d.overflow_y_scroll())`, as
    /// `scroll_axes(id, false, cond)`.
    fn scroll_axes(self, id: impl Into<ElementId>, x: bool, y: bool) -> ScrollArea;
}

impl ScrollExt for Div {
    fn scroll_axes(self, id: impl Into<ElementId>, x: bool, y: bool) -> ScrollArea {
        let mut div = self.id(id);
        // The same style the `overflow_*_scroll()` methods set. Set through the style so that nothing outside this
        // module names those methods (they are what a lint forbids).
        let style = div.style();
        if x {
            style.overflow.x = Some(Overflow::Scroll);
        }
        if y {
            style.overflow.y = Some(Overflow::Scroll);
        }
        // Input along the other axis does not move it: the guard sees to that. Not `restrict_scroll_to_axis`, which lets the
        // first event of a gesture choose the axis: a slow scroll that starts with a pixel to the side would not move it.
        ScrollArea { div: Some(div), handle: None, scrolls: x || y, any_axis: false, core: None, bar_color: None, bar: None }
    }
}
