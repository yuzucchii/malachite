//! A tiny retained-nothing 2-D pen over gpui's paint API: local coordinates (origin bottom-left of the
//! object, y UP, like the object stands on a shelf), a uniform scale and a rotation about the origin.
//! Upright (angle 0) it emits GPU quads (cheap, rounded corners, borders); tilted it emits fill paths
//! with the same gradients and an SVG sprite matrix for the text. No allocation except for tilted paths.

use gpui::{
    Background, BorderStyle, BoxShadow, Bounds, Corners, Edges, Hsla, PathBuilder, Pixels, Point, Radians, RenderImage, ScaledPixels,
    SharedString, TransformationMatrix, Window, App, fill, linear_color_stop, linear_gradient, point, px, quad, size,
};

/// A fill the pen can rotate with the object: solid, or a two-stop linear gradient (angle in degrees,
/// 0 = towards the top, clockwise, as in CSS; gpui has no radial or multi-stop gradient: stack quads).
#[derive(Clone, Copy)]
pub enum Paint {
    Solid(Hsla),
    Grad(f32, Hsla, Hsla),
}
impl From<Hsla> for Paint {
    fn from(c: Hsla) -> Self {
        Paint::Solid(c)
    }
}
impl Paint {
    pub fn bg(self, rot_deg: f32) -> Background {
        match self {
            Paint::Solid(c) => c.into(),
            Paint::Grad(a, from, to) => lg(a + rot_deg, from, to),
        }
    }
}
pub fn lg(angle: f32, from: Hsla, to: Hsla) -> Background {
    linear_gradient(angle, linear_color_stop(from, 0.0), linear_color_stop(to, 1.0))
}
pub fn grad(angle: f32, from: Hsla, to: Hsla) -> Paint {
    Paint::Grad(angle, from, to)
}

use std::sync::Arc;

pub struct Pen<'a> {
    pub win: &'a mut Window,
    pub cx: &'a App,
    /// Window position of the local origin.
    pub origin: Point<Pixels>,
    pub angle: f32, // radians, clockwise on screen
    pub scale: f32,
    sin: f32,
    cos: f32,
}

impl<'a> Pen<'a> {
    pub fn new(win: &'a mut Window, cx: &'a App, origin: Point<Pixels>, angle: f32, scale: f32) -> Self {
        Pen { win, cx, origin, angle, scale, sin: angle.sin(), cos: angle.cos() }
    }

    /// A pen whose rotation pivots on the local point `(px_, py_)` that sits at window point `pivot`
    /// (a book leaning on its neighbour pivots on its bottom corner).
    pub fn pivoted(win: &'a mut Window, cx: &'a App, pivot: Point<Pixels>, local: (f32, f32), angle: f32, scale: f32) -> Self {
        let (s, c) = angle.sin_cos();
        let (sx, sy) = (local.0 * scale, -local.1 * scale);
        let origin = point(pivot.x - px(sx * c - sy * s), pivot.y - px(sx * s + sy * c));
        Pen { win, cx, origin, angle, scale, sin: s, cos: c }
    }

    pub fn upright(&self) -> bool {
        self.angle.abs() < 1e-4
    }

    /// Local (x right, y up) to window coordinates.
    pub fn to_win(&self, x: f32, y: f32) -> Point<Pixels> {
        let (sx, sy) = (x * self.scale, -y * self.scale);
        point(self.origin.x + px(sx * self.cos - sy * self.sin), self.origin.y + px(sx * self.sin + sy * self.cos))
    }

    fn rect_bounds(&self, x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        let tl = self.to_win(x, y + h);
        Bounds { origin: tl, size: size(px(w * self.scale), px(h * self.scale)) }
    }

    /// Gradient angles are given for the upright object; rotate them with it.
    fn rot_bg(&self, bg: Paint) -> Background {
        bg.bg(self.angle.to_degrees())
    }

