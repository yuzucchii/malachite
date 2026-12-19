//! Paints one book (a skill) standing on a shelf. Everything is built from gpui quads, gradients, shadows,
//! paths and monochrome SVG masks; textures are the cached overlays of `texture`.
//! Two passes: 0 = the body (so neighbours can overlap it), 1 = ornaments that overhang the neighbours
//! (ribbon tail, slip of paper, padlock, tag, chain, seal).

use super::look::{BookLook, Binding, EMBLEMS};
use super::model::{Risk, SkillState, SkillView};
use super::pen::{Pen, grad};
use super::texture::Textures;
use gpui::{App, Hsla, Pixels, Point, Window, hsla, point, px};

#[derive(Clone, Copy, Default)]
pub struct BookAnim {
    /// 0 = on the shelf, 1 = pulled half out (hover/focus), 1.6 = pulled fully out.
    pub pull: f32,
    /// Slide-in progress: 0 = outside the case, 1 = settled; overshoots on the bounce.
    pub enter: f32,
    pub focused: bool,
}

#[derive(Clone, Copy)]
pub struct Lighting {
    pub dark: bool,
    /// Theme accent, used only for the keyboard focus ring (the one non-physical cue, for accessibility).
    pub accent: Hsla,
}
impl Lighting {
    pub fn shadow(self) -> f32 {
        if self.dark { 0.62 } else { 0.40 }
    }
}

pub fn lit(c: Hsla, d: f32) -> Hsla {
    hsla(c.h, c.s, (c.l + d).clamp(0.0, 1.0), c.a)
}
pub fn alpha(c: Hsla, a: f32) -> Hsla {
    hsla(c.h, c.s, c.l, a)
}
pub fn black(a: f32) -> Hsla {
    hsla(0.0, 0.0, 0.0, a)
}
pub fn white(a: f32) -> Hsla {
    hsla(0.0, 0.0, 1.0, a)
}
pub const BRASS_HI: Hsla = Hsla { h: 0.125, s: 0.62, l: 0.72, a: 1.0 };
pub const BRASS_LO: Hsla = Hsla { h: 0.10, s: 0.62, l: 0.34, a: 1.0 };
pub const BRASS_DK: Hsla = Hsla { h: 0.09, s: 0.60, l: 0.20, a: 1.0 };
pub const STEEL: Hsla = Hsla { h: 0.60, s: 0.06, l: 0.78, a: 1.0 };
pub const PAPER: Hsla = Hsla { h: 0.115, s: 0.42, l: 0.88, a: 1.0 };
pub const MANILA: Hsla = Hsla { h: 0.115, s: 0.55, l: 0.72, a: 1.0 };

pub const BOOK_LEAN: f32 = 0.14; // radians, chained books

/// Bottom-left of the book's footprint on the shelf baseline, in window pixels.
pub fn paint_book(win: &mut Window, cx: &App, tex: &Textures, light: Lighting, look: &BookLook, sk: &SkillView, anim: BookAnim, base: Point<Pixels>, pass: u8) {
    let loaded = sk.state == SkillState::Loaded;
    let chained = sk.is_chained();
    let denied = sk.state == SkillState::Denied;
    let w = look.w;
    let h = look.h * if loaded { 0.955 } else { 1.0 };
    let pull = anim.pull;
    let lift = pull * 7.0;
    let scale = 1.0 + 0.022 * pull.min(1.6);
    let slide = (1.0 - anim.enter) * -70.0; // slides in from the left
    let base = point(base.x + px(slide), base.y);

    // Pivot: chained books lean right on their bottom-right corner, denied ones lean left on the bottom-left.
    let (angle, pivot_local) = if chained {
        (BOOK_LEAN, (w, 0.0))
    } else if denied {
        (-0.045, (0.0, 0.0))
    } else {
        (0.0, (0.0, 0.0))
    };
    let pivot_win = point(base.x + px(pivot_local.0), base.y - px(lift));

    if pass == 0 {
        // Recess for a pushed-in (loaded) book: it sits further back in the case.
        if loaded {
            let mut g = Pen::new(win, cx, base, 0.0, 1.0);
            g.rect(-1.0, 0.0, w + 2.0, look.h * 0.955 + 3.0, black(0.42), 1.0);
            g.rect(-1.0, look.h * 0.955 + 1.0, w + 2.0, 2.0, black(0.35), 0.0);
        } else {
            // Cast shadow: falls right and down (light top-left), tighter and darker the closer to the shelf.
            let mut g = Pen::new(win, cx, base, 0.0, 1.0);
            let k = light.shadow();
            g.shadow(1.5, 0.0, w, h * 0.985, 2.0, 3.2 + pull * 2.5, -(0.8 + pull * 2.5), 4.5 + pull * 6.0, 0.0, black(k * 0.85));
            g.shadow(0.5, 0.0, w, h * 0.5, 1.0, 0.8, -1.0, 1.6, 0.0, black(k * 0.7));
        }
    }

    let mut p = Pen::pivoted(win, cx, pivot_win, pivot_local, angle, scale);
    if pass == 0 && pull > 0.05 {
        // The head of the text block shows when a book is drawn towards you.
        let k = pull.min(1.6);
        p.rect(1.2, h - 0.5, w - 2.4, 2.6 * k, grad(180.0, lit(PAPER, -0.06), lit(PAPER, -0.20)), 0.8);
        p.rect(1.2, h + 0.4, w - 2.4, 0.8, black(0.25), 0.0);
    }
    if pass == 0 {
        paint_body(&mut p, tex, look, sk, anim, w, h);
    } else {
        paint_ornaments(&mut p, look, sk, anim, light.accent, w, h, pivot_win);
    }
}

