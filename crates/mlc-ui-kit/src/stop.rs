//! A control of a long page that comes into view when the Tab key reaches it. GPUI scrolls nothing by itself when the
//! keyboard focus moves, so without this the focus would walk on below the fold. One around another would scroll twice.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, RenderOnce, ScrollHandle, SharedString, Styled as _, Window,
    canvas, div, px,
};

/// What stays visible above and below the control: about a row.
const MARGIN: f32 = 44.;

#[derive(IntoElement)]
pub struct Stop {
    /// Also its debug selector.
    key: SharedString,
    scroll: ScrollHandle,
    child: AnyElement,
}

impl Stop {
    /// `key` is also its debug selector; `scroll` is what the page scrolls with.
    pub fn new(key: impl Into<SharedString>, scroll: &ScrollHandle, child: impl IntoElement) -> Self {
        Self { key: key.into(), scroll: scroll.clone(), child: child.into_any_element() }
    }
}

impl RenderOnce for Stop {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = w.use_keyed_state(self.key.clone(), cx, |_, cx| (cx.focus_handle(), Rc::new(Cell::new(false))));
        let (focus, had) = state.read(cx).clone();
        let (key, scroll) = (self.key, self.scroll);
        let looked_at = focus.clone();
        let watch = canvas(
            move |bounds, w, cx| {
                let has = looked_at.contains_focused(w, cx);
                if !had.replace(has)
                    && has
                    && w.last_input_was_keyboard()
                    && let Some(by) = distance(bounds, scroll.bounds())
                {
                    w.defer(cx, move |w, _| {
                        let mut at = scroll.offset();
                        at.y = (at.y + by).clamp(-scroll.max_offset().y, px(0.));
                        scroll.set_offset(at);
                        w.refresh();
                    });
                }
            },
            |_, _, _, _| {},
        );
        div()
            .debug_selector(move || key.to_string())
            .relative()
            .flex_none()
            .track_focus(&focus)
            .child(self.child)
            .child(watch.absolute().inset_0())
    }
}

/// How far the content has to move for `item` to be in `view`. `None`: it is.
fn distance(item: Bounds<Pixels>, view: Bounds<Pixels>) -> Option<Pixels> {
    let (above, below) = (view.top() + px(MARGIN) - item.top(), item.bottom() - (view.bottom() - px(MARGIN)));
    if above > px(0.) {
        Some(above)
    } else if below > px(0.) {
        Some(-below)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn only_what_is_out_of_view_moves() {
        let at = |y: f32, h: f32| Bounds { origin: point(px(0.), px(y)), size: size(px(100.), px(h)) };
        let view = at(100., 500.);
        assert_eq!(distance(at(300., 30.), view), None);
        assert_eq!(distance(at(700., 30.), view), Some(px(-174.)));
        assert_eq!(distance(at(20., 30.), view), Some(px(124.)));
    }
}