    /// Filled rectangle (rounded when upright; a chamfer-free polygon when tilted).
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, bg: impl Into<Paint>, radius: f32) {
        let bg = bg.into();
        if self.upright() {
            let q = fill(self.rect_bounds(x, y, w, h), bg.bg(0.0)).corner_radii(Corners::all(px(radius * self.scale)));
            self.win.paint_quad(q);
        } else {
            let pts = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
            self.poly(&pts, bg);
        }
    }

    /// Rectangle with a border (upright quads draw it natively; tilted draws fill then 4 edge strokes).
    pub fn rect_border(&mut self, x: f32, y: f32, w: f32, h: f32, bg: impl Into<Paint>, radius: f32, bw: f32, bc: Hsla) {
        let bg = bg.into();
        if self.upright() {
            let q = quad(
                self.rect_bounds(x, y, w, h),
                Corners::all(px(radius * self.scale)),
                bg.bg(0.0),
                Edges::all(px(bw * self.scale)),
                bc,
                BorderStyle::Solid,
            );
            self.win.paint_quad(q);
        } else {
            self.rect(x, y, w, h, bg, radius);
            let pts = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
            self.stroke(&pts, true, bw, bc);
        }
    }

    pub fn circle(&mut self, cx_: f32, cy: f32, r: f32, bg: impl Into<Paint>) {
        let bg = bg.into();
        if self.upright() {
            let q = fill(self.rect_bounds(cx_ - r, cy - r, r * 2.0, r * 2.0), bg.bg(0.0)).corner_radii(Corners::all(px(r * self.scale)));
            self.win.paint_quad(q);
        } else {
            let pts: Vec<(f32, f32)> = (0..20).map(|i| {
                let a = i as f32 / 20.0 * std::f32::consts::TAU;
                (cx_ + r * a.cos(), cy + r * a.sin())
            }).collect();
            self.poly(&pts, bg);
        }
    }

    pub fn ring(&mut self, cx_: f32, cy: f32, r: f32, bw: f32, c: Hsla) {
        let q = quad(
            self.rect_bounds(cx_ - r, cy - r, r * 2.0, r * 2.0),
            Corners::all(px(r * self.scale)),
            Hsla::transparent_black(),
            Edges::all(px(bw * self.scale)),
            c,
            BorderStyle::Solid,
        );
        if self.upright() {
            self.win.paint_quad(q);
        } else {
            let pts: Vec<(f32, f32)> = (0..20).map(|i| {
                let a = i as f32 / 20.0 * std::f32::consts::TAU;
                (cx_ + r * a.cos(), cy + r * a.sin())
            }).collect();
            self.stroke(&pts, true, bw, c);
        }
    }

    pub fn poly(&mut self, pts: &[(f32, f32)], bg: impl Into<Paint>) {
        let bg = self.rot_bg(bg.into());
        let mut b = PathBuilder::fill();
        let w: Vec<Point<Pixels>> = pts.iter().map(|&(x, y)| self.to_win(x, y)).collect();
        b.add_polygon(&w, true);
        if let Ok(p) = b.build() {
            self.win.paint_path(p, bg);
        }
    }

    /// Polygon whose edges are curves through `pts` (quadratic smoothing), for ribbons and wax.
    pub fn smooth_poly(&mut self, pts: &[(f32, f32)], bg: impl Into<Paint>) {
        let bg = self.rot_bg(bg.into());
        let n = pts.len();
        let mut b = PathBuilder::fill();
        let mid = |a: (f32, f32), c: (f32, f32)| ((a.0 + c.0) * 0.5, (a.1 + c.1) * 0.5);
        let start = mid(pts[n - 1], pts[0]);
        b.move_to(self.to_win(start.0, start.1));
        for i in 0..n {
            let m = mid(pts[i], pts[(i + 1) % n]);
            b.curve_to(self.to_win(m.0, m.1), self.to_win(pts[i].0, pts[i].1));
        }
        b.close();
        if let Ok(p) = b.build() {
            self.win.paint_path(p, bg);
        }
    }

    pub fn stroke(&mut self, pts: &[(f32, f32)], closed: bool, width: f32, c: Hsla) {
        let mut b = PathBuilder::stroke(px(width * self.scale));
        let w: Vec<Point<Pixels>> = pts.iter().map(|&(x, y)| self.to_win(x, y)).collect();
        b.add_polygon(&w, closed);
        if let Ok(p) = b.build() {
            self.win.paint_path(p, c);
        }
    }

    /// Quadratic curve stroke from a to b with control point c.
    pub fn curve(&mut self, a: (f32, f32), ctrl: (f32, f32), bpt: (f32, f32), width: f32, c: Hsla) {
        let mut b = PathBuilder::stroke(px(width * self.scale));
        b.move_to(self.to_win(a.0, a.1));
        b.curve_to(self.to_win(bpt.0, bpt.1), self.to_win(ctrl.0, ctrl.1));
        if let Ok(p) = b.build() {
            self.win.paint_path(p, c);
        }
    }

    /// Soft drop shadow of an (unrotated approximation of an) object rect.
    pub fn shadow(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, dx: f32, dy: f32, blur: f32, spread: f32, c: Hsla) {
        let b = self.rect_bounds(x, y, w, h);
        let s = BoxShadow::new(px(dx * self.scale), px(-dy * self.scale), c).blur_radius(px(blur * self.scale)).spread_radius(px(spread * self.scale));
        self.win.paint_drop_shadows(b, Corners::all(px(radius * self.scale)), &[s]);
    }

    /// Inset shadow inside a rect (carved/recessed look).
    pub fn inset_shadow(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, dx: f32, dy: f32, blur: f32, spread: f32, c: Hsla) {
        let b = self.rect_bounds(x, y, w, h);
        let s = BoxShadow::new(px(dx * self.scale), px(-dy * self.scale), c).blur_radius(px(blur * self.scale)).spread_radius(px(spread * self.scale)).inset();
        self.win.paint_inset_shadows(b, Corners::all(px(radius * self.scale)), &[s]);
    }

    /// Overlay texture tiled over a rect (upright only: tilted objects are small and the flat tone reads
    /// fine). `phase` shifts which part of the tile is sampled so neighbours differ. One `paint_image`
    /// per tile; the textures are 128..512 px so a surface costs 1 to 6 calls.
    pub fn texture(&mut self, x: f32, y: f32, w: f32, h: f32, img: &Arc<RenderImage>, tw: f32, th: f32, phase: (f32, f32), radius: f32) {
        if !self.upright() {
            return;
        }
        let b = self.rect_bounds(x, y, w, h);
        let (tws, ths) = (tw * self.scale, th * self.scale);
        let ph = (phase.0.rem_euclid(tw) * self.scale, phase.1.rem_euclid(th) * self.scale);
        let (bx, by, bw, bh) = (f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height));
        let nx = ((bw + ph.0) / tws).ceil().max(1.0) as i32;
        let ny = ((bh + ph.1) / ths).ceil().max(1.0) as i32;
        let single = nx == 1 && ny == 1;
        let corners = if single { Corners::all(px(radius * self.scale)) } else { Corners::default() };
        for iy in 0..ny {
            for ix in 0..nx {
                let o = point(px(bx - ph.0 + ix as f32 * tws), px(by - ph.1 + iy as f32 * ths));
                let ib = Bounds { origin: o, size: size(px(tws), px(ths)) };
                let _ = self.win.paint_image(b, ib, corners, img.clone(), 0, false);
            }
        }
    }

    /// Monochrome SVG (text, emblems) filling the local rect, rotated with the pen about its origin.
    /// `path` is the atlas key; `data` is the document (kept alive by the caller, never copied here).
    pub fn svg(&mut self, x: f32, y: f32, w: f32, h: f32, path: &SharedString, data: &[u8], color: Hsla) {
        let sf = self.win.scale_factor();
        // Unrotated bounds, then a matrix that rotates the sprite about the pen origin (device pixels).
        let tl = point(self.origin.x + px(x * self.scale), self.origin.y - px((y + h) * self.scale));
        let b = Bounds { origin: tl, size: size(px(w * self.scale), px(h * self.scale)) };
        let m = if self.upright() {
            TransformationMatrix::unit()
        } else {
            let o = point(ScaledPixels(f32::from(self.origin.x) * sf), ScaledPixels(f32::from(self.origin.y) * sf));
            TransformationMatrix::unit().translate(o).rotate(Radians(self.angle)).translate(point(ScaledPixels(-o.x.0), ScaledPixels(-o.y.0)))
        };
        let _ = self.win.paint_svg(b, path.clone(), Some(data), m, color, self.cx);
    }
}
