//! Selecting and copying the text the owner reads: the one mechanism for the chat, code, output, diffs, files and errors.
//!
//! GPUI draws text and maps places in it to the screen, but has no selection. Here
//!
//! * [`SelectText`] is a text that can be selected (with links, if it has any);
//! * [`area`] is what one selection can run across. It keeps what was drawn inside it in the last frame and hears the
//!   mouse. [`auto_area`] is one only where no other is around it: a [`crate::CodeBlock`] or [`crate::Markdown`] is
//!   selectable wherever it stands, and part of the transcript inside of the chat;
//! * [`unit`] marks a row of a virtualized list, and [`Rows`] tells the area about the rows that are not on screen;
//! * [`ground`] is room around texts where a press selects too (between paragraphs, a line's gutter), [`solid`] is a control
//!   on top of text, where it never does, [`scroller`] an inner scroll container that follows a drag to its edges.
//!
//! A selection is anchored to **content**: the row, the text in it, the byte, never to pixels. So it holds while rows leave
//! the screen, move, or grow. It lives per window, not in a view: a window has one. A mouse move only finds the place under
//! the pointer in what was drawn; when that is another place, the one view that shows the area draws again, with everything
//! it keeps (parsed markdown, highlighting) untouched.
//!
//! **Keys.** cmd-C and cmd-A belong to where the owner was last: a press on text gives them to it, typing or selecting in
//! an input ([`leave`]) takes them back. The focus stays where it is, so a click on a message keeps the composer ready.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

use gpui::{AnyElement, App, Empty, Global, IntoElement, KeyBinding, SharedString, Window, WindowId};

mod area;
mod pick;
#[cfg(any(test, feature = "test-support"))]
pub mod probe;
mod shape;
mod text;

use area::Area;
pub use area::{SelectArea, area, auto_area, ground, scroll_handle, scroll_list, scroller, solid, unit};
pub use pick::Piece;
pub use text::{SelectText, words};

/// The identity of a row of a virtualized list, whatever its position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct UnitKey(pub u128, pub u64);

/// What an [`area`] around a virtualized list has to know about its rows, also those that are not on screen.
pub trait Rows {
    /// The row at `ix`, `None` behind the last.
    fn key(&self, ix: usize, cx: &App) -> Option<UnitKey>;
    /// Where the row is now, `None` when it is gone.
    fn position(&self, key: UnitKey, cx: &App) -> Option<usize>;
    /// The rows "Select all" takes when the owner clicked in row `ix` (outside of a code block): a message, a file.
    fn whole(&self, ix: usize, cx: &App) -> std::ops::Range<usize>;
    /// What a copy puts between two rows.
    fn gap(&self) -> &'static str;
    /// The texts of row `ix`, as [`SelectText`]s draw them. `None`: they are only known by building the row.
    fn texts(&self, ix: usize, cx: &App) -> Option<Vec<Piece>>;
    /// The row as it would be drawn, asked for where [`Self::texts`] is `None`.
    fn build(&self, _ix: usize, _window: &mut Window, _cx: &mut App) -> AnyElement {
        Empty.into_any_element()
    }
}

/// A place between two characters.
#[derive(Clone, Debug)]
struct Spot {
    unit: UnitKey,
    /// Which text of the row; [`END`] for the last, until the row is seen.
    nth: usize,
    at: usize,
    /// The text as it was last seen, to find the place again when it changes.
    text: SharedString,
}

const END: usize = usize::MAX;

/// What one press means: a place, a word, a paragraph, everything.
#[derive(Clone, Debug)]
struct Span {
    from: Spot,
    to: Spot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grain {
    Character,
    Word,
    Paragraph,
}

/// The selection reaches over both spans, whichever comes first. Two equal places: the owner clicked there, nothing is
/// selected.
#[derive(Clone)]
struct Selection {
    area: Weak<Area>,
    anchor: Span,
    head: Span,
    grain: Grain,
}

/// Per app: the selections of its windows, and which areas are being drawn right now.
#[derive(Default)]
struct Store {
    selections: RefCell<HashMap<WindowId, Selection>>,
    /// The areas whose children are being drawn, innermost last.
    drawing: RefCell<Vec<Rc<Area>>>,
    /// While a row that is not on screen is built for a copy: its texts.
    building: RefCell<Option<Vec<Piece>>>,
    #[cfg(any(test, feature = "test-support"))]
    areas: RefCell<Vec<Weak<Area>>>,
}

#[derive(Default)]
struct Selections(Rc<Store>);
impl Global for Selections {}

fn store(cx: &mut App) -> Rc<Store> {
    match cx.try_global::<Selections>() {
        Some(it) => it.0.clone(),
        None => cx.default_global::<Selections>().0.clone(),
    }
}

impl Store {
    /// The selection of `window` and its area, if that is still on screen.
    fn get(&self, window: WindowId) -> Option<(Selection, Rc<Area>)> {
        let selection = self.selections.borrow().get(&window)?.clone();
        let area = selection.area.upgrade()?;
        Some((selection, area))
    }