fn paint_body(p: &mut Pen, tex: &Textures, look: &BookLook, sk: &SkillView, anim: BookAnim, w: f32, h: f32) {
    let base = look.base;
    let loaded = sk.state == SkillState::Loaded;
    let seed = look.seed;
    let ph = ((seed % 70) as f32, (seed / 70 % 6) as f32);
    // Body: a faint vertical gradient (top catches the light), then the cylinder shading of a rounded spine.
    p.rect(0.0, 0.0, w, h, grad(180.0, lit(base, 0.045), lit(base, -0.035)), 2.2);
    match look.binding {
        Binding::Leather => p.texture(0.0, 0.0, w, h, &tex.leather, 128.0, 128.0, ph, 2.2),
        Binding::Cloth => p.texture(0.0, 0.0, w, h, &tex.cloth, 128.0, 128.0, ph, 2.2),
        Binding::Paperback => p.texture(0.0, 0.0, w, h, &tex.fibre, 256.0, 256.0, ph, 2.2),
    }
    // Cylinder: shaded left rim, highlight at about 1/3, shaded right half.
    p.rect(0.0, 0.0, w * 0.34, h, grad(90.0, black(0.34), black(0.0)), 2.2);
    p.rect(w * 0.52, 0.0, w * 0.48, h, grad(90.0, black(0.0), black(0.48)), 2.2);
    p.rect(w * 0.12, 0.0, w * 0.26, h, grad(90.0, white(0.0), white(if look.binding == Binding::Leather { 0.24 } else { 0.15 })), 0.0);
    p.rect(w * 0.38, 0.0, w * 0.16, h, grad(90.0, white(if look.binding == Binding::Leather { 0.24 } else { 0.15 }), white(0.0)), 0.0);

    let gold = look.accent;
    let ink = hsla(0.08, 0.55, 0.12, 1.0);
    let foil = |p: &mut Pen, yc: f32, color: Hsla| {
        p.svg(0.0, yc - look.label_len * 0.5 - 0.5, w, look.label_len, &look.title.key, &look.title.data, black(0.55));
        p.svg(0.0, yc - look.label_len * 0.5, w, look.label_len, &look.title.key, &look.title.data, color);
    };
    match look.binding {
        Binding::Leather => {
            for (yy, hh) in [(0.165, 0.030), (0.225, 0.030), (0.835, 0.030), (0.895, 0.030)] {
                hub(p, w, yy * h, hh * h + 1.0, base);
            }
            // Label panel
            p.rect(2.5, 0.265 * h, w - 5.0, 0.55 * h, lit(base, -0.085), 0.8);
            p.rect_border(2.5, 0.265 * h, w - 5.0, 0.55 * h, hsla(0.0, 0.0, 0.0, 0.0), 0.8, 0.8, alpha(gold, 0.85));
            p.inset_shadow(2.5, 0.265 * h, w - 5.0, 0.55 * h, 0.8, 0.0, -1.0, 2.0, 0.0, black(0.5));
            foil(p, 0.54 * h, gold);
            // Head and tail bands, gold tooling
            p.rect(0.0, 0.0, w, 0.04 * h, grad(180.0, lit(base, -0.04), lit(base, -0.14)), 2.2);
            p.rect(0.0, h - 0.04 * h, w, 0.04 * h, grad(180.0, lit(base, 0.02), lit(base, -0.10)), 2.2);
            for yy in [0.935, 0.955] {
                p.rect(2.0, yy * h, w - 4.0, 0.9, alpha(gold, 0.8), 0.0);
            }
            if !loaded {
                emblem(p, look, w * 0.5, 0.095 * h, (w * 0.40).min(9.0), gold);
            }
        }
        Binding::Cloth => {
            let paper = PAPER;
            p.rect(0.0, 0.0, w, 0.05 * h, lit(base, -0.10), 2.2);
            p.rect(0.0, h - 0.05 * h, w, 0.05 * h, lit(base, -0.10), 2.2);
            p.rect(2.5, 0.30 * h, w - 5.0, 0.58 * h, paper, 0.8);
            p.texture(2.5, 0.30 * h, w - 5.0, 0.58 * h, &tex.fibre, 256.0, 256.0, ph, 0.8);
            p.rect_border(2.5, 0.30 * h, w - 5.0, 0.58 * h, hsla(0.0, 0.0, 0.0, 0.0), 0.8, 0.7, alpha(ink, 0.55));
            p.rect(2.5, 0.30 * h, 1.2, 0.58 * h, black(0.10), 0.0);
            p.svg(0.0, 0.59 * h - look.label_len * 0.5, w, look.label_len, &look.title.key, &look.title.data, ink);
            for yy in [0.255, 0.915, 0.94] {
                p.rect(2.0, yy * h, w - 4.0, 0.9, alpha(gold, 0.85), 0.0);
            }
            if !loaded {
                emblem(p, look, w * 0.5, 0.145 * h, (w * 0.40).min(9.5), gold);
            }
        }
        Binding::Paperback => {
            let band = hsla(0.115, 0.38, 0.84, 1.0);
            p.rect(0.0, 0.38 * h, w, 0.60 * h, band, 0.0);
            p.texture(0.0, 0.38 * h, w, 0.60 * h, &tex.fibre, 256.0, 256.0, ph, 0.0);
            p.rect(0.0, 0.38 * h, w, 0.9, black(0.20), 0.0);
            p.rect(0.0, 0.98 * h - 0.9, w, 0.9, black(0.20), 0.0);
            p.rect(w * 0.0, 0.38 * h, w * 0.30, 0.60 * h, grad(90.0, black(0.25), black(0.0)), 0.0);
            p.rect(w * 0.58, 0.38 * h, w * 0.42, 0.60 * h, grad(90.0, black(0.0), black(0.30)), 0.0);
            p.svg(0.0, 0.68 * h - look.label_len * 0.5, w, look.label_len, &look.title.key, &look.title.data, lit(base, -0.12));
            if !loaded {
                emblem(p, look, w * 0.5, 0.17 * h, (w * 0.44).min(10.5), hsla(0.11, 0.35, 0.86, 1.0));
            }
        }
    }

    // Light edges: 1px catch-light on the top-left, 1px dark on the bottom-right.
    p.rect(0.5, 0.5, 1.0, h - 1.0, white(0.14), 0.0);
    p.rect(1.0, h - 1.2, w - 2.0, 1.0, white(0.20), 0.0);
    p.rect(w - 1.2, 0.5, 1.2, h - 1.0, black(0.28), 0.0);
    p.rect(1.0, 0.0, w - 2.0, 1.0, black(0.35), 0.0);

    if sk.state == SkillState::Denied {
        // Dimmed, like a book nobody takes down any more.
        p.rect(0.0, 0.0, w, h, hsla(0.08, 0.1, 0.1, 0.30), 2.2);
    }
    if loaded {
        // Brass plate with a pin: the book is fastened for good.
        let ph_ = 17.0;
        let yc = 0.145 * h;
        let (x0, pw) = (2.2, w - 4.4);
        p.shadow(x0, yc - ph_ * 0.5, pw, ph_, 1.5, 0.8, -1.0, 2.0, 0.0, black(0.5));
        p.rect(x0, yc - ph_ * 0.5, pw, ph_, grad(155.0, BRASS_HI, BRASS_LO), 1.5);
        p.rect(x0, yc, pw, ph_ * 0.5, grad(180.0, white(0.16), white(0.0)), 1.5);
        p.rect_border(x0, yc - ph_ * 0.5, pw, ph_, hsla(0.0, 0.0, 0.0, 0.0), 1.5, 0.8, BRASS_DK);
        p.rect_border(x0 + 1.5, yc - ph_ * 0.5 + 1.5, pw - 3.0, ph_ - 3.0, hsla(0.0, 0.0, 0.0, 0.0), 0.8, 0.6, white(0.35));
        // pin
        p.circle(w * 0.5 + 1.0, yc - 1.0, 4.0, black(0.35));
        p.circle(w * 0.5, yc, 3.9, BRASS_DK);
        p.circle(w * 0.5, yc, 3.1, grad(135.0, lit(BRASS_HI, 0.08), BRASS_LO));
        p.circle(w * 0.5 - 0.9, yc + 1.0, 0.9, white(0.9));
        let _ = anim;
    }
}

