//! [`SegmentBar`]: one whole split into coloured parts, thin gaps between them, what is left as a light end with its
//! number in it (the bar of System Settings → Storage).
//!
//! The parts are the bar's own outline cut into strips ([`strip`]), so the outer corners follow the person's corner style
//! however thin the first part is. (GPUI clips to rectangles only, and rounds a quad at most by half its width.) A part
//! that would be too thin to see gets [`MIN`]; the larger ones give the space. The parts fill the size the bar is given,
//! in the same frame.

use gpui::{App, Bounds, ElementId, Hsla, PathBuilder, Pixels, Role, SharedString, TextRun, Window, canvas, div, point, prelude::*, px};
use mlc_ui_theme::{ActiveTheme, CornerStyle};

use crate::corner::{SMOOTHING, Seg, outline};
use crate::layout::responsive;
use crate::tooltip::Tooltip;

/// Between two parts.
const GAP: f32 = 2.;
/// The thinnest a part is drawn.
const MIN: f32 = 3.;
/// Left and right of the number in the free end.
const PAD: f32 = 12.;

/// One coloured part.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub label: SharedString,
    pub value: u64,
    pub color: Hsla,
    /// Its value in words, for the tooltip.
    pub text: SharedString,
}

/// `SegmentBar::new("disk", 994_610_000_000, parts).rest("146.2 GB").h(px(40.))`: `rest` is what the parts leave of `total`.
#[derive(IntoElement)]
pub struct SegmentBar {
    id: ElementId,
    label: SharedString,
    total: u64,
    parts: Vec<Part>,
    rest: SharedString,
    height: Pixels,
}

impl SegmentBar {
    /// Parts of 0 are not drawn.
    pub fn new(id: impl Into<ElementId>, total: u64, parts: Vec<Part>) -> Self {
        let parts = parts.into_iter().filter(|p| p.value > 0).collect();
        Self { id: id.into(), label: SharedString::default(), total, parts, rest: SharedString::default(), height: px(40.) }
    }
    /// What it shows, in words (accessibility).
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = label.into();
        self
    }
    /// The number in the free end. It is left out where it does not fit ([`SegmentBar::rest_fits`]).
    pub fn rest(mut self, text: impl Into<SharedString>) -> Self {
        self.rest = text.into();
        self
    }
    pub fn h(mut self, height: Pixels) -> Self {
        self.height = height;
        self
    }

    fn spans(&self, width: f32) -> Vec<(f32, f32)> {
        let mut values: Vec<u64> = self.parts.iter().map(|p| p.value).collect();
        values.push(self.total.saturating_sub(values.iter().sum()));
        spans(&values, width)
    }

    /// Whether the free end of a bar of this width has room for its number: a legend says it otherwise.
    pub fn rest_fits(&self, width: Pixels, window: &Window, cx: &App) -> bool {
        let Some(&(left, right)) = self.spans(f32::from(width)).last() else { return false };
        let t = cx.theme();
        let run = TextRun { len: self.rest.len(), font: t.ui_font(), color: t.colors.text, background_color: None, underline: None, strikethrough: None };
        let text = window.text_system().shape_line(self.rest.clone(), t.metrics.text_sm, &[run], None).width;
        right - left >= f32::from(text) + 2. * PAD
    }
}

/// Where each value stands on a bar of `width`: proportional, [`GAP`] apart, none thinner than [`MIN`] (or than an equal
/// share, where even that is too much). A value of 0 takes nothing.
fn spans(values: &[u64], width: f32) -> Vec<(f32, f32)> {
    let shown = values.iter().filter(|v| **v > 0).count();
    if shown == 0 || width <= 0. {
        return vec![(0., 0.); values.len()];
    }
    let gap = GAP.min(width / (4 * shown) as f32);
    let room = width - gap * (shown - 1) as f32;
    let min = MIN.min(room / shown as f32);
    // Who is too thin takes `min` out of the room; that may make another one too thin.
    let mut thin = vec![false; values.len()];
    let (mut left, mut sum) = (room, values.iter().map(|v| *v as f64).sum::<f64>());
    while let Some(i) = (0..values.len()).find(|&i| values[i] > 0 && !thin[i] && (values[i] as f64 / sum) * f64::from(left) < f64::from(min)) {
        thin[i] = true;
        left -= min;
        sum -= values[i] as f64;
    }
    let mut at = 0.;
    values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            if v == 0 {
                return (at, at);
            }
            let w = if thin[i] { min } else { (v as f64 / sum) as f32 * left };
            let span = (at, at + w);
            at += w + gap;
            span
        })
        .collect()
}

/// The part of a convex outline between the verticals `from` and `to`.
fn strip(outline: &[(f32, f32)], from: f32, to: f32) -> Vec<(f32, f32)> {
    let cut = |points: &[(f32, f32)], x: f32, keep: fn(f32, f32) -> bool| {
        let mut out = Vec::with_capacity(points.len() + 2);
        for (i, &p) in points.iter().enumerate() {
            let q = points[(i + 1) % points.len()];
            if keep(p.0, x) {
                out.push(p);
            }
            if keep(p.0, x) != keep(q.0, x) {
                out.push((x, p.1 + (q.1 - p.1) * (x - p.0) / (q.0 - p.0)));
            }
        }
        out
    };
    cut(&cut(outline, from, |p, x| p >= x), to, |p, x| p <= x)
}

