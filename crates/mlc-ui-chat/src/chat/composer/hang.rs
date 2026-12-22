//! Popups that hang from something whose place is known only once the frame is laid out: the box, or a button in it.
//!
//! Reading that place while the frame is being built gives the place of the frame before. After a resize the popup is then
//! drawn beside its button, and it stays there until something else makes the chat draw again. Both elements here build
//! the popup later in the SAME frame: [`once_laid_out`] when everything else has its place, [`standing_on`] when the box it
//! is a child of has.

use gpui::{AvailableSpace, Deferred, Element, GlobalElementId, Hsla, InspectorElementId, LayoutId, Position, Size, Style, size};
use mlc_ui_kit::layout::responsive;

use super::*;

/// What `build` returns, built after the rest of the frame is laid out. The places that elements of this frame wrote down
/// (`on_children_prepainted`) are up to date by then. For popups over the whole window; `build` positions them itself.
pub(super) fn once_laid_out(build: impl FnOnce(&mut Window, &mut App) -> Option<AnyElement> + 'static) -> Deferred {
    deferred(responsive(move |_, window, cx| div().children(build(window, cx))).absolute().size_0()).priority(7)
}

type BuildPanel = Box<dyn FnOnce(Size<Pixels>, &mut Window, &mut App) -> AnyElement>;

/// See [`standing_on`].
pub(super) struct StandingOn {
    gap: Pixels,
    dim: Hsla,
    build: Option<BuildPanel>,
}

/// A panel that stands on the box this is a child of, `gap` above it and at its left edge. `build` is told how much room
/// there is: as wide as the box, up to the edge of the pane (what the box is clipped by). Everything above the box is
/// dimmed with `dim`.
///
/// It belongs to the box: drawn in the same pass, after what is above the box, in its element tree (so the keys of the box
/// stay captured) and clipped by the pane. That is why it is no deferred overlay.
pub(super) fn standing_on(gap: Pixels, dim: Hsla, build: impl FnOnce(Size<Pixels>, &mut Window, &mut App) -> AnyElement + 'static) -> StandingOn {
    StandingOn { gap, dim, build: Some(Box::new(build)) }
}

impl Element for StandingOn {
    type RequestLayoutState = ();
    /// The dimmed area and the panel over it.
    type PrepaintState = Option<[AnyElement; 2]>;

    fn id(&self) -> Option<ElementId> { None }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    /// The upper edge of the box, inside its border.
    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style { position: Position::Absolute, ..Style::default() };
        style.inset.top = px(0.).into();
        style.inset.left = px(0.).into();
        style.inset.right = px(0.).into();
        style.size.height = px(0.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let build = self.build.take()?;
        let above = size(window.viewport_size().width, bounds.top().max(px(0.)));
        let mut dim = div().debug_selector(|| "suggestions-dim".into()).size_full().bg(self.dim).into_any_element();
        dim.prepaint_as_root(Point::default(), above.map(AvailableSpace::Definite), window, cx);

        let foot = bounds.top() - self.gap;
        let room = size(bounds.size.width, (foot - window.content_mask().bounds.top()).max(px(0.)));
        let mut panel = build(room, window, cx);
        let height = panel.layout_as_root(room.map(AvailableSpace::Definite), window, cx).height;
        panel.prepaint_at(point(bounds.left(), foot - height), window, cx);
        Some([dim, panel])
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        layers: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        for layer in layers.iter_mut().flatten() {
            layer.paint(window, cx);
        }
    }
}
