//! The scrollbar a container paints over its own right edge: a thumb that follows the offset in the same frame, and that
//! can be dragged. Used through [`ScrollArea::scrollbar`](crate::ScrollArea::scrollbar) and, for a `gpui::list`,
//! [`list_scrollbar`].

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Bounds, Canvas, DispatchPhase, Hitbox, HitboxBehavior, Hsla, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, ScrollHandle, Styled, Window, canvas, fill, point, px, size,
};

/// Width of the strip at the right edge that takes the pointer.
pub const RAIL: f32 = 12.;
const THUMB: f32 = 6.;
const THUMB_HOVER: f32 = 8.;
const EDGE: f32 = 3.;
const SHORTEST: f32 = 32.;

/// Where in the thumb it was taken; `None` while nobody drags it. Kept across frames by whoever owns the scroller.
pub type ThumbDrag = Rc<Cell<Option<Pixels>>>;

#[derive(Clone)]
pub(crate) enum Scroller {
    Area(ScrollHandle),
    List(ListState),
}

impl Scroller {
    /// The viewport, how far it can scroll, and how far it has.
    fn read(&self) -> (Bounds<Pixels>, Pixels, Pixels) {
        match self {
            Self::Area(h) => (h.bounds(), h.max_offset().y, -h.offset().y),
            Self::List(l) => (l.viewport_bounds(), l.max_offset_for_scrollbar().y, -l.scroll_px_offset_for_scrollbar().y),
        }
    }

    fn scroll_to(&self, y: Pixels) {
        match self {
            Self::Area(h) => h.set_offset(point(h.offset().x, -y)),
            Self::List(l) => l.set_offset_from_scrollbar(point(px(0.), -y)),
        }
    }

    fn dragging(&self, on: bool) {
        if let Self::List(l) = self {
            if on { l.scrollbar_drag_started() } else { l.scrollbar_drag_ended() }
        }
    }
}

/// Where the thumb is, from the top of the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Thumb {
    top: Pixels,
    height: Pixels,
    travel: Pixels,
    max: Pixels,
}

impl Thumb {
    /// `None` when everything fits (a subpixel of rounding does not count) or there is no room for a thumb.
    fn new(view: Pixels, max: Pixels, scrolled: Pixels) -> Option<Self> {
        if max <= px(1.) || view <= px(SHORTEST + 8.) {
            return None;
        }
        let height = (view * (view / (view + max))).max(px(SHORTEST));
        let travel = view - height;
        Some(Self { top: travel * (scrolled / max).clamp(0., 1.), height, travel, max })
    }

    /// The scroll position that puts the thumb's top at `top`.
    fn scrolled(self, top: Pixels) -> Pixels { self.max * (top / self.travel).clamp(0., 1.) }
}

pub(crate) struct Bar {
    pub scroller: Scroller,
    pub color: Hsla,
    pub drag: ThumbDrag,
}

impl Bar {
    /// After the scroller was laid out: its bounds and offset are this frame's.
    /// The rail ends at `right`: the scroller's own edge, or further out in its parent's padding.
    pub fn prepaint(&self, right: Option<Pixels>, window: &mut Window) -> Option<Hitbox> {
        let (view, max, scrolled) = self.scroller.read();
        Thumb::new(view.size.height, max, scrolled)?;
        let rail = Bounds::new(point(right.unwrap_or(view.right()) - px(RAIL), view.top()), size(px(RAIL), view.size.height));
        // The wheel still reaches the scroller under the rail.
        Some(window.insert_hitbox(rail, HitboxBehavior::BlockMouseExceptScroll))
    }

