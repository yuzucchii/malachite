//! GPUI layout facts that keep producing overlap bugs, pinned as tests.
//!
//! GPUI has no z-index and does not clip by default: whatever a box cannot hold is painted
//! outside it, and boxes that come later in the tree paint over earlier ones. Most "the list
//! overlaps after a resize" bugs are one of the facts below. Each test builds the smallest tree
//! that shows the fact and asserts it, so the rule stays true for the GPUI that is vendored here
//! and the cure is visible next to the failure.

use gpui::{
    AnyElement, App, Context, IntoElement, Render, TestAppContext, UniformListScrollHandle, Window, container_query, div, prelude::*, px,
    uniform_list,
};
use mlc_ui_kit::{ScrollExt, UniformListScrollExt};
use std::rc::Rc;
use super::support::{self, Rig};

/// A view that builds whatever tree a test hands it.
struct Probe(Rc<dyn Fn() -> AnyElement>);

impl Render for Probe {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { (self.0)() }
}

fn mount<'a>(cx: &'a mut TestAppContext, build: impl Fn() -> AnyElement + 'static) -> Rig<'a> {
    cx.update(mlc_ui_theme::init);
    let build: Rc<dyn Fn() -> AnyElement> = Rc::new(build);
    let (mut rig, _) = support::mount_pane(cx, false, move |_: &mut Window, cx: &mut App| cx.new(|_| Probe(build.clone())));
    rig.resize(400., 300.);
    rig
}

fn long_text() -> String { "m".repeat(120) }

/// A flex item keeps the width of its content unless it says `min_w_0()`. A child that truncates
/// does not help: the *item* must opt out, or the row grows past its box and the next thing in
/// the row (here: nothing; in an app: the neighbouring column or the scrollbar) is overlapped.
#[gpui::test]
fn a_flex_item_needs_min_w_0_even_when_its_child_truncates(cx: &mut TestAppContext) {
    for (min_w_0, fits) in [(false, false), (true, true)] {
        let mut rig = mount(cx, move || {
            let column = div()
                .debug_selector(|| "column".into())
                .flex_1()
                .flex()
                .flex_col()
                .child(div().min_w_0().truncate().child(long_text()));
            let column = if min_w_0 { column.min_w_0() } else { column };
            div()
                .debug_selector(|| "row".into())
                .flex()
                .w(px(200.))
                .h(px(40.))
                .child(div().flex_none().size(px(36.)))
                .child(column)
                .into_any_element()
        });
        let row = rig.region("row").unwrap();
        let column = rig.region("column").unwrap();
        let inside = column.right() <= row.right() + 0.5;
        assert_eq!(inside, fits, "min_w_0={min_w_0}: the column is {:.0} px wide in a {:.0} px row", column.width(), row.width());
    }
}

/// A `flex_none` section does not shrink to make room for the next one, and a percentage
/// `max_h` is a share of the parent's height, not of what is left: a stack of such sections taller
/// than its box pushes the rest out of the box (it is painted, or clipped, outside).
#[gpui::test]
fn a_flex_none_section_does_not_make_room_for_the_next_one(cx: &mut TestAppContext) {
    let mut rig = mount(cx, || {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().debug_selector(|| "top".into()).flex_none().h(px(100.)))
            .child(
                div()
                    .debug_selector(|| "scrolling".into())
                    .flex_none()
                    .max_h(gpui::relative(0.5))
                    .scroll_y("scrolling")
                    .child(div().h(px(400.))),
            )
            .child(div().debug_selector(|| "rest".into()).flex_1().min_h_0())
            .into_any_element()
    });
    // 400 px: 100 + half of 400 leaves 100 for the rest.
    rig.resize(400., 400.);
    assert!((rig.region("scrolling").unwrap().height() - 200.).abs() < 0.5);
    assert!((rig.region("rest").unwrap().height() - 100.).abs() < 0.5);
    // 150 px: 100 + half of 150 is more than there is. The section keeps its share, the rest is
    // pushed below the bottom of the box.
    rig.resize(400., 150.);
    let (scrolling, rest) = (rig.region("scrolling").unwrap(), rig.region("rest").unwrap());
    assert!((scrolling.height() - 75.).abs() < 0.5, "the section did not give way: {scrolling:?}");
    assert!(rest.top() > 150., "the rest starts below the 150 px box: {rest:?}");
}

/// `uniform_list` lays every row out in the height of the FIRST row. A later row that is taller
/// (its own height, or wrapped text) is painted over the next row.
#[gpui::test]
fn a_uniform_list_row_taller_than_the_first_overlaps_the_next(cx: &mut TestAppContext) {
    let scroll = UniformListScrollHandle::new();
    let mut rig = mount(cx, move || {
        uniform_list("rows", 4, |range, _, _| {
            range
                .map(|i| {
                    // Row 1 is 50 px tall, the others 30.
                    div().debug_selector(move || format!("row-{i}")).h(px(if i == 1 { 50. } else { 30. })).w_full()
                })
                .collect::<Vec<_>>()
        })
        .guard_scroll(&scroll)
        .size_full()
        .into_any_element()
    });
    rig.resize(400., 300.);
    let rows = rig.indexed("row-", 4);
    assert_eq!(rows.len(), 4);
    // Row 1 is 20 px taller than its 30 px slot: it runs into row 2.
    assert!((rows[2].top() - rows[1].top() - 30.).abs() < 0.5, "slots are the first row's height");
    assert!(rows[1].bottom() > rows[2].top() + 19., "the taller row {:?} runs into the next {:?}", rows[1], rows[2]);
}

/// A container query hands the box it was given to the builder in the same frame, so a layout that
/// depends on the size needs neither a measurement after layout nor a second frame.
#[gpui::test]
fn a_container_query_sees_its_size_in_the_same_frame(cx: &mut TestAppContext) {
    let mut rig = mount(cx, || {
        container_query(|size, _window, _cx| {
            let wide = size.width >= px(300.);
            div().debug_selector(|| "content".into()).h(px(10.)).w(if wide { px(250.) } else { px(100.) })
        })
        .into_any_element()
    });
    for (width, expected) in [(400., 250.), (250., 100.), (320., 250.), (180., 100.)] {
        rig.resize_first_frame(width, 300.);
        let content = rig.region("content").unwrap();
        assert_eq!(content.width(), expected, "first frame at {width} px wide");
        // Each probe drops the view: mount again for the next width.
        drop(rig);
        rig = mount(cx, || {
            container_query(|size, _window, _cx| {
                let wide = size.width >= px(300.);
                div().debug_selector(|| "content".into()).h(px(10.)).w(if wide { px(250.) } else { px(100.) })
            })
            .into_any_element()
        });
    }
}
