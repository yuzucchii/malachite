//! Which way a gesture goes is not what one event of it says: a hand gives a flick down a pixel to the side, often in its
//! very first event (docs/specs/scroll.md §3.7). The events are really a few milliseconds apart, because GPUI's own axis filter,
//! which must stay out of this, reads the real clock.
use std::time::Duration;

use gpui::{
    ListAlignment, ListState, ScrollHandle, TestAppContext, TouchPhase, UniformListScrollHandle, VisualTestContext, div, list, point,
    prelude::*, px, uniform_list,
};
use mlc_ui_scroll::scene::{event, open};
use mlc_ui_scroll::{ListScrollExt, ScrollExt, UniformListScrollExt};

fn play(cx: &mut VisualTestContext, events: &[(f32, f32)]) {
    for (i, (dx, dy)) in events.iter().enumerate() {
        let phase = if i == 0 { TouchPhase::Started } else { TouchPhase::Moved };
        cx.simulate_event(event(100., 100., *dx, *dy, phase));
        cx.executor().advance_clock(Duration::from_millis(8));
        std::thread::sleep(Duration::from_millis(3));
    }
}

fn flick(first: &[(f32, f32)], step: (f32, f32), n: usize) -> Vec<(f32, f32)> {
    first.iter().copied().chain(std::iter::repeat_n(step, n)).collect()
}

const STARTS: [&[(f32, f32)]; 4] = [&[(-1., 0.)], &[(-2., -1.)], &[(1., 0.), (0., 0.)], &[(-1., 0.), (-1., -1.)]];

/// A single list: a start that points sideways must not cost the gesture, however slow it is.
#[gpui::test]
fn a_vertical_scroll_that_starts_sideways_scrolls_a_list(cx: &mut TestAppContext) {
    for start in STARTS {
        for step in [-2., -5., -15.] {
            let h = ScrollHandle::new();
            let l = h.clone();
            let (_, cx) = open(cx, move |_, _| div().size(px(300.)).scroll_y("list").track_scroll(&l).child(div().h(px(9000.))).into_any_element());
            play(cx, &flick(start, (0., step), 20));
            assert!(f32::from(h.offset().y) <= step * 18., "start {start:?} step {step}: {:?}", h.offset().y);

            let h = UniformListScrollHandle::new();
            let l = h.clone();
            let (_, cx) = open(cx, move |_, _| {
                uniform_list("u", 300, |r, _, _| r.map(|_| div().h(px(30.))).collect::<Vec<_>>()).guard_scroll(&l).size(px(300.)).into_any_element()
            });
            play(cx, &flick(start, (0., step), 20));
            let y = f32::from(h.0.borrow().base_handle.offset().y);
            assert!(y <= step * 18., "uniform_list, start {start:?} step {step}: {y}");
        }
    }
}

/// The same over a list in a dock that pans sideways: the dock may take the first pixel, not the gesture.
#[gpui::test]
fn a_vertical_scroll_that_starts_sideways_is_the_lists_in_a_dock_that_pans(cx: &mut TestAppContext) {
    for start in STARTS {
        for step in [-2., -5., -15.] {
            for tall in [false, true] {
                let (dock, rows) = (ScrollHandle::new(), ScrollHandle::new());
                let (d, l) = (dock.clone(), rows.clone());
                let (_, cx) = open(cx, move |_, _| {
                    let rows = div().w(px(600.)).h(px(if tall { 600. } else { 300. })).flex_none().scroll_y("list").track_scroll(&l).child(div().h(px(9000.)));
                    div().flex().size(px(300.)).scroll_xy("dock").track_scroll(&d).child(rows).into_any_element()
                });
                play(cx, &flick(start, (0., step), 20));
                let (list, dock) = (f32::from(rows.offset().y), dock.offset());
                assert!(list <= step * 18., "start {start:?} step {step} tall {tall}: list {list} dock {dock:?}");
                assert!(dock.x.abs() <= px(3.) && dock.y == px(0.), "start {start:?} step {step} tall {tall}: dock {dock:?}");
            }
        }
    }
}

/// And over a wide code block in a page (the chat): the block may take the first pixel, not the page's gesture.
#[gpui::test]
fn a_vertical_scroll_that_starts_sideways_over_a_code_block_scrolls_the_page(cx: &mut TestAppContext) {
    for start in STARTS {
        for step in [-2., -5.] {
            let (page, code, state) = (ScrollHandle::new(), ScrollHandle::new(), ListState::new(40, ListAlignment::Top, px(200.)));
            let (p, c) = (page.clone(), code.clone());
            let block = |c: &ScrollHandle| div().flex().flex_none().h(px(400.)).scroll_x("code").track_scroll(c).child(div().flex_none().w(px(900.)));
            let (_, vcx) = open(cx, move |_, _| {
                div().flex().flex_col().size(px(300.)).scroll_y("page").track_scroll(&p).child(block(&c)).child(div().flex_none().h(px(3000.))).into_any_element()
            });
            play(vcx, &flick(start, (0., step), 20));
            assert!(f32::from(page.offset().y) <= step * 18., "start {start:?} step {step}: page {:?} code {:?}", page.offset().y, code.offset().x);
            assert!(code.offset().x.abs() <= px(3.));

            // In the transcript (gpui::list).
            let (st, c) = (state.clone(), ScrollHandle::new());
            let (_, vcx) = open(cx, move |_, _| {
                let c = c.clone();
                list(st.clone(), move |ix, _, _| if ix == 0 { block(&c).into_any_element() } else { div().h(px(80.)).into_any_element() })
                    .guard_scroll(&st, "chat")
                    .size(px(300.))
                    .into_any_element()
            });
            play(vcx, &flick(start, (0., step), 20));
            let y = f32::from(state.scroll_px_offset_for_scrollbar().y);
            assert!(y <= step * 18., "transcript, start {start:?} step {step}: {y}");
        }
    }
}