fn hub(p: &mut Pen, w: f32, y: f32, hh: f32, base: Hsla) {
    p.rect(0.0, y - 1.0, w, 1.2, black(0.38), 0.0);
    p.rect(0.0, y, w, hh, grad(180.0, lit(base, 0.12), lit(base, -0.07)), 0.0);
    p.rect(0.0, y + hh - 0.9, w, 0.9, white(0.30), 0.0);
}

fn emblem(p: &mut Pen, look: &BookLook, cx_: f32, cy: f32, size: f32, color: Hsla) {
    let (key, svg) = EMBLEMS[look.emblem];
    let key = gpui::SharedString::from(key);
    // Debossed: dark offset below-right, foil on top.
    p.svg(cx_ - size * 0.5 + 0.5, cy - size * 0.5 - 0.5, size, size, &key, svg.as_bytes(), black(0.5));
    p.svg(cx_ - size * 0.5, cy - size * 0.5, size, size, &key, svg.as_bytes(), color);
}

fn paint_ornaments(p: &mut Pen, look: &BookLook, sk: &SkillView, anim: BookAnim, accent: Hsla, w: f32, h: f32, pivot_win: Point<Pixels>) {
    let seed = look.seed;
    // Caution: an amber bookmark ribbon hangs out of the head and over the spine, tail past the foot.
    if sk.risk == Risk::Caution {
        let x0 = (w * 0.74).min(w - 6.5);
        let top = 0.20 * h;
        let bot = -12.5;
        let wob = |y: f32| ((y + seed as f32 % 7.0) * 0.07).sin() * 0.9;
        let rw = 5.0;
        let mut pts: Vec<(f32, f32)> = Vec::with_capacity(9);
        let steps = 5;
        for i in 0..=steps {
            let y = top + (bot - top) * i as f32 / steps as f32;
            pts.push((x0 + wob(y), y));
        }
        let mut shadow_pts = pts.clone();
        let (lx, ly) = *pts.last().unwrap();
        let mut right: Vec<(f32, f32)> = Vec::new();
        right.push((lx + rw * 0.5, ly + 3.4)); // notch
        right.push((lx + rw, ly));
        for i in (0..=steps).rev() {
            let (x, y) = (pts[i].0 + rw, pts[i].1);
            if i != steps {
                right.push((x, y));
            }
        }
        pts.extend(right.iter().cloned());
        for q in shadow_pts.iter_mut() {
            q.0 += 1.4;
            q.1 -= 0.8;
        }
        let mut sh = pts.clone();
        for q in sh.iter_mut() {
            q.0 += 1.5;
            q.1 -= 1.0;
        }
        p.poly(&sh, black(0.30));
        p.poly(&pts, grad(90.0, hsla(0.118, 0.97, 0.64, 1.0), hsla(0.085, 0.95, 0.40, 1.0)));
        p.stroke(&[(x0 + wob(top) + 1.0, top), (lx + 1.0, ly + 0.5)], false, 0.9, white(0.40));
        p.stroke(&[(x0 + wob(top) + rw - 0.6, top), (lx + rw - 0.6, ly + 0.5)], false, 0.9, black(0.18));
    }
    match sk.state {
        SkillState::Proposed => {
            // Blank slip of paper sticking out of the pages, waiting to be written on (the plan).
            let x0 = w * 0.18;
            let pts = [(x0, h - 6.0), (x0 + 12.5, h - 6.0), (x0 + 13.5, h + 11.0), (x0 + 1.5, h + 12.5)];
            let mut sh = pts;
            for q in sh.iter_mut() {
                q.0 += 1.2;
                q.1 -= 1.0;
            }
            p.poly(&sh, black(0.28));
            p.poly(&pts, grad(160.0, hsla(0.12, 0.35, 0.96, 1.0), hsla(0.115, 0.38, 0.84, 1.0)));
            p.poly(&[(x0 + 9.0, h + 11.0), (x0 + 13.5, h + 11.0), (x0 + 13.2, h + 6.8)], hsla(0.11, 0.4, 0.74, 1.0));
            p.stroke(&[(x0 + 1.5, h + 12.5), (x0 + 13.5, h + 11.0)], false, 0.6, white(0.8));
        }
        SkillState::Held => {
            let hy = h * 0.60;
            let cx_ = w * 0.5;
            // Hasp strap across the spine
            p.shadow(1.0, hy - 2.5, w - 2.0, 5.0, 1.0, 0.8, -1.0, 1.6, 0.0, black(0.5));
            p.rect(1.0, hy - 2.5, w - 2.0, 5.0, grad(180.0, BRASS_HI, BRASS_LO), 1.0);
            p.rect_border(1.0, hy - 2.5, w - 2.0, 5.0, hsla(0.0, 0.0, 0.0, 0.0), 1.0, 0.7, BRASS_DK);
            p.circle(3.4, hy, 0.9, BRASS_DK);
            p.circle(w - 3.4, hy, 0.9, BRASS_DK);
            // Padlock hanging from the hasp
            let by = hy - 17.0;
            let mut sh: Vec<(f32, f32)> = Vec::new();
            for i in 0..=8 {
                let a = std::f32::consts::PI * i as f32 / 8.0;
                sh.push((cx_ + 3.3 * a.cos(), hy - 1.0 + 3.8 * a.sin()));
            }
            let mut shank = vec![(cx_ + 3.3, hy - 6.5)];
            shank.extend(sh.iter().cloned());
            shank.push((cx_ - 3.3, hy - 6.5));
            p.stroke(&shank, false, 2.4, black(0.55));
            p.stroke(&shank, false, 1.5, STEEL);
            p.shadow(cx_ - 5.8, by, 11.6, 10.5, 2.0, 1.2, -1.2, 2.4, 0.0, black(0.55));
            p.rect(cx_ - 5.8, by, 11.6, 10.5, grad(150.0, BRASS_HI, BRASS_LO), 2.0);
            p.rect(cx_ - 5.8, by + 5.0, 11.6, 5.5, grad(180.0, white(0.22), white(0.0)), 2.0);
            p.rect_border(cx_ - 5.8, by, 11.6, 10.5, hsla(0.0, 0.0, 0.0, 0.0), 2.0, 0.8, BRASS_DK);
            p.circle(cx_, by + 5.6, 1.4, black(0.8));
            p.rect(cx_ - 0.5, by + 2.6, 1.0, 3.0, black(0.8), 0.0);
            // Paper tag on a string
            let hole = (cx_ + 4.6, by - 0.4);
            p.curve((cx_ + 3.0, by + 1.0), (cx_ + 9.0, by - 10.0), (hole.0 + 9.0, hole.1 - 11.0), 0.8, hsla(0.09, 0.45, 0.30, 1.0));
            let anchor = p.to_win(hole.0 + 9.0, hole.1 - 11.0);
            let _ = pivot_win;
            let ang = p.angle - 0.20;
            let sc = p.scale;
            let (win, cx2) = (&mut *p.win, p.cx);
            let mut t = Pen::pivoted(win, cx2, anchor, (0.0, 0.0), ang, sc);
            let tag = [(0.0, -1.0), (3.6, 4.2), (32.0, 4.2), (32.0, -9.0), (3.6, -9.0)];
            let mut tsh = tag;
            for q in tsh.iter_mut() {
                q.0 += 1.3;
                q.1 -= 1.2;
            }
            t.poly(&tsh, black(0.32));
            t.poly(&tag, grad(160.0, lit(MANILA, 0.10), lit(MANILA, -0.07)));
            t.circle(2.8, -1.4, 1.3, black(0.55));
            t.stroke(&[(3.6, 4.2), (32.0, 4.2)], false, 0.6, white(0.45));
            if let Some(tg) = &look.tag {
                t.svg(7.0, -8.0, 24.0, 11.0, &tg.key, &tg.data, hsla(0.62, 0.55, 0.22, 1.0));
            }
        }
        SkillState::Denied => {
            let cy = h * 0.30;
            let pivot = p.to_win(w * 0.5, cy);
            let ang = p.angle + std::f32::consts::FRAC_PI_2 - 0.10;
            let sc = p.scale;
            let (win, cx2) = (&mut *p.win, p.cx);
            let mut t = Pen::pivoted(win, cx2, pivot, (0.0, 0.0), ang, sc);
            let red = hsla(0.995, 0.78, 0.50, 0.92);
            t.rect_border(-24.0, -8.5, 48.0, 17.0, hsla(0.0, 0.0, 0.0, 0.0), 1.0, 1.1, red);
            if let Some(st) = &look.stamp {
                t.svg(-22.0, -7.0, 44.0, 14.0, &st.key, &st.data, red);
            }
        }
        _ => {}
    }
    if anim.focused {
        p.rect_border(-3.0, -3.0, w + 6.0, h + 6.0, hsla(0.0, 0.0, 0.0, 0.0), 4.0, 2.0, accent);
    }
    if sk.is_chained() {
        let sealc = (w * 0.5, h * 0.5);
        chain(p, (-3.0, h * 0.74), (w + 3.0, h * 0.60), seed);
        chain(p, (-3.0, h * 0.28), (w + 3.0, h * 0.40), seed + 3);
        seal(p, sealc.0, sealc.1, seed);
    }
}

