//! Corner styles for kit surfaces.
//!
//! GPUI quads only draw circular arcs (G1: the tangent is continuous but the curvature jumps where
//! the arc meets the edge, which the eye reads as a slight "pinch"). [`CornerStyle::Smooth`]
//! (G2, the default) eases the curve into the edge instead, the way iOS "squircles" do. GPUI has
//! no such primitive, so [`Surface`] paints a filled path, and falls back to the native rounded
//! quad for `Round` and `Square`.
//!
//! The curve is the one popularised by Figma's "corner smoothing": a circular arc flanked by two
//! cubic transitions, with smoothing [`SMOOTHING`] (0 is a plain arc, 1 the widest transition).
//! [`outline`] is pure geometry (testable without a window); [`Surface`] caches the built paths
//! per bounds so a frame with unchanged bounds allocates nothing. GPUI bins a path into tiles
//! (a big rectangle is nine tiles), so a full-pane surface costs about as much as a few quads.
//!
//! Limits, by design: clipping is still GPUI's rectangular content mask, so a child that paints
//! right into a corner (its own background, say) pokes out of the curve by a pixel or two. Keep
//! such children inset, or let them draw no background there. Only fill and a 1 px stroke are
//! supported; the stroke is the ring between the outline and the outline inset by its width, so
//! there is no seam between fill and stroke.
use std::collections::HashMap;

use gpui::{
    AnyElement, App, Bounds, Corners, Element, ElementId, GlobalElementId, Global, Hsla, InspectorElementId, IntoElement,
    LayoutId, Path, PathBuilder, Pixels, Point, Styled, Window, BoxShadow, hsla, point, px, size, transparent_black,
};
pub use mlc_ui_theme::CornerStyle;
use mlc_ui_theme::ActiveTheme;

/// Corner smoothing of the G2 curve (Figma's usual 60 %).
pub const SMOOTHING: f32 = 0.6;
/// Stroke width of [`Surface::stroke`], in logical pixels (matches `border_1`).
pub const STROKE: f32 = 1.;

type P = (f32, f32);

/// One piece of an outline, in the surface's own coordinates (origin at its top left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seg {
    Move(P),
    Line(P),
    /// Control point, end point.
    Quad(P, P),
    Close,
}

/// The closed outline of a `width` x `height` rectangle with G2 corners of `radius`.
///
/// `radius` is limited to half the shorter side, and the smoothing is reduced so the transition
/// still fits (at the limit the corner is a plain circular arc). Starts at the top edge and runs
/// clockwise. Empty for non-finite or non-positive sizes. All points lie inside the rectangle.
pub fn outline(width: f32, height: f32, radius: f32, smoothing: f32) -> Vec<Seg> {
    if !(width.is_finite() && height.is_finite() && radius.is_finite() && smoothing.is_finite()) || width <= 0. || height <= 0. {
        return Vec::new();
    }
    let budget = width.min(height) / 2.;
    let r = radius.clamp(0., budget);
    if r < 0.05 {
        return vec![
            Seg::Move((0., 0.)),
            Seg::Line((width, 0.)),
            Seg::Line((width, height)),
            Seg::Line((0., height)),
            Seg::Close,
        ];
    }
    // The transition spans (1 + s) * r along each edge and must fit in half the side.
    let s = smoothing.clamp(0., 1.).min((budget / r - 1.).max(0.));
    let k = Corner::new(r, s);
    let (w, h, p) = (width, height, k.p);
    let mut out = Vec::with_capacity(64);
    out.push(Seg::Move((p, 0.)));
    out.push(Seg::Line((w - p, 0.)));
    // Each corner is drawn in a canonical frame (running east along the top edge into the top right
    // corner) and mapped: origin, direction of travel, direction into the shape.
    k.emit(&mut out, (w - p, 0.), (1., 0.), (0., 1.));
    out.push(Seg::Line((w, h - p)));
    k.emit(&mut out, (w, h - p), (0., 1.), (-1., 0.));
    out.push(Seg::Line((p, h)));
    k.emit(&mut out, (p, h), (-1., 0.), (0., -1.));
    out.push(Seg::Line((0., p)));
    k.emit(&mut out, (0., p), (0., -1.), (1., 0.));
    out.push(Seg::Close);
    // The quadratic fits of the cubics can overshoot an edge by a few thousandths of a pixel; pin
    // every point into the rectangle so no pixel is ever painted outside the surface.
    let pin = |q: P| (q.0.clamp(0., w), q.1.clamp(0., h));
    for seg in &mut out {
        *seg = match *seg {
            Seg::Move(q) => Seg::Move(pin(q)),
            Seg::Line(q) => Seg::Line(pin(q)),
            Seg::Quad(c, q) => Seg::Quad(pin(c), pin(q)),
            Seg::Close => Seg::Close,
        };
    }
    out
}

