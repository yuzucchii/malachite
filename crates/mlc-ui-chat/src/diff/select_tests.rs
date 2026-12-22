//! Selecting and copying lines of a change (the mechanism itself is tested in `mlc-ui-kit/tests/select.rs`).

use gpui::{Modifiers, TestAppContext, point};
use mlc_ui_kit::select::probe::*;

use super::scroll_tests::open;
use super::*;
use crate::test_stage::refresh;

#[gpui::test]
fn lines_are_copied_without_numbers_and_marks(cx: &mut TestAppContext) {
    let pane = open(cx, 700., 600.);
    let (diff, cx) = (pane.widget, pane.cx);
    let (from, to) = (before(cx, "old 1"), behind(cx, "new 2"));
    // From the gutter of the first line.
    drag(cx, point(from.x - px(20.), from.y), to);
    assert_eq!(copied(cx), "old 1\nnew 1\nold 2\nnew 2");
    // The whole file, most of it not on screen.
    clicks(cx, from, 1);
    press(cx, "a");
    let all: String = (0..60).map(|i| format!("\nold {i}\nnew {i}")).collect();
    assert_eq!(copied(cx), format!("@@ -1,60 +1,60 @@{all}"));
    // Scrolled away and back it is still selected.
    let list = diff.read_with(cx, |d, _| d.diff_list.clone());
    list.scroll_to(ListOffset { item_ix: 90, offset_in_item: px(0.) });
    refresh(cx);
    assert!(try_place(cx, "old 1").is_none() && !marked(cx).is_empty());
    let to = behind(cx, "new 50");
    list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
    refresh(cx);
    clicks(cx, from, 1);
    list.scroll_to(ListOffset { item_ix: 90, offset_in_item: px(0.) });
    refresh(cx);
    cx.simulate_click(to, Modifiers::shift());
    assert_eq!(copied(cx).lines().count(), 100);
}