    /// After the scroller was painted, so that the thumb is over its content.
    pub fn paint(&self, hitbox: &Hitbox, window: &mut Window) {
        let (view, max, scrolled) = self.scroller.read();
        let Some(thumb) = Thumb::new(view.size.height, max, scrolled) else { return };
        let hovered = hitbox.is_hovered(window) || self.drag.get().is_some();
        let width = px(if hovered { THUMB_HOVER } else { THUMB });
        let color = if hovered { self.color.opacity(1.8) } else { self.color };
        let origin = point(hitbox.bounds.right() - px(EDGE) - width, view.top() + thumb.top + px(EDGE));
        window.paint_quad(fill(Bounds::new(origin, size(width, thumb.height - px(2. * EDGE))), color).corner_radii(width / 2.));

        let owner = window.current_view();
        let (scroller, drag, over) = (self.scroller.clone(), self.drag.clone(), hitbox.clone());
        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left || !over.is_hovered(window) {
                return;
            }
            let (view, max, scrolled) = scroller.read();
            let Some(thumb) = Thumb::new(view.size.height, max, scrolled) else { return };
            let y = ev.position.y - view.top();
            // A press beside the thumb brings its middle to the pointer, and the drag goes on from there.
            let grab = if y >= thumb.top && y <= thumb.top + thumb.height { y - thumb.top } else { thumb.height / 2. };
            scroller.dragging(true);
            scroller.scroll_to(thumb.scrolled(y - grab));
            drag.set(Some(grab));
            cx.stop_propagation();
            cx.notify(owner);
        });
        let (scroller, drag, over) = (self.scroller.clone(), self.drag.clone(), hitbox.clone());
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            match drag.get() {
                Some(_) if ev.pressed_button != Some(MouseButton::Left) => {
                    // Let go outside the window.
                    scroller.dragging(false);
                    drag.set(None);
                    cx.notify(owner);
                }
                Some(grab) => {
                    let (view, max, scrolled) = scroller.read();
                    if let Some(thumb) = Thumb::new(view.size.height, max, scrolled) {
                        scroller.scroll_to(thumb.scrolled(ev.position.y - view.top() - grab));
                    }
                    cx.stop_propagation();
                    cx.notify(owner);
                }
                None if over.is_hovered(window) != hovered => cx.notify(owner),
                None => {}
            }
        });
        let (scroller, drag) = (self.scroller.clone(), self.drag.clone());
        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture && drag.take().is_some() {
                scroller.dragging(false);
                cx.stop_propagation();
                cx.notify(owner);
            }
        });
    }
}

/// The scrollbar of a `gpui::list`: a child of the list's (relative) parent, after the list. `drag` lives in the view.
pub fn list_scrollbar(list: &ListState, color: impl Into<Hsla>, drag: &ThumbDrag) -> Canvas<Option<Hitbox>> {
    let bar = Rc::new(Bar { scroller: Scroller::List(list.clone()), color: color.into(), drag: drag.clone() });
    let paint = bar.clone();
    canvas(
        move |bounds, window, _| bar.prepaint(Some(bounds.right()), window),
        move |_, hitbox, window, _| {
            if let Some(hitbox) = hitbox {
                paint.paint(&hitbox, window)
            }
        },
    )
    .absolute()
    .size_full()
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, div, prelude::*, white};

    use super::*;
    use crate::ScrollExt;
    use crate::scene::open;

    #[test]
    fn the_thumb_covers_the_whole_way_and_no_more() {
        assert_eq!(Thumb::new(px(300.), px(0.4), px(0.)), None);
        assert_eq!(Thumb::new(px(30.), px(500.), px(0.)), None);
        let end = Thumb::new(px(300.), px(900.), px(900.)).unwrap();
        assert_eq!((end.height, end.top), (px(75.), px(225.)));
        assert_eq!(end.scrolled(end.top), px(900.));
        assert_eq!(end.scrolled(px(-50.)), px(0.));
        assert_eq!(Thumb::new(px(100.), px(90_000.), px(0.)).unwrap().height, px(SHORTEST));
    }

    #[gpui::test]
    fn the_thumb_is_dragged_and_a_press_on_the_rail_jumps(cx: &mut TestAppContext) {
        let handle = ScrollHandle::new();
        let clicks = Rc::new(Cell::new(0));
        let (h, n) = (handle.clone(), clicks.clone());
        let (_, cx) = open(cx, move |_, _| {
            let n = n.clone();
            let content = div().id("content").h(px(900.)).on_click(move |_, _, _| n.set(n.get() + 1));
            div().size(px(300.)).scroll_y("page").track_scroll(&h).scrollbar(white()).child(content).into_any_element()
        });
        // The thumb is 100 px high and travels 200 for 600 of content.
        cx.simulate_mouse_down(point(px(294.), px(20.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(px(200.), px(120.)), MouseButton::Left, Modifiers::default());
        assert_eq!(handle.offset().y, px(-300.));
        cx.simulate_mouse_up(point(px(200.), px(120.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(px(200.), px(10.)), None, Modifiers::default());
        assert_eq!(handle.offset().y, px(-300.), "let go");
        cx.simulate_click(point(px(294.), px(290.)), Modifiers::default());
        assert_eq!(handle.offset().y, px(-600.));
        assert_eq!(clicks.get(), 0, "what is under the rail is not clicked");
        cx.simulate_click(point(px(100.), px(100.)), Modifiers::default());
        assert_eq!(clicks.get(), 1);
    }
}