/// Parameters of one corner (see Figma's corner smoothing write-up).
struct Corner {
    r: f32,
    /// Extent of the whole transition along each edge.
    p: f32,
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    /// Offset (both axes) across the circular part.
    arc: f32,
    /// Heading of the circular part's start, from the edge direction.
    beta: f32,
    /// Angle the circular part sweeps.
    theta: f32,
}

impl Corner {
    fn new(r: f32, s: f32) -> Self {
        let beta = std::f32::consts::FRAC_PI_4 * s;
        let theta = std::f32::consts::FRAC_PI_2 - 2. * beta;
        let p = (1. + s) * r;
        let arc = (theta / 2.).sin() * r * std::f32::consts::SQRT_2;
        let c = r * (beta / 2.).tan() * beta.cos();
        let d = c * beta.tan();
        let b = (p - arc - c - d) / 3.;
        Corner { r, p, a: 2. * b, b, c, d, arc, beta, theta }
    }

    /// Append the corner starting at `origin`, heading `x`, turning toward `y`; ends at
    /// `origin + p * x + p * y`.
    fn emit(&self, out: &mut Vec<Seg>, origin: P, x: P, y: P) {
        let map = |q: P| (origin.0 + q.0 * x.0 + q.1 * y.0, origin.1 + q.0 * x.1 + q.1 * y.1);
        let (a, b, c, d) = (self.a, self.b, self.c, self.d);
        let p1 = (a + b + c, d);
        cubic(out, map((0., 0.)), map((a, 0.)), map((a + b, 0.)), map(p1));
        // The circular part, centred to the right of the heading `beta`.
        let (sb, cb) = self.beta.sin_cos();
        let center = (p1.0 - self.r * sb, p1.1 + self.r * cb);
        let start = self.beta - std::f32::consts::FRAC_PI_2;
        let pieces = (self.theta / 0.5).ceil().max(1.) as usize;
        let step = self.theta / pieces as f32;
        let on = |phi: f32| (center.0 + self.r * phi.cos(), center.1 + self.r * phi.sin());
        let ctrl_r = self.r / (step / 2.).cos();
        for i in 0..pieces {
            let a0 = start + step * i as f32;
            let end = if i + 1 == pieces { (p1.0 + self.arc, p1.1 + self.arc) } else { on(a0 + step) };
            let mid = a0 + step / 2.;
            let ctrl = (center.0 + ctrl_r * mid.cos(), center.1 + ctrl_r * mid.sin());
            push_quad(out, map(ctrl), map(end));
        }
        let p2 = (p1.0 + self.arc, p1.1 + self.arc);
        cubic(out, map(p2), map((p2.0 + d, p2.1 + c)), map((p2.0 + d, p2.1 + b + c)), map((self.p, self.p)));
    }
}

fn push_quad(out: &mut Vec<Seg>, ctrl: P, to: P) {
    out.push(Seg::Quad(ctrl, to));
}

