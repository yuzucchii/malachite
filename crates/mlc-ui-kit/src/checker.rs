//! A checkerboard behind images, so transparency shows (the gallery's viewer and tiles; chat previews may use it too).
//!
//! * [`Backdrop`]: what an image is drawn over: the checkerboard, black or white. `B` in the gallery cycles them.
//! * [`Checkerboard`]: fills its parent (`absolute`, full size) with light and darker grey squares, painted as quads
//!   clipped to its bounds. Squares grow when the area is huge, so one paint never needs more than
//!   [`MAX_CHECKER_CELLS`] quads.

use gpui::{App, Bounds, Hsla, IntoElement, Pixels, RenderOnce, Window, canvas, div, fill, hsla, point, prelude::*, px, size};

/// Side of a square (logical px) unless the area is huge.
pub const CHECKER_CELL: f32 = 10.;
/// Most darker squares painted at once.
pub const MAX_CHECKER_CELLS: usize = 12_000;

/// The light squares (and the base fill).
pub const CHECKER_LIGHT: Hsla = Hsla { h: 0., s: 0., l: 0.92, a: 1. };
/// The darker squares.
pub const CHECKER_DARK: Hsla = Hsla { h: 0., s: 0., l: 0.74, a: 1. };

/// What an image is drawn over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backdrop {
    /// Grey squares: transparent parts show as a pattern.
    #[default]
    Checker,
    Black,
    White,
}

impl Backdrop {
    pub const ALL: [Backdrop; 3] = [Backdrop::Checker, Backdrop::Black, Backdrop::White];

    /// Short word for a button.
    pub fn label(self) -> &'static str {
        match self {
            Backdrop::Checker => "Checker",
            Backdrop::Black => "Black",
            Backdrop::White => "White",
        }
    }

    /// Stable id (saved state, debug selectors).
    pub fn as_str(self) -> &'static str {
        match self {
            Backdrop::Checker => "checker",
            Backdrop::Black => "black",
            Backdrop::White => "white",
        }
    }

    pub fn parse(s: &str) -> Option<Backdrop> { Backdrop::ALL.into_iter().find(|b| b.as_str() == s) }

    /// The one after this (wraps).
    pub fn next(self) -> Backdrop {
        match self {
            Backdrop::Checker => Backdrop::Black,
            Backdrop::Black => Backdrop::White,
            Backdrop::White => Backdrop::Checker,
        }
    }

    /// The element that draws this backdrop over its whole parent (absolute, full size).
    pub fn element(self) -> gpui::AnyElement {
        match self {
            Backdrop::Checker => Checkerboard::new().into_any_element(),
            Backdrop::Black => div().absolute().top_0().left_0().size_full().bg(hsla(0., 0., 0., 1.)).into_any_element(),
            Backdrop::White => div().absolute().top_0().left_0().size_full().bg(hsla(0., 0., 1., 1.)).into_any_element(),
        }
    }
}

/// Side of the squares for an area of `w` x `h`: [`CHECKER_CELL`], or larger so at most [`MAX_CHECKER_CELLS`] darker
/// squares are needed.
pub fn checker_cell_for(w: f32, h: f32, cell: f32) -> f32 {
    let cell = cell.max(1.);
    let (w, h) = (w.max(0.), h.max(0.));
    let dark = |c: f32| ((w / c).ceil() * (h / c).ceil() / 2.).ceil();
    let mut c = cell;
    while dark(c) > MAX_CHECKER_CELLS as f32 {
        c *= 1.5;
    }
    c
}

/// The darker squares of a checkerboard over `bounds` with squares of `cell`, clipped to `bounds`. The square at the
/// top-left corner is light.
pub fn checker_cells(bounds: Bounds<Pixels>, cell: f32) -> Vec<Bounds<Pixels>> {
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if w <= 0. || h <= 0. {
        return Vec::new();
    }
    let cell = checker_cell_for(w, h, cell);
    let (cols, rows) = ((w / cell).ceil() as usize, (h / cell).ceil() as usize);
    let mut out = Vec::with_capacity(cols * rows / 2 + 1);
    for r in 0..rows {
        let y = r as f32 * cell;
        let ch = cell.min(h - y);
        for col in ((r + 1) % 2..cols).step_by(2) {
            let x = col as f32 * cell;
            let cw = cell.min(w - x);
            out.push(Bounds::new(point(bounds.origin.x + px(x), bounds.origin.y + px(y)), size(px(cw), px(ch))));
        }
    }
    out
}

/// A checkerboard filling its parent (absolute, full size; the parent should be `relative`).
#[derive(IntoElement)]
pub struct Checkerboard {
    cell: f32,
    light: Hsla,
    dark: Hsla,
}

impl Default for Checkerboard {
    fn default() -> Self { Self::new() }
}

impl Checkerboard {
    pub fn new() -> Self { Self { cell: CHECKER_CELL, light: CHECKER_LIGHT, dark: CHECKER_DARK } }

    /// Side of the squares (logical px).
    pub fn cell(mut self, cell: f32) -> Self {
        self.cell = cell;
        self
    }

    pub fn colors(mut self, light: Hsla, dark: Hsla) -> Self {
        self.light = light;
        self.dark = dark;
        self
    }
}

impl RenderOnce for Checkerboard {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Checkerboard { cell, light, dark } = self;
        div().absolute().top_0().left_0().size_full().overflow_hidden().bg(light).child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                        for b in checker_cells(bounds, cell) {
                            window.paint_quad(fill(b, dark));
                        }
                    });
                },
            )
            .size_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squares_alternate_and_stay_inside() {
        let b = Bounds::new(point(px(5.), px(7.)), size(px(25.), px(20.)));
        let cells = checker_cells(b, 10.);
        // 3 columns x 2 rows, light at the top-left: row 0 has column 1, row 1 has columns 0 and 2.
        let at: Vec<(f32, f32, f32, f32)> = cells
            .iter()
            .map(|c| (f32::from(c.origin.x), f32::from(c.origin.y), f32::from(c.size.width), f32::from(c.size.height)))
            .collect();
        assert_eq!(at, vec![(15., 7., 10., 10.), (5., 17., 10., 10.), (25., 17., 5., 10.)]);
        for c in &cells {
            assert!(c.origin.x >= b.origin.x && c.origin.y >= b.origin.y);
            assert!(c.origin.x + c.size.width <= b.origin.x + b.size.width);
            assert!(c.origin.y + c.size.height <= b.origin.y + b.size.height);
        }
    }

    #[test]
    fn huge_areas_use_bigger_squares() {
        assert_eq!(checker_cell_for(200., 200., 10.), 10.);
        let c = checker_cell_for(8000., 8000., 10.);
        assert!(c > 10.);
        let b = Bounds::new(point(px(0.), px(0.)), size(px(8000.), px(8000.)));
        assert!(checker_cells(b, 10.).len() <= MAX_CHECKER_CELLS);
        assert!(checker_cells(Bounds::new(point(px(0.), px(0.)), size(px(0.), px(9.))), 10.).is_empty());
    }

    #[test]
    fn backdrops_cycle_and_parse() {
        let mut b = Backdrop::default();
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(b);
            assert_eq!(Backdrop::parse(b.as_str()), Some(b));
            b = b.next();
        }
        assert_eq!(b, Backdrop::Checker);
        assert_eq!(seen, Backdrop::ALL);
        assert_eq!(Backdrop::parse("plaid"), None);
    }
}