/// The other way round: a sideways pan that starts with a pixel of up or down pans the dock, and the list stays.
#[gpui::test]
fn a_sideways_pan_that_starts_downwards_is_the_docks(cx: &mut TestAppContext) {
    for start in [[(0., -1.)], [(-1., -2.)]] {
        for step in [-2., -5., -15.] {
            let (dock, rows) = (ScrollHandle::new(), ScrollHandle::new());
            let (d, l) = (dock.clone(), rows.clone());
            let (_, cx) = open(cx, move |_, _| {
                let rows = div().w(px(2000.)).h(px(300.)).flex_none().scroll_y("list").track_scroll(&l).child(div().h(px(9000.)));
                div().flex().size(px(300.)).scroll_xy("dock").track_scroll(&d).child(rows).into_any_element()
            });
            play(cx, &flick(&start, (step, 0.), 20));
            assert!(f32::from(dock.offset().x) <= step * 17., "start {start:?} step {step}: dock {:?} list {:?}", dock.offset(), rows.offset().y);
            assert!(rows.offset().y.abs() <= px(6.), "start {start:?} step {step}: list {:?}", rows.offset().y);
        }
    }
}

/// A flick at the end of the list keeps to the list, however its events are tilted: the dock does not wobble sideways.
#[gpui::test]
fn jitter_in_a_vertical_flick_never_moves_the_dock(cx: &mut TestAppContext) {
    for content in [9000., 100.] {
        let (dock, rows) = (ScrollHandle::new(), ScrollHandle::new());
        let (d, l) = (dock.clone(), rows.clone());
        let (_, cx) = open(cx, move |_, _| {
            let rows = div().w(px(600.)).h(px(300.)).flex_none().scroll_y("list").track_scroll(&l).child(div().h(px(content)));
            div().flex().size(px(300.)).scroll_xy("dock").track_scroll(&d).child(rows).into_any_element()
        });
        let tilted: Vec<(f32, f32)> = (0..60).map(|i| [(0., -6.), (-1., -9.), (-2., -1.), (0., -12.), (3., -2.), (-1., 0.)][i % 6]).collect();
        play(cx, &tilted);
        assert_eq!(dock.offset(), gpui::point(px(0.), px(0.)), "content {content}: list {:?}", rows.offset().y);
    }
}

/// A deliberate turn in the middle of a gesture is followed at once, by the dock and back by the list.
#[gpui::test]
fn a_turn_in_the_middle_of_a_gesture_hands_it_over(cx: &mut TestAppContext) {
    let (dock, rows) = (ScrollHandle::new(), ScrollHandle::new());
    let (d, l) = (dock.clone(), rows.clone());
    let (_, cx) = open(cx, move |_, _| {
        let rows = div().w(px(2000.)).h(px(300.)).flex_none().scroll_y("list").track_scroll(&l).child(div().h(px(9000.)));
        div().flex().size(px(300.)).scroll_xy("dock").track_scroll(&d).child(rows).into_any_element()
    });
    let turns: Vec<(f32, f32)> = [(0., -10.), (-10., 0.), (0., -10.)].into_iter().flat_map(|step| [step; 10]).collect();
    play(cx, &turns);
    assert_eq!((rows.offset().y, dock.offset()), (px(-200.), point(px(-100.), px(0.))));
}

/// A handler that pans another container along (a ruler beside a canvas) is not a hand that slipped.
#[gpui::test]
fn what_a_handler_moves_elsewhere_is_left_alone(cx: &mut TestAppContext) {
    let ruler = ScrollHandle::new();
    let r = ruler.clone();
    let (_, cx) = open(cx, move |_, _| {
        let along = r.clone();
        let strip = div().flex().flex_none().h(px(50.)).scroll_x("ruler").track_scroll(&r).child(div().flex_none().w(px(900.)));
        let canvas = div().id("canvas").flex_1().on_scroll(move |_, _, _| along.set_offset(along.offset() - point(px(5.), px(0.))));
        div().flex().flex_col().size(px(300.)).child(strip).child(canvas).into_any_element()
    });
    play(cx, &flick(&[], (0., -10.), 4));
    assert_eq!(ruler.offset().x, px(-20.));
}
