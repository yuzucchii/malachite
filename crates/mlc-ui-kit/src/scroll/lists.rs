//! Arbitration for the two list elements GPUI has: `uniform_list` and `list`.

use gpui::{ElementId, List, ListState, UniformList, UniformListScrollHandle};

use super::guard::ScrollGuard;

/// Makes a `uniform_list` take part in scroll arbitration.
pub trait UniformListScrollExt: Sized {
    /// Tracks the list with `handle` (what `.track_scroll(&handle)` does) and guards it. Call it **last** in the
    /// chain: after `.with_decoration(..)`, `.with_sizing_behavior(..)` and the rest of the list's own methods.
    /// Styling and `InteractiveElement` methods still work after it.
    ///
    /// ```ignore
    /// // before
    /// uniform_list("rows", n, render).track_scroll(&self.scroll).with_decoration(ListScrollbar::new(id, &self.scroll))
    /// // after
    /// uniform_list("rows", n, render).with_decoration(ListScrollbar::new(id, &self.scroll)).guard_scroll(&self.scroll)
    /// ```
    fn guard_scroll(self, handle: &UniformListScrollHandle) -> ScrollGuard<UniformList>;
}

impl UniformListScrollExt for UniformList {
    fn guard_scroll(self, handle: &UniformListScrollHandle) -> ScrollGuard<UniformList> {
        ScrollGuard::new(self.track_scroll(handle), handle)
    }
}

/// Makes a `gpui::list` (the chat transcript) take part in scroll arbitration.
pub trait ListScrollExt: Sized {
    /// Guards the list that renders `state`. A `list` has no element id, so the guard needs `key`, unique among the
    /// elements at that place in the tree and stable across frames (`"chat-transcript"`; add the pane or entity id
    /// when the same view can be open twice). `state` is the [`ListState`] the list was built with; the list's own
    /// `on_scroll` handler (`ListState::set_scroll_handler`, follow-tail mode) keeps working unchanged.
    ///
    /// ```ignore
    /// // before
    /// list(self.list.clone(), render).size_full()
    /// // after
    /// list(self.list.clone(), render).size_full().guard_scroll(&self.list, "chat-transcript")
    /// ```
    fn guard_scroll(self, state: &ListState, key: impl Into<ElementId>) -> ScrollGuard<List>;
}

impl ListScrollExt for List {
    fn guard_scroll(self, state: &ListState, key: impl Into<ElementId>) -> ScrollGuard<List> {
        ScrollGuard::keyed(self, state, key)
    }
}