/// A cubic as a chain of quadratics (the path rasteriser takes quadratics). Six pieces keep the
/// deviation far below a hundredth of a pixel for these gentle curves.
fn cubic(out: &mut Vec<Seg>, p0: P, c1: P, c2: P, p3: P) {
    const N: usize = 6;
    let at = |t: f32| {
        let u = 1. - t;
        let f = |a: f32, b: f32, c: f32, d: f32| u * u * u * a + 3. * u * u * t * b + 3. * u * t * t * c + t * t * t * d;
        (f(p0.0, c1.0, c2.0, p3.0), f(p0.1, c1.1, c2.1, p3.1))
    };
    let slope = |t: f32| {
        let u = 1. - t;
        let f = |a: f32, b: f32, c: f32, d: f32| 3. * (u * u * (b - a) + 2. * u * t * (c - b) + t * t * (d - c));
        (f(p0.0, c1.0, c2.0, p3.0), f(p0.1, c1.1, c2.1, p3.1))
    };
    for i in 0..N {
        let (t0, t1) = (i as f32 / N as f32, (i + 1) as f32 / N as f32);
        let dt = (t1 - t0) / 3.;
        let (q0, q3) = (at(t0), at(t1));
        let (s0, s1) = (slope(t0), slope(t1));
        let (q1, q2) = ((q0.0 + s0.0 * dt, q0.1 + s0.1 * dt), (q3.0 - s1.0 * dt, q3.1 - s1.1 * dt));
        // The quadratic that best matches a cubic piece.
        let ctrl = ((3. * (q1.0 + q2.0) - q0.0 - q3.0) / 4., (3. * (q1.1 + q2.1) - q0.1 - q3.1) / 4.);
        if q0 != q3 {
            push_quad(out, ctrl, q3);
        }
    }
}

/// Both paths of a surface: the fill, and (for strokes) the ring between outline and inset outline.
struct Shapes {
    fill: Option<Path>,
    ring: Option<Path>,
}

fn add(builder: &mut PathBuilder, segs: &[Seg], at: Point<Pixels>) {
    let pt = |q: P| point(at.x + px(q.0), at.y + px(q.1));
    for seg in segs {
        match *seg {
            Seg::Move(q) => builder.move_to(pt(q)),
            Seg::Line(q) => builder.line_to(pt(q)),
            Seg::Quad(c, q) => builder.curve_to(pt(q), pt(c)),
            Seg::Close => builder.close(),
        }
    }
}

fn build(bounds: Bounds<Pixels>, radius: f32, stroke: bool) -> Shapes {
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let outer = outline(w, h, radius, SMOOTHING);
    if outer.is_empty() {
        return Shapes { fill: None, ring: None };
    }
    let mut fill = PathBuilder::fill();
    add(&mut fill, &outer, bounds.origin);
    let ring = stroke.then(|| {
        // Even-odd: the inner contour punches a hole, leaving exactly the border ring.
        let mut ring = PathBuilder::fill();
        add(&mut ring, &outer, bounds.origin);
        let inner = outline(w - 2. * STROKE, h - 2. * STROKE, (radius - STROKE).max(0.), SMOOTHING);
        add(&mut ring, &inner, bounds.origin + point(px(STROKE), px(STROKE)));
        ring.build().ok()
    });
    Shapes { fill: fill.build().ok(), ring: ring.flatten() }
}

/// Built paths per snapped bounds. Cleared when it grows past [`CACHE_LIMIT`] (a resize drag
/// produces a new key every frame).
#[derive(Default)]
struct PathCache(HashMap<[i32; 7], std::rc::Rc<Shapes>>);
impl Global for PathCache {}
const CACHE_LIMIT: usize = 512;

fn key(bounds: Bounds<Pixels>, radius: f32, stroke: bool) -> [i32; 7] {
    let q = |v: f32| (v * 64.).round() as i32;
    [
        q(f32::from(bounds.origin.x)),
        q(f32::from(bounds.origin.y)),
        q(f32::from(bounds.size.width)),
        q(f32::from(bounds.size.height)),
        q(radius),
        stroke as i32,
        q(SMOOTHING),
    ]
}

/// Round bounds to whole device pixels so edges stay crisp, like GPUI's own quads.
fn snap(bounds: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
    let s = |v: Pixels| px((f32::from(v) * scale).round() / scale);
    let (x0, y0) = (s(bounds.origin.x), s(bounds.origin.y));
    let (x1, y1) = (s(bounds.origin.x + bounds.size.width), s(bounds.origin.y + bounds.size.height));
    Bounds { origin: point(x0, y0), size: size(x1 - x0, y1 - y0) }
}

