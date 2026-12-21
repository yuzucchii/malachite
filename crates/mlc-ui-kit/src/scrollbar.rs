//! The scrollbar is painted in the uniform list's own prepaint pass. Its position
//! always follows the current offset, without a second frame or a polling task.
use gpui::{
    AnyElement, App, Bounds, DragMoveEvent, Empty, EntityId, MouseButton, Pixels, Point, ScrollHandle, UniformListDecoration,
    UniformListScrollHandle, Window, div, point, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;
use std::cell::Cell;
use std::ops::Range;

/// The last panel inset of a uniform list is reserved for the scrollbar.
/// Use the widget's entity ID to isolate drags between panes.
pub struct ListScrollbar {
    owner: EntityId,
    scroll: ScrollHandle,
}

// Identify the originating widget so dragging in one pane never scrolls another.
struct ThumbDrag {
    owner: EntityId,
    grab: Cell<Pixels>,
}

#[derive(Clone, Copy)]
struct Thumb {
    top: Pixels,
    height: Pixels,
    travel: Pixels,
    max: Pixels,
}

impl Thumb {
    fn new(view: Pixels, content: Pixels, scrolled: Pixels) -> Option<Self> {
        // At fractional DPI, row rounding can create a subpixel overflow.
        if content <= view + px(1.) || view <= px(2.) {
            return None;
        }
        let max = content - view;
        let height = (view * (view / content)).max(px(32.)).min(view * 0.8);
        let travel = view - height;
        let top = travel * (scrolled / max).clamp(0., 1.);
        Some(Self {
            top,
            height,
            travel,
            max,
        })
    }

    fn offset(self, top: Pixels) -> Pixels {
        -self.max * (top / self.travel).clamp(0., 1.)
    }
}

impl ListScrollbar {
    pub fn new(owner: EntityId, list: &UniformListScrollHandle) -> Self {
        Self {
            owner,
            scroll: list.0.borrow().base_handle.clone(),
        }
    }
}

impl UniformListDecoration for ListScrollbar {
    fn compute(
        &self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        offset: Point<Pixels>,
        row_height: Pixels,
        count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let view = bounds.size.height;
        let Some(thumb) = Thumb::new(view, row_height * count as f32, -offset.y) else {
            return Empty.into_any_element();
        };
        let owner = self.owner;
        // Re-render only the view that draws the list (not the whole window: a
        // window refresh would bypass every cached view).
        let list_view = window.current_view();
        let click = self.scroll.clone();
        let drag = self.scroll.clone();
        let colors = &cx.theme().colors;
        let hover = colors.text_muted;
        let top = bounds.top() - offset.y;
        // Decorations are positioned in content coordinates. Cancel that offset
        // for the track and leave the list underneath to handle wheel events.
        div()
            .size_full()
            .child(
                div()
                    .id("nav-scrollbar")
                    .absolute()
                    .top(-offset.y)
                    .right_0()
                    .h(view)
                    .w(px(crate::panel::INSET))
                    .group("nav-scrollbar")
                    .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                        let y = event.position.y - top;
                        if y < thumb.top || y > thumb.top + thumb.height {
                            click.set_offset(point(px(0.), thumb.offset(y - thumb.height / 2.)));
                            cx.notify(list_view);
                        }
                    })
                    .on_drag(
                        ThumbDrag {
                            owner,
                            grab: Cell::default(),
                        },
                        move |start, cursor, _, cx| {
                            start.grab.set((cursor.y - thumb.top).clamp(px(0.), thumb.height));
                            cx.new(|_| Empty)
                        },
                    )
                    .on_drag_move(move |event: &DragMoveEvent<ThumbDrag>, _, cx| {
                        let start = event.drag(cx);
                        if start.owner == owner {
                            let y = event.event.position.y - event.bounds.top() - start.grab.get();
                            drag.set_offset(point(px(0.), thumb.offset(y)));
                            cx.notify(list_view);
                        }
                    })
                    .child(
                        div()
                            .absolute()
                            .top(thumb.top)
                            .right(px(4.))
                            .w(px(5.))
                            .h(thumb.height)
                            .rounded_full()
                            .bg(colors.scrollbar)
                            .group_hover("nav-scrollbar", move |s| s.bg(hover).w(px(7.))),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proportional_thumb_round_trips_the_full_scroll_range() {
        assert!(Thumb::new(px(300.), px(300.), px(0.)).is_none());
        assert!(Thumb::new(px(54.), px(54.4), px(0.)).is_none());
        assert!(Thumb::new(px(0.), px(500.), px(0.)).is_none());
        let half = Thumb::new(px(500.), px(1000.), px(250.)).unwrap();
        assert_eq!(half.height, px(250.));
        assert_eq!(half.top, px(125.));
        assert_eq!(half.offset(half.top), px(-250.));
    }

    #[test]
    fn tiny_thumb_remains_grabbable_and_clamps_drag_outside_the_rail() {
        let end = Thumb::new(px(400.), px(40000.), px(50000.)).unwrap();
        assert_eq!(end.height, px(32.));
        assert_eq!(end.top, px(368.));
        assert_eq!(end.offset(px(-12.)), px(0.));
        assert_eq!(end.offset(px(600.)), px(-39600.));
    }
}

/// The scrollbar decorates a list that takes part in scroll arbitration (`guard_scroll`): it works through the guard, and
/// the wheel is still the list's.
#[cfg(test)]
mod scroll_tests {
    use gpui::{Modifiers, TestAppContext, UniformListScrollHandle, div, point, prelude::*, px, uniform_list};

    use super::ListScrollbar;
    use crate::UniformListScrollExt;
    use crate::test_scene::{open, wheel};

    #[gpui::test]
    fn the_scrollbar_of_a_uniform_list_works_through_the_guard(cx: &mut TestAppContext) {
        let ul = UniformListScrollHandle::new();
        let u = ul.clone();
        let (_, cx) = open(cx, move |window, _| {
            let list = uniform_list("ul", 30, |range, _, _| range.map(|i| div().h(px(40.)).child(format!("row {i}"))).collect::<Vec<_>>())
                .guard_scroll(&u)
                .h(px(200.))
                .w_full()
                .with_decoration(ListScrollbar::new(window.current_view(), &u));
            div().size(px(300.)).child(list).into_any_element()
        });
        let list_y = || f32::from(ul.0.borrow().base_handle.offset().y);
        // The track sits at the right edge; a click there jumps the list (it never touches the wheel path).
        cx.simulate_click(point(px(295.), px(60.)), Modifiers::none());
        assert!(list_y() < 0. && list_y() > -1000., "the scrollbar track still takes mouse input: {}", list_y());
        // And the wheel still arbitrates on the same list.
        let before = list_y();
        cx.simulate_event(wheel(10., 100., -30.));
        assert_eq!(list_y(), before - 30.);
    }
}
