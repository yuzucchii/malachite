//! Changing the rows of a list under a reader: the row at the top of the view stays where it is.
//!
//! `ListState` knows rows by their index only. [`Edits`] compares the old and the new rows by key, so that a row both have
//! keeps its measured height and its place, and carries the change out ([`Edits::apply`]). A
//! `uniform_list` knows only how far it is scrolled: [`keep_top_row`].

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;

use gpui::{ListOffset, ListState, UniformListScrollHandle, px};

/// What a list shows that is at its very top when rows come in there ([`Edits::apply`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtStart {
    /// The new rows: the newest commit, the agent that has just started.
    ShowNew,
    /// What it showed: the page before is only loaded, not asked for.
    KeepRow,
}

/// How one list of rows became another: the fewest rows are replaced, the others keep their identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edits {
    /// Top to bottom: old rows, and how many new ones take their place.
    splices: Vec<(Range<usize>, usize)>,
    old_len: usize,
}

impl Edits {
    /// Compares two lists of rows by `key`, which tells a row from all others in its list.
    ///
    /// ```
    /// use mlc_ui_scroll::Edits;
    ///
    /// let edits = Edits::between(&["a", "b", "c"], &["a", "c", "d"], |name| *name);
    /// assert_eq!(edits.splices(), [(1..2, 0), (3..3, 1)]);
    /// assert_eq!(edits.kept().collect::<Vec<_>>(), [(0, 0), (2, 1)]);
    /// ```
    pub fn between<R, K: Eq + Hash>(old: &[R], new: &[R], key: impl Fn(&R) -> K) -> Self {
        let mut edits = Self { splices: Vec::new(), old_len: old.len() };
        // What both begin and end with is most of every list: only the rest is looked up.
        let prefix = old.iter().zip(new).take_while(|(a, b)| key(a) == key(b)).count();
        if prefix == old.len() && prefix == new.len() {
            return edits;
        }
        let rest = old.len().min(new.len()) - prefix;
        let suffix = old.iter().rev().zip(new.iter().rev()).take(rest).take_while(|(a, b)| key(a) == key(b)).count();
        let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
        let place: HashMap<K, usize> = (prefix..new_end).map(|j| (key(&new[j]), j)).collect();
        let both = (prefix..old_end).filter_map(|i| Some((i, *place.get(&key(&old[i]))?))).collect();
        let (mut o, mut n) = (prefix, prefix);
        for (i, j) in longest_ascending(both).into_iter().chain([(old_end, new_end)]) {
            if i > o || j > n {
                edits.splices.push((o..i, j - n));
            }
            (o, n) = (i + 1, j + 1);
        }
        edits
    }

    /// Both lists have the same rows in the same order (their contents may differ).
    pub fn is_empty(&self) -> bool {
        self.splices.is_empty()
    }

    /// Top to bottom: old rows, and how many new ones take their place.
    pub fn splices(&self) -> &[(Range<usize>, usize)] {
        &self.splices
    }

    /// The rows that stayed, top to bottom: the old index and the new one. The caller tells the list which of them have
    /// other contents now (`ListState::remeasure_items`).
    pub fn kept(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let (mut o, mut n) = (0, 0);
        self.splices.iter().cloned().chain([(self.old_len..self.old_len, 0)]).flat_map(move |(range, count)| {
            let (from, to, len) = (o, n, range.start - o);
            (o, n) = (range.end, n + len + count);
            (0..len).map(move |i| (from + i, to + i))
        })
    }

    /// Tells `list` about the new rows. What the reader sees stays: the first visible row that is still there keeps its
    /// distance from the top of the view, whatever changed above it. A list that follows its end goes on doing so.
    ///
    /// Rows that come in above count as 0 px high until they are drawn (GPUI draws some of them ahead), so a hard flick
    /// stops at the first one that was drawn instead of going past the others.
    pub fn apply(&self, list: &ListState, at_start: AtStart) {
        if self.is_empty() {
            return;
        }
        let top = list.logical_scroll_top();
        let shows_new = at_start == AtStart::ShowNew && top.item_ix == 0 && top.offset_in_item == px(0.);
        // The row at the top went away or moved: hold on to the next one in sight. (One that stayed needs no help.)
        let view = list.viewport_bounds();
        let mut below = self.kept().skip_while(|(o, _)| *o < top.item_ix).peekable();
        let hold = match below.peek() {
            Some((o, _)) if *o == top.item_ix => None,
            _ => below.find_map(|(o, n)| Some((n, list.bounds_for_item(o)?.top() - view.top()))).filter(|(_, distance)| *distance < view.size.height),
        };
        for (range, count) in self.splices.iter().rev() {
            list.splice(range.clone(), *count);
        }
        if shows_new {
            if list.logical_scroll_top().item_ix != 0 {
                list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
            }
        } else if let Some((n, distance)) = hold {
            list.scroll_to(ListOffset { item_ix: n, offset_in_item: px(0.) });
            // What is above it was drawn before, unless a new row is right there: then it is the first in view.
            if n > 0 && self.kept().any(|(_, kept)| kept == n - 1) {
                list.scroll_by(-distance);
            }
        }
    }
}

/// Before the `rows` of a `uniform_list` are replaced under a reader: the one at the top of the view stays there. `place`
/// says where that row is among the new ones; `None`, and a list that was not drawn yet, change nothing.
pub fn keep_top_row(handle: &UniformListScrollHandle, rows: usize, place: impl FnOnce(usize) -> Option<usize>) {
    let state = handle.0.borrow();
    let Some(drawn) = state.last_item_size.filter(|_| rows > 0) else { return };
    let height = drawn.contents.height / rows as f32;
    let mut offset = state.base_handle.offset();
    let top = (-offset.y / height).max(0.) as usize;
    if let Some(new) = place(top) {
        offset.y -= height * (new as f32 - top as f32);
        state.base_handle.set_offset(offset);
    }
}

/// The most pairs, in their order, whose second number ascends (the first ones do).
fn longest_ascending(pairs: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // For every length, the pair that ends such a run lowest; and for every pair the one before it in its run.
    let mut ends: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(pairs.len());
    for (k, &(_, j)) in pairs.iter().enumerate() {
        let len = ends.partition_point(|&e| pairs[e].1 < j);
        before.push(len.checked_sub(1).map(|l| ends[l]));
        if len == ends.len() {
            ends.push(k);
        } else {
            ends[len] = k;
        }
    }
    let mut run: Vec<(usize, usize)> = std::iter::successors(ends.last().copied(), |&k| before[k]).map(|k| pairs[k]).collect();
    run.reverse();
    run
}