/// The outline as points.
fn points(segs: &[Seg]) -> Vec<(f32, f32)> {
    let mut out: Vec<(f32, f32)> = Vec::new();
    for seg in segs {
        match *seg {
            Seg::Move(p) | Seg::Line(p) => out.push(p),
            Seg::Quad(c, p) => {
                let from = out.last().copied().unwrap_or(p);
                for t in [0.5, 1.] {
                    let u = 1. - t;
                    let on = |a: f32, b: f32, c: f32| u * u * a + 2. * u * t * b + t * t * c;
                    out.push((on(from.0, c.0, p.0), on(from.1, c.1, p.1)));
                }
            }
            Seg::Close => {}
        }
    }
    out
}

impl RenderOnce for SegmentBar {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let radius = f32::from(t.metrics.radius_sm);
        let smoothing = if t.corner == CornerStyle::Smooth { SMOOTHING } else { 0. };
        let (free, ink, text_size) = (t.colors.text.opacity(0.08), t.colors.text_muted, t.metrics.text_sm);
        let height = self.height;
        div().id(self.id.clone()).role(Role::Image).aria_label(self.label.clone()).flex_none().w_full().h(height).child(responsive(move |size, window, cx| {
            let fits = self.rest_fits(size.width, window, cx);
            let spans = self.spans(f32::from(size.width));
            let colors: Vec<Hsla> = self.parts.iter().map(|p| p.color).chain([free]).collect();
            let drawn = spans.clone();
            let paint = move |bounds: Bounds<Pixels>, (), window: &mut Window, _: &mut App| {
                let scale = window.scale_factor();
                let snap = |v: f32| (v * scale).round() / scale;
                let whole = points(&outline(f32::from(bounds.size.width), f32::from(bounds.size.height), radius, smoothing));
                for ((from, to), color) in drawn.into_iter().zip(colors) {
                    let mut path = PathBuilder::fill();
                    let shape: Vec<_> = strip(&whole, snap(from), snap(to)).into_iter().map(|(x, y)| bounds.origin + point(px(x), px(y))).collect();
                    if to > from && shape.len() > 2 {
                        path.add_polygon(&shape, true);
                        if let Ok(path) = path.build() {
                            window.paint_path(path, color);
                        }
                    }
                }
            };
            let free_end = spans.last().copied().unwrap_or_default();
            div()
                .relative()
                .size_full()
                .child(canvas(|_, _, _| (), paint).absolute().size_full())
                .children(self.parts.iter().zip(&spans).enumerate().map(|(i, (p, (from, to)))| {
                    div()
                        .id(("part", i))
                        .debug_selector({
                            let label = p.label.clone();
                            move || format!("segment:{label}")
                        })
                        .absolute()
                        .top_0()
                        .left(px(*from))
                        .w(px(to - from))
                        .h_full()
                        .tooltip(Tooltip::with_meta(p.label.clone(), p.text.clone()))
                }))
                .when(fits, |d| {
                    d.child(
                        div()
                            .debug_selector(|| "segment:rest".into())
                            .absolute()
                            .top_0()
                            .left(px(free_end.0))
                            .w(px(free_end.1 - free_end.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_end()
                            .px(px(PAD))
                            .whitespace_nowrap()
                            .text_size(text_size)
                            .text_color(ink)
                            .child(self.rest.clone()),
                    )
                })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widths(s: &[(f32, f32)]) -> Vec<f32> { s.iter().map(|(a, b)| b - a).collect() }

    #[test]
    fn parts_are_proportional_and_fill_the_bar() {
        let s = spans(&[50, 0, 25, 25], 104.);
        assert_eq!(widths(&s), [50., 0., 25., 25.]);
        assert_eq!((s[0].0, s[2].0, s[3].1), (0., 52., 104.));
    }

    #[test]
    fn a_tiny_part_can_be_seen_and_the_large_ones_pay_for_it() {
        // A real folder on a real disk: most kinds are far below a pixel.
        let values = [25_470, 40, 9, 310, 1_600, 3_560, 1_130, 420, 2_090, 60, 813_000, 146_000];
        for width in [900., 420., 60., 7.] {
            let s = spans(&values, width);
            let min = widths(&s).into_iter().fold(f32::MAX, f32::min);
            assert!(min >= MIN.min(width / 40.), "{width}: {s:?}");
            assert!((s.last().unwrap().1 - width).abs() < 0.01, "{width}: {s:?}");
            assert!(s.windows(2).all(|w| w[1].0 > w[0].1), "{width}: gaps between all: {s:?}");
            assert!(widths(&s)[10] >= widths(&s)[11] && widths(&s)[11] >= widths(&s)[0] - 0.01, "{width}: {s:?}");
        }
        assert_eq!(widths(&spans(&[0, 0], 100.)), [0., 0.]);
    }

    #[test]
    fn a_strip_keeps_the_corner_it_cuts_through() {
        let whole = points(&outline(200., 40., 9., 0.));
        let first = strip(&whole, 0., 3.);
        let top = first.iter().map(|p| p.1).fold(f32::MAX, f32::min);
        // At 3 px the arc of radius 9 has come up to 9 - sqrt(9² - 6²).
        assert!((top - (9. - 45f32.sqrt())).abs() < 0.1, "{top}");
        assert!(first.iter().all(|p| (0. ..=3.).contains(&p.0)));
        let middle = strip(&whole, 50., 60.);
        assert_eq!(middle.len(), 4, "a plain rectangle: {middle:?}");
    }
}
