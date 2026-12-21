//! Arbitration for the two list elements GPUI has: `uniform_list` and `list`.
//!
//! Neither is a `div`, so neither can be a `ScrollArea`; each is wrapped in a [`ScrollGuard`] instead. The guard
//! forwards the builder methods of the list (`with_decoration`, `with_sizing_behavior`, ...) and the styling traits,
//! so `.guard_scroll(..)` takes the place of `.track_scroll(..)` in the chain and nothing after it changes.

use gpui::{
    ElementId, List, ListHorizontalSizingBehavior, ListSizingBehavior, ListState, Styled, UniformList, UniformListDecoration,
    UniformListScrollHandle,
};

use super::guard::ScrollGuard;

/// Makes a `uniform_list` take part in scroll arbitration.
pub trait UniformListScrollExt: Sized {
    /// Tracks the list with `handle` (what `.track_scroll(&handle)` does) and guards it. It replaces
    /// `.track_scroll(..)` in the chain: the list's own builder methods (`with_decoration`, `with_sizing_behavior`,
    /// `with_horizontal_sizing_behavior`, `with_width_from_item`, `y_flipped`) and styling keep working after it.
    ///
    /// The list takes input along its own axis only, like [`scroll_y`](crate::ScrollExt::scroll_y): GPUI would scroll it
    /// up or down for a sideways swipe, which belongs to whatever pans sideways behind it.
    ///
    /// ```text
    /// before: uniform_list("rows", n, render).track_scroll(&self.scroll).with_decoration(scrollbar)
    /// after:  uniform_list("rows", n, render).guard_scroll(&self.scroll).with_decoration(scrollbar)
    /// ```
    ///
    /// ```
    /// use gpui::{UniformListScrollHandle, div, prelude::*, uniform_list};
    /// use mlc_ui_scroll::UniformListScrollExt;
    ///
    /// let scroll = UniformListScrollHandle::new();
    /// let _rows = uniform_list("rows", 10, |range, _, _| range.map(|_| div()).collect::<Vec<_>>())
    ///     .guard_scroll(&scroll)
    ///     .size_full();
    /// ```
    fn guard_scroll(self, handle: &UniformListScrollHandle) -> ScrollGuard<UniformList>;
}

impl UniformListScrollExt for UniformList {
    fn guard_scroll(self, handle: &UniformListScrollHandle) -> ScrollGuard<UniformList> {
        let mut list = self.track_scroll(handle);
        list.style().restrict_scroll_to_axis = Some(true);
        ScrollGuard::new(list, handle)
    }
}

/// The builder methods of `UniformList`, forwarded.
impl ScrollGuard<UniformList> {
    /// See [`UniformList::with_decoration`].
    pub fn with_decoration(self, decoration: impl UniformListDecoration + 'static) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.with_decoration(decoration), core }
    }

    /// See [`UniformList::with_sizing_behavior`].
    pub fn with_sizing_behavior(self, behavior: ListSizingBehavior) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.with_sizing_behavior(behavior), core }
    }

    /// See [`UniformList::with_horizontal_sizing_behavior`].
    pub fn with_horizontal_sizing_behavior(self, behavior: ListHorizontalSizingBehavior) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.with_horizontal_sizing_behavior(behavior), core }
    }

    /// See [`UniformList::with_width_from_item`].
    pub fn with_width_from_item(self, item_index: Option<usize>) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.with_width_from_item(item_index), core }
    }

    /// See [`UniformList::y_flipped`].
    pub fn y_flipped(self, y_flipped: bool) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.y_flipped(y_flipped), core }
    }
}

/// Makes a `gpui::list` (the chat transcript) take part in scroll arbitration.
pub trait ListScrollExt: Sized {
    /// Guards the list that renders `state`. A `list` has no element id, so the guard needs `key`: unique among the
    /// elements at that place in the tree and stable across frames (`"chat-transcript"`; add the pane or entity id
    /// when the same view can be open twice). `state` is the [`ListState`] the list was built with; the list's own
    /// scroll handling (`ListState::set_scroll_handler`, follow-tail mode) keeps working unchanged. It can sit
    /// anywhere in the chain: `with_sizing_behavior` and styling work after it.
    ///
    /// ```text
    /// before: list(self.list.clone(), render).flex_1().w_full()
    /// after:  list(self.list.clone(), render).guard_scroll(&self.list, "chat-transcript").flex_1().w_full()
    /// ```
    ///
    /// ```
    /// use gpui::{ListAlignment, ListState, div, list, prelude::*, px};
    /// use mlc_ui_scroll::ListScrollExt;
    ///
    /// let state = ListState::new(0, ListAlignment::Bottom, px(600.));
    /// let _transcript = list(state.clone(), |_, _, _| div().into_any_element())
    ///     .guard_scroll(&state, "chat-transcript")
    ///     .flex_1()
    ///     .w_full();
    /// ```
    fn guard_scroll(self, state: &ListState, key: impl Into<ElementId>) -> ScrollGuard<List>;
}

impl ListScrollExt for List {
    fn guard_scroll(self, state: &ListState, key: impl Into<ElementId>) -> ScrollGuard<List> {
        ScrollGuard::keyed(self, state, key)
    }
}

/// The builder methods of `List`, forwarded.
impl ScrollGuard<List> {
    /// See [`List::with_sizing_behavior`].
    pub fn with_sizing_behavior(self, behavior: ListSizingBehavior) -> Self {
        let Self { inner, core } = self;
        Self { inner: inner.with_sizing_behavior(behavior), core }
    }
}