fn chain(p: &mut Pen, a: (f32, f32), b: (f32, f32), seed: u32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    let (ux, uy) = (dx / len, dy / len);
    let step = 5.6;
    let n = (len / step).floor() as i32;
    for i in 0..=n {
        let t = i as f32 * step + 0.5;
        // slight sag
        let sag = ((t / len) * std::f32::consts::PI).sin() * -1.2;
        let (cx_, cy) = (a.0 + ux * t, a.1 + uy * t + sag);
        let face = (i + seed as i32) % 2 == 0;
        let (hl, hw) = if face { (4.3, 2.3) } else { (1.7, 2.3) };
        // rounded-rect link, rotated to the chain direction
        let corners = [(-hl, -hw), (hl, -hw), (hl, hw), (-hl, hw)];
        let tr: Vec<(f32, f32)> = corners.iter().map(|&(u, v)| (cx_ + u * ux - v * uy, cy + u * uy + v * ux)).collect();
        if face {
            p.stroke(&tr, true, 2.6, black(0.55));
            p.stroke(&tr, true, 1.4, STEEL);
        } else {
            p.poly(&tr, grad(180.0, white(0.9), hsla(0.6, 0.05, 0.45, 1.0)));
            p.stroke(&tr, true, 0.6, black(0.5));
        }
    }
}

