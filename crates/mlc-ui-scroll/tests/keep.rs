//! Rows that come, go and change places under a reader (`Edits::apply`), in a drawn `gpui::list`.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{Entity, ListAlignment, ListOffset, ListState, TestAppContext, VisualTestContext, div, list, prelude::*, px};
use mlc_ui_scroll::scene::{Scene, open, redraw};
use mlc_ui_scroll::{AtStart, Edits, ListScrollExt};

/// A row called `n` is `20 + n % 7` px high.
type Rows = Rc<RefCell<Vec<u32>>>;

const HEIGHT: f32 = 200.;

struct Reader<'a> {
    rows: Rows,
    list: ListState,
    scene: Entity<Scene>,
    cx: &'a mut VisualTestContext,
}

fn reader(cx: &mut TestAppContext, rows: Vec<u32>, item_ix: usize, offset: f32) -> Reader<'_> {
    let list_state = ListState::new(rows.len(), ListAlignment::Top, px(100.));
    let rows: Rows = Rc::new(RefCell::new(rows));
    let (drawn, state) = (rows.clone(), list_state.clone());
    let (scene, cx) = open(cx, move |_, _| {
        let drawn = drawn.clone();
        let row = move |ix: usize, _: &mut gpui::Window, _: &mut gpui::App| {
            div().h(px(20. + (drawn.borrow()[ix] % 7) as f32)).w_full().into_any_element()
        };
        div().w(px(300.)).h(px(HEIGHT)).flex().flex_col().child(list(state.clone(), row).guard_scroll(&state, "rows").flex_1().w_full()).into_any_element()
    });
    list_state.scroll_to(ListOffset { item_ix, offset_in_item: px(offset) });
    redraw(cx, &scene);
    Reader { rows, list: list_state, scene, cx }
}

impl Reader<'_> {
    fn change(&mut self, new: Vec<u32>, at_start: AtStart) {
        let edits = Edits::between(&self.rows.borrow(), &new, |row| *row);
        edits.apply(&self.list, at_start);
        *self.rows.borrow_mut() = new;
        assert_eq!(self.list.item_count(), self.rows.borrow().len());
        redraw(self.cx, &self.scene);
    }

    /// The rows in view and where they start.
    fn seen(&self) -> Vec<(u32, f32)> {
        let top = self.list.viewport_bounds().top();
        let rows = self.rows.borrow();
        let first = self.list.logical_scroll_top().item_ix;
        (first..rows.len())
            .filter_map(|ix| Some((rows[ix], f32::from(self.list.bounds_for_item(ix)?.top() - top))))
            .take_while(|(_, y)| *y < HEIGHT)
            .collect()
    }

    fn y(&self, row: u32) -> f32 {
        self.seen().iter().find(|(r, _)| *r == row).unwrap_or_else(|| panic!("row {row} is not in view: {:?}", self.seen())).1
    }
}

#[test]
fn the_edits_turn_the_old_rows_into_the_new_ones() {
    let cases: [(&[u32], &[u32]); 9] = [
        (&[], &[]),
        (&[], &[1, 2]),
        (&[1, 2], &[]),
        (&[1, 2, 3], &[1, 2, 3]),
        (&[1, 2, 3], &[0, 1, 2, 3, 4]),
        (&[1, 2, 3, 4, 5], &[5, 1, 2, 4]),
        (&[1, 2, 3, 4, 5], &[1, 4, 2, 3, 6, 5]),
        (&[1, 2, 3], &[4, 5]),
        (&[1, 2, 3, 4], &[4, 3, 2, 1]),
    ];
    for (old, new) in cases {
        let edits = Edits::between(old, new, |row| *row);
        assert_eq!(edits.is_empty(), old == new);
        let mut kept = vec![None; new.len()];
        for (o, n) in edits.kept() {
            assert_eq!(old[o], new[n], "{old:?} -> {new:?}");
            kept[n] = Some(o);
        }
        // The splices, carried out from the bottom up, leave the kept rows and one gap for each new one.
        let mut rows: Vec<Option<usize>> = (0..old.len()).map(Some).collect();
        for (range, count) in edits.splices().iter().rev() {
            rows.splice(range.clone(), std::iter::repeat_n(None, *count));
        }
        assert_eq!(rows, kept, "{old:?} -> {new:?}");
    }
    let moved = Edits::between(&[1, 2, 3, 4, 5], &[1, 5, 2, 3, 4], |row| *row);
    assert_eq!(moved.kept().count(), 4, "one row moved: the other four stay");
}

#[gpui::test]
fn what_is_in_view_stays_whatever_changes_above_and_below(cx: &mut TestAppContext) {
    let mut r = reader(cx, (0..60).collect(), 20, 7.);
    let seen = r.seen();
    // Above: rows come, go and change places. Below: likewise.
    r.change((100..130).chain([5, 4]).chain(10..40).chain([200]).chain(40..50).collect(), AtStart::ShowNew);
    assert_eq!(r.seen(), seen);
}

#[gpui::test]
fn the_next_row_holds_its_place_when_the_one_at_the_top_goes(cx: &mut TestAppContext) {
    let mut r = reader(cx, (0..60).collect(), 20, 7.);
    let (y21, y25) = (r.y(21), r.y(25));
    assert!(y21 > 0.);
    // To the end of the list.
    r.change((0..20).chain(21..60).chain([20]).collect(), AtStart::ShowNew);
    assert_eq!((r.y(21), r.y(25)), (y21, y25));
    // And the three at the top at once.
    r.change((0..18).chain(25..60).collect(), AtStart::ShowNew);
    assert_eq!(r.y(25), y25);
    // A new row right above it: how high that is nobody knows yet, so the row that stays is the first in view.
    let first = r.seen()[0];
    let rest: Vec<u32> = r.rows.borrow().iter().copied().filter(|row| *row != first.0).collect();
    let next = r.seen()[1].0;
    let at = rest.iter().position(|row| *row == next).unwrap();
    r.change(rest[..at].iter().copied().chain([500]).chain(rest[at..].iter().copied()).collect(), AtStart::ShowNew);
    assert_eq!(r.seen()[0], (next, 0.));
}

#[gpui::test]
fn a_list_at_its_top_shows_what_comes_in_there_or_keeps_its_row(cx: &mut TestAppContext) {
    let mut r = reader(cx, (0..60).collect(), 0, 0.);
    r.change((90..95).chain(0..60).collect(), AtStart::ShowNew);
    assert_eq!(r.seen()[0], (90, 0.));
    r.change((80..95).chain(0..60).collect(), AtStart::KeepRow);
    assert_eq!(r.seen()[0], (90, 0.));
}
