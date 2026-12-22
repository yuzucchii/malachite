//! What is behind a popup: [`frost`] only dims it, [`backdrop`] also takes it out of reach, down to an edge if there is one.
use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, Context, IntoElement, Modifiers, MouseButton, Render, ScrollDelta, ScrollEvent, TestAppContext, Window, div, point, prelude::*, px, size,
};
use mlc_ui_theme::{backdrop, frost};

struct Page {
    /// Presses and turns of the wheel that the page got.
    heard: Rc<Cell<(usize, usize)>>,
    layer: fn() -> AnyElement,
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (pressed, scrolled) = (self.heard.clone(), self.heard.clone());
        div()
            .size_full()
            .child(
                div()
                    .id("page")
                    .size_full()
                    .on_mouse_down(MouseButton::Left, move |_, _, _| pressed.set((pressed.get().0 + 1, pressed.get().1)))
                    .on_scroll(move |_, _, _| scrolled.set((scrolled.get().0, scrolled.get().1 + 1))),
            )
            .child(div().absolute().top(px(40.)).left(px(40.)).child((self.layer)()))
    }
}

/// What the page behind `layer` hears of a press and the wheel at the top (y 50) and at the bottom (y 350) of a window.
fn heard(cx: &mut TestAppContext, layer: fn() -> AnyElement) -> [(usize, usize); 2] {
    cx.update(mlc_ui_theme::init);
    let heard = Rc::new(Cell::new((0, 0)));
    let page = heard.clone();
    let (_, cx) = cx.add_window_view(move |_, _| Page { heard: page, layer });
    cx.simulate_resize(size(px(400.), px(400.)));
    cx.run_until_parked();
    [50., 350.].map(|y| {
        heard.set((0, 0));
        let position = point(px(10.), px(y));
        cx.simulate_click(position, Modifiers::none());
        cx.simulate_event(ScrollEvent { position, delta: ScrollDelta::Pixels(point(px(0.), px(-10.))), ..Default::default() });
        heard.get()
    })
}

#[gpui::test]
fn a_backdrop_takes_the_window_behind_a_popup_out_of_reach(cx: &mut TestAppContext) {
    assert_eq!(heard(cx, || frost(7, None)), [(1, 1), (1, 1)], "the dim alone is only paint");
    assert_eq!(heard(cx, || backdrop(7, None)), [(0, 0), (0, 0)]);
    assert_eq!(heard(cx, || backdrop(7, Some(px(200.)))), [(0, 0), (1, 1)], "what stays sharp stays in use");
}