/// The `shadow_lg` GPUI offers on a `Div`, for [`Surface::shadow`].
pub fn shadow_lg() -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(10.), hsla(0., 0., 0., 0.1)).blur_radius(px(15.)).spread_radius(px(-3.)),
        BoxShadow::new(px(0.), px(4.), hsla(0., 0., 0., 0.1)).blur_radius(px(6.)).spread_radius(px(-4.)),
    ]
}

/// Wrap a laid-out `div` (size, padding, children; no background, border radius or shadow of its
/// own) in the person's corner style.
pub fn surface<E: Styled + IntoElement + 'static>(div: E) -> Surface<E> {
    Surface { div: Some(div), child: None, fill: None, stroke: None, shadows: Vec::new(), radius: px(0.), smooth: false, forced: None }
}

/// A rectangle with the active [`CornerStyle`]; see the module docs. Layout is the wrapped div's.
pub struct Surface<E> {
    div: Option<E>,
    child: Option<AnyElement>,
    fill: Option<Hsla>,
    stroke: Option<Hsla>,
    shadows: Vec<BoxShadow>,
    radius: Pixels,
    smooth: bool,
    forced: Option<CornerStyle>,
}

impl<E> Surface<E> {
    pub fn fill(mut self, color: impl Into<Hsla>) -> Self {
        self.fill = Some(color.into());
        self
    }

    /// A [`STROKE`] wide border. It takes layout space like `border_1`, in every corner style.
    pub fn stroke(mut self, color: impl Into<Hsla>) -> Self {
        self.stroke = Some(color.into());
        self
    }

    pub fn shadow(mut self, shadows: Vec<BoxShadow>) -> Self {
        self.shadows = shadows;
        self
    }

    /// Draw in `style` whatever the person chose (the previews in Settings).
    pub fn style(mut self, style: CornerStyle) -> Self {
        self.forced = Some(style);
        self
    }

    /// A radius token (for example `t.metrics.radius_lg`); the active style resolves it.
    pub fn radius(mut self, token: Pixels) -> Self {
        self.radius = token;
        self
    }
}

impl<E: Styled + IntoElement + 'static> Element for Surface<E> {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let style = self.forced.unwrap_or(cx.theme().corner);
        self.radius = style.radius(self.radius);
        self.smooth = style == CornerStyle::Smooth && self.radius >= px(0.5);
        let mut div = self.div.take().expect("a surface is laid out once").rounded(self.radius);
        if self.stroke.is_some() {
            // The border takes the same layout space whatever the style.
            div = div.border_1().border_color(if self.smooth { transparent_black() } else { self.stroke.unwrap_or_default() });
        }
        if !self.smooth {
            if let Some(fill) = self.fill {
                div = div.bg(fill);
            }
            if !self.shadows.is_empty() {
                div.style().box_shadow = Some(std::mem::take(&mut self.shadows));
            }
        }
        let mut child = div.into_any_element();
        let id = child.request_layout(window, cx);
        self.child = Some(child);
        (id, ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) {
        if let Some(child) = &mut self.child {
            child.prepaint(window, cx);
        }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App) {
        if self.smooth {
            let b = snap(bounds, window.scale_factor());
            let radius = f32::from(self.radius);
            if !self.shadows.is_empty() {
                window.paint_drop_shadows(b, Corners::all(self.radius), &self.shadows);
            }
            let k = key(b, radius, self.stroke.is_some());
            let cache = cx.default_global::<PathCache>();
            if cache.0.len() > CACHE_LIMIT {
                cache.0.clear();
            }
            let shapes = cache.0.entry(k).or_insert_with(|| std::rc::Rc::new(build(b, radius, self.stroke.is_some()))).clone();
            if let (Some(color), Some(path)) = (self.fill, &shapes.fill) {
                window.paint_path(path.clone(), color);
            }
            if let (Some(color), Some(path)) = (self.stroke, &shapes.ring) {
                window.paint_path(path.clone(), color);
            }
        }
        if let Some(child) = &mut self.child {
            child.paint(window, cx);
        }
    }
}