    /// The selection of `window`, if it is in `area`.
    fn within(&self, area: &Rc<Area>, window: WindowId) -> Option<Selection> {
        self.get(window).filter(|(_, its)| Rc::ptr_eq(its, area)).map(|(selection, _)| selection)
    }

    fn put(&self, window: WindowId, selection: Option<Selection>, cx: &mut App) {
        let before = self.get(window).map(|(_, area)| area);
        let now = selection.as_ref().and_then(|s| s.area.upgrade());
        {
            let mut all = self.selections.borrow_mut();
            // Areas that are gone, of this window or a closed one.
            all.retain(|_, s| s.area.strong_count() > 0);
            match selection {
                Some(s) => all.insert(window, s),
                None => all.remove(&window),
            };
        }
        if let Some(before) = before.filter(|b| now.as_ref().is_none_or(|n| !Rc::ptr_eq(b, n))) {
            before.redraw(cx);
        }
        if let Some(now) = now {
            now.redraw(cx);
        }
    }
}

/// Whether text is selected in the window.
pub fn has_selection(window: &Window, cx: &mut App) -> bool {
    selected_in(window.window_handle().window_id(), cx)
}

fn selected_in(window: WindowId, cx: &mut App) -> bool {
    store(cx).get(window).is_some_and(|(selection, area)| area.range(&selection, cx).is_some_and(|(from, to)| from < to))
}

/// Copies the selected text. Returns whether there is any. When rows between its ends are not on screen and only known by
/// building them, that happens with the next frame, and so does the copy.
pub fn copy(window: &Window, cx: &mut App) -> bool {
    let store = store(cx);
    let Some((selection, area)) = store.get(window.window_handle().window_id()) else { return false };
    area.range(&selection, cx).filter(|(from, to)| from < to).is_some_and(|range| {
        area.copy(range, cx);
        true
    })
}

/// Selects all of the thing the owner clicked or selected in last: the code block, else the message, the file or the whole
/// area. Returns whether there is one.
pub fn select_all(window: &Window, cx: &mut App) -> bool {
    let store = store(cx);
    let window = window.window_handle().window_id();
    let Some((selection, area)) = store.get(window) else { return false };
    let Some(all) = area.all_around(&selection.head.from, cx) else { return false };
    store.put(window, Some(Selection { anchor: all.clone(), head: all, grain: Grain::Character, ..selection }), cx);
    true
}

/// Puts the selection away: the owner writes or selects somewhere else.
pub fn leave(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let store = store(cx);
    if store.selections.borrow().contains_key(&id) {
        store.put(id, None, cx);
    }
}

/// The keys where no input has the focus (an input asks [`copy`] and [`select_all`] first itself).
pub(crate) fn init(cx: &mut App) {
    use crate::input::{Copy, SelectAll};
    let (c, a) = if cfg!(target_os = "macos") { ("cmd-c", "cmd-a") } else { ("ctrl-c", "ctrl-a") };
    cx.bind_keys([KeyBinding::new(c, Copy, None), KeyBinding::new(a, SelectAll, None)]);
    // An action no element took arrives here while its window is busy with it: look now, act right after.
    cx.on_action(|_: &Copy, cx| match cx.active_window() {
        Some(window) if selected_in(window.window_id(), cx) => cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| copy(window, cx));
        }),
        _ => cx.propagate(),
    });
    cx.on_action(|_: &SelectAll, cx| match cx.active_window() {
        Some(window) if store(cx).get(window.window_id()).is_some() => cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| select_all(window, cx));
        }),
        _ => cx.propagate(),
    });
}
