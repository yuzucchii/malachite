//! [`scroll_list`]: how this crate puts a `gpui::list` on screen.

use std::panic::Location;

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, List, ListState, Pixels, ScrollEvent,
    StyleRefinement, Styled, Window, list, px,
};
use mlc_ui_kit::{ScrollGuard, ScrollProbe};

/// A `gpui::list` that takes part in scroll arbitration (docs/specs/scroll.md): the wheel moves it or the dock behind it,
/// never both. `key` tells it from the other lists at the same place in the tree; the view it is in is part of its
/// identity already.
///
/// This is `list(..).guard_scroll(..)` for a list that has to hold its end (the transcript follows its tail). The list's
/// own listener runs before the guard and has moved the list by the time the guard sees that the event is not the list's.
/// `guard_scroll` cannot undo that for a [`ListState`], and a move of two pixels is enough to let go of the tail: the next
/// message then arrives out of view. The scrollbar's setter can undo it. It writes the very number the guard reads, and
/// takes hold of the end again when that is where the list was. It is used in the two cases there are:
///
/// * the dock owns the gesture (it took the wheel at the end of the transcript, or it brought the transcript under a
///   resting pointer): the guard refuses the move and undoes it, given a way to;
/// * the event is a swipe to the side, whose vertical part is the jitter of a hand: see [`ScrollList::paint`].
pub(crate) fn scroll_list(
    state: &ListState,
    key: &'static str,
    render: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
) -> ScrollList {
    let back = state.clone();
    let probe = ScrollProbe::from(state).restoring(move |to, _| back.set_offset_from_scrollbar(to));
    let rows = list(state.clone(), render); // scroll-lint: allow(guarded on the next line, with a probe that can put the list back)
    ScrollList { list: ScrollGuard::keyed(rows, probe, key), state: state.clone() }
}

/// See [`scroll_list`]. It is the guarded list in every respect but one listener.
pub(crate) struct ScrollList {
    list: ScrollGuard<List>,
    state: ListState,
}

/// Whether an event is more of a swipe to the side than a scroll up or down: not input for a list, by the rule of the guard.
fn sideways(event: &ScrollEvent) -> bool {
    let delta = event.delta.pixel_delta(px(1.));
    delta.x.abs() > delta.y.abs()
}

impl Element for ScrollList {
    type RequestLayoutState = <ScrollGuard<List> as Element>::RequestLayoutState;
    type PrepaintState = <ScrollGuard<List> as Element>::PrepaintState;

    fn id(&self) -> Option<ElementId> { self.list.id() }

    fn source_location(&self) -> Option<&'static Location<'static>> { self.list.source_location() }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.list.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.list.prepaint(id, inspector_id, bounds, layout, window, cx)
    }

    /// Puts the list back after a swipe to the side that neither something in it nor the list itself has taken.
    ///
    /// The listener is registered before those of the list and its guard, so in the bubble phase it is asked after them,
    /// and only if none of them kept the event: a table in a row that pans, or the list in a flick of its own that drifts to
    /// the side, stop it before.
    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let state = self.state.clone();
        let mut before = None;
        window.on_mouse_event(move |event: &ScrollEvent, phase, _, _| match phase {
            DispatchPhase::Capture => before = sideways(event).then(|| state.scroll_px_offset_for_scrollbar()),
            DispatchPhase::Bubble => {
                if let Some(before) = before.take()
                    && state.scroll_px_offset_for_scrollbar() != before
                {
                    state.set_offset_from_scrollbar(before);
                }
            }
        });
        self.list.paint(id, inspector_id, bounds, layout, prepaint, window, cx);
    }
}

impl Styled for ScrollList {
    fn style(&mut self) -> &mut StyleRefinement { self.list.style() }
}
