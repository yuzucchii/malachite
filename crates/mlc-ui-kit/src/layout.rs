//! Layout constructors every view shares, and the one sanctioned way to switch a layout by size.
//!
//! * [`row`], [`column()`] and [`section`] are the flex boxes that views used to define privately (seven copies, one of
//!   them without `min_w_0`, which is how a long label pushes a row wider than its panel). Every one of them can
//!   shrink below its content: a flex child's minimum size is its content unless it is told otherwise, and that is
//!   the usual cause of a panel that overflows when the window gets narrower.
//! * [`responsive`] hands a view the size it was really given **in the frame it is drawn in**. Use it whenever the
//!   layout depends on the available width or height (a wide and a narrow arrangement, a number of columns, how
//!   many rows fit). The usual alternative, measuring in one frame (a `canvas` writing an `Rc<Cell<f32>>`) and
//!   reading the number in the next, is always one frame late: after a window resize the previous arrangement
//!   is drawn once at the new size, and parts of it overlap or poke out for that frame.

use gpui::{App, ContainerQuery, Div, IntoElement, Pixels, Size, Window, container_query, div, prelude::*};

/// A horizontal flex row with vertically centred items, which can shrink below its content.
pub fn row() -> Div {
    div().flex().items_center().min_w_0()
}

/// A vertical flex column which can shrink below its content in both directions.
pub fn column() -> Div {
    div().flex().flex_col().min_w_0().min_h_0()
}

/// A [`column()`] that clips whatever it holds: one section of a panel.
pub fn section() -> Div {
    column().overflow_hidden()
}

/// An element that fills the space it is given (`size_full`; restyle it with the `Styled` methods) and builds its
/// content from that size, in the same frame: `build` receives the size the layout gave the element.
///
/// This is the only sanctioned way to switch a layout by size (see the module docs for why). The content cannot
/// influence the size of the element, so give the element a size through its style or its parent.
///
/// ```
/// use gpui::{div, px, prelude::*};
/// use mlc_ui_kit::layout::responsive;
///
/// let _panel = responsive(|size, _window, _cx| {
///     if size.width < px(420.) { div().child("narrow") } else { div().child("wide") }
/// });
/// ```
pub fn responsive<E: IntoElement>(build: impl FnOnce(Size<Pixels>, &mut Window, &mut App) -> E + 'static) -> ContainerQuery {
    container_query(build)
}

#[cfg(test)]
mod tests {
    use gpui::{Context, IntoElement, Render, TestAppContext, Window, px, size};

    use super::*;

    /// A view that draws `narrow` or `wide` by the width it was given, and counts its draws.
    struct Adaptive;

    impl Render for Adaptive {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(responsive(|size, _, _| {
                div().size_full().debug_selector(move || if size.width < px(500.) { "narrow".into() } else { "wide".into() })
            }))
        }
    }

    /// The arrangement follows the size in the very frame that resizes the window: no frame is drawn with the
    /// arrangement of the previous size.
    #[gpui::test]
    fn a_responsive_view_follows_the_window_in_the_same_frame(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| Adaptive);
        cx.simulate_resize(size(px(800.), px(300.)));
        assert!(cx.debug_bounds("wide").is_some() && cx.debug_bounds("narrow").is_none());
        cx.simulate_resize(size(px(300.), px(300.)));
        assert!(cx.debug_bounds("narrow").is_some(), "the narrow arrangement is drawn at once");
        assert!(cx.debug_bounds("wide").is_none(), "and the wide one is gone");
        cx.simulate_resize(size(px(800.), px(300.)));
        assert!(cx.debug_bounds("wide").is_some() && cx.debug_bounds("narrow").is_none());
    }

    #[test]
    fn the_constructors_can_shrink_below_their_content() {
        // The style is what matters: `min_w_0` (and `min_h_0` for a column) on a flex box.
        let mut r = row();
        assert_eq!(gpui::Styled::style(&mut r).min_size.width, Some(px(0.).into()));
        let mut c = column();
        assert_eq!(gpui::Styled::style(&mut c).min_size.width, Some(px(0.).into()));
        assert_eq!(gpui::Styled::style(&mut c).min_size.height, Some(px(0.).into()));
        let mut s = section();
        assert_eq!(gpui::Styled::style(&mut s).overflow.x, Some(gpui::Overflow::Hidden));
        assert_eq!(gpui::Styled::style(&mut s).overflow.y, Some(gpui::Overflow::Hidden));
    }
}
