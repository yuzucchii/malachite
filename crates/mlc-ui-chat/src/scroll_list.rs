//! [`scroll_list`]: how this crate puts a `gpui::list` on screen.

use gpui::{AnyElement, App, List, ListState, Window, list};
use mlc_ui_kit::{ScrollGuard, ScrollProbe};

/// A `gpui::list` that takes part in scroll arbitration (docs/specs/scroll.md): the wheel moves it or the dock behind it,
/// never both. `key` tells it from the other lists at the same place in the tree; the view it is in is part of its
/// identity already.
///
/// This is `list(..).guard_scroll(..)` and one thing more: the list can be put back. While the dock owns a gesture (it took
/// the wheel at the end of the transcript, or it brought the transcript under a resting pointer), the list's own listener
/// still moves the list first, and `guard_scroll` has no way to undo that for a [`ListState`]: the transcript scrolled
/// along with the dock and let go of its tail. The scrollbar's setter writes the very number the guard reads, and takes
/// hold of the end again when that is where the list was.
pub(crate) fn scroll_list(
    state: &ListState,
    key: &'static str,
    render: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
) -> ScrollGuard<List> {
    let back = state.clone();
    let probe = ScrollProbe::from(state).restoring(move |to, _| back.set_offset_from_scrollbar(to));
    let rows = list(state.clone(), render); // scroll-lint: allow(guarded on the next line, with a probe that can put the list back)
    ScrollGuard::keyed(rows, probe, key)
}
