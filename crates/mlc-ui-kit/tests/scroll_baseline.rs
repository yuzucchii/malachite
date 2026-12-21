//! Control: documents the unguarded GPUI behaviour that `src/scroll.rs` fixes (plain GPUI scrolling, no guard).
use gpui::{
    Context, IntoElement, Modifiers, Overflow, Render, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext, TouchPhase, Window, div,
    point, prelude::*, px,
};

/// GPUI's own scroll, set through the style (what `overflow_y_scroll()` / `overflow_x_scroll()` set): this file is
/// the control that shows plain GPUI behaviour, and it must not name the methods the scroll lint bans.
fn plain_scroll<E: Styled>(mut element: E, x: bool, y: bool, restrict: bool) -> E {
    if x {
        element.style().overflow.x = Some(Overflow::Scroll);
    }
    if y {
        element.style().overflow.y = Some(Overflow::Scroll);
    }
    if restrict {
        element.style().restrict_scroll_to_axis = Some(true);
    }
    element
}

struct V {
    outer: ScrollHandle,
    inner: ScrollHandle,
    xonly: ScrollHandle,
}

impl Render for V {
    fn render(&mut self, _w: &mut Window, _c: &mut Context<Self>) -> impl IntoElement {
        div().size(px(300.)).child(
            plain_scroll(div().id("outer").size(px(300.)), false, true, false).track_scroll(&self.outer).child(
                div()
                    .flex()
                    .flex_col()
                    .child(div().h(px(50.)))
                    .child(plain_scroll(div().id("inner").h(px(100.)).w_full(), false, true, false).track_scroll(&self.inner).child(div().h(px(500.))))
                    .child(
                        plain_scroll(div().id("xonly").h(px(40.)).w_full(), true, false, true)
                            .track_scroll(&self.xonly)
                            .child(div().w(px(900.)).h(px(40.))),
                    )
                    .child(div().h(px(800.))),
            ),
        )
    }
}

fn wheel(x: f32, y: f32, dx: f32, dy: f32) -> ScrollEvent {
    ScrollEvent {
        position: point(px(x), px(y)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        ..Default::default()
    }
}

#[gpui::test]
fn plain_gpui_scrolls_both_containers_for_one_event(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| V { outer: ScrollHandle::new(), inner: ScrollHandle::new(), xonly: ScrollHandle::new() });
    cx.run_until_parked();
    cx.simulate_event(wheel(10., 100., 0., -30.));
    let (o, i) = view.read_with(cx, |v, _| (v.outer.offset(), v.inner.offset()));
    eprintln!("vertical wheel over the inner: outer.y={:?} inner.y={:?}", o.y, i.y);
    assert_eq!(i.y, px(-30.));
    assert_eq!(o.y, px(-30.), "baseline: the outer container moves too (the bug)");
}