fn seal(p: &mut Pen, cx_: f32, cy: f32, seed: u32) {
    let n = 12;
    let r0 = 7.0;
    let blob = |scale: f32, off: (f32, f32)| -> Vec<(f32, f32)> {
        (0..n)
            .map(|i| {
                let a = i as f32 / n as f32 * std::f32::consts::TAU;
                let jit = 1.0 + (((seed >> (i % 16)) & 3) as f32 - 1.5) * 0.06 + (i % 3) as f32 * 0.03;
                (cx_ + off.0 + r0 * scale * jit * a.cos(), cy + off.1 + r0 * scale * jit * a.sin())
            })
            .collect()
    };
    // Drips first, so the blob covers their tops.
    let drip = [(cx_ + 1.5, cy - 4.0), (cx_ + 4.6, cy - 4.5), (cx_ + 3.8, cy - 11.0), (cx_ + 2.6, cy - 12.5)];
    p.smooth_poly(&blob(1.0, (1.4, -1.3)), black(0.38));
    p.smooth_poly(&drip, hsla(0.995, 0.72, 0.26, 1.0));
    p.smooth_poly(&blob(1.0, (0.0, 0.0)), grad(135.0, hsla(0.995, 0.80, 0.48, 1.0), hsla(0.99, 0.85, 0.20, 1.0)));
    p.ring(cx_, cy, 4.6, 0.9, black(0.40));
    p.ring(cx_ - 0.3, cy + 0.3, 4.6, 0.7, white(0.18));
    // cross impression
    p.stroke(&[(cx_ - 2.2, cy - 2.2), (cx_ + 2.2, cy + 2.2)], false, 1.0, hsla(0.99, 0.85, 0.14, 0.9));
    p.stroke(&[(cx_ - 2.2, cy + 2.2), (cx_ + 2.2, cy - 2.2)], false, 1.0, hsla(0.99, 0.85, 0.14, 0.9));
    p.circle(cx_ - 3.0, cy + 3.4, 1.3, white(0.38));
}
