//! The bookcase itself: back boards, side posts, shelf plank (top surface + bevelled front), cornice,
//! plinth, the install box that stands at the end of the last shelf, and the plank label.
//! All of it is quads, linear gradients, drop/inset shadows and the cached grain overlays.

use super::book::{BRASS_DK, BRASS_HI, BRASS_LO, Lighting, PAPER, alpha, black, lit, white};
use super::pen::{Pen, grad};
use super::texture::Textures;
use gpui::{App, Bounds, Hsla, Pixels, SharedString, Window, hsla, point, px};
use std::sync::{Arc, OnceLock};

pub const ROW_H: f32 = 152.0;
pub const POST: f32 = 15.0;
pub const PLANK_FACE: f32 = 13.0;
pub const SLIVER: f32 = 7.0;
/// Distance from the top of a row to where books stand.
pub const BASELINE: f32 = ROW_H - PLANK_FACE - 3.5;
pub const CORNICE_H: f32 = 26.0;
pub const PLINTH_H: f32 = 22.0;

pub struct Tones {
    pub post: Hsla,
    pub plank: Hsla,
    pub back: Hsla,
}
impl Lighting {
    pub fn tones(self) -> Tones {
        if self.dark {
            Tones { post: hsla(0.065, 0.46, 0.25, 1.0), plank: hsla(0.068, 0.48, 0.32, 1.0), back: hsla(0.062, 0.40, 0.15, 1.0) }
        } else {
            Tones { post: hsla(0.068, 0.50, 0.40, 1.0), plank: hsla(0.072, 0.52, 0.50, 1.0), back: hsla(0.065, 0.42, 0.24, 1.0) }
        }
    }
}

/// One shelf row. `top`/`bottom` tell whether the row touches the cornice/plinth (for the vignette).
pub fn paint_row_bg(win: &mut Window, cx: &App, tex: &Textures, light: Lighting, b: Bounds<Pixels>, row: usize) {
    let t = light.tones();
    let w = f32::from(b.size.width);
    let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
    let top = ROW_H; // local y of the row's top edge (y up from the row's bottom)
    let inner_x = POST;
    let inner_w = w - 2.0 * POST;
    let back_top = top;
    let back_bot = PLANK_FACE + SLIVER;

    // Back boards (vertical, tongue-and-groove).
    let board = 86.0;
    let n = (inner_w / board).ceil() as usize;
    for i in 0..n {
        let x = inner_x + i as f32 * board;
        let bw = board.min(inner_x + inner_w - x);
        let tone = lit(t.back, (((i * 7 + row * 3) % 5) as f32 - 2.0) * 0.007);
        p.rect(x, back_bot, bw, back_top - back_bot, grad(180.0, lit(tone, 0.01), lit(tone, -0.015)), 0.0);
        p.texture(x, back_bot, bw, back_top - back_bot, &tex.grain_v, 128.0, 512.0, (((i * 37) % 40) as f32, 30.0 + ((i * 53) % 200) as f32), 0.0);
        p.rect(x, back_bot, 1.6, back_top - back_bot, black(0.55), 0.0); // groove
        p.rect(x + 1.6, back_bot, 0.8, back_top - back_bot, white(if light.dark { 0.05 } else { 0.10 }), 0.0);
    }
    // Ambient light: top-left catches, bottom-right falls off.
    p.rect(inner_x, back_bot, inner_w, back_top - back_bot, grad(135.0, white(if light.dark { 0.055 } else { 0.10 }), black(if light.dark { 0.26 } else { 0.14 })), 0.0);
    // The shelf above shades the top of this bay; the posts shade the sides; the plank occludes the foot.
    p.rect(inner_x, back_top - 34.0, inner_w, 34.0, grad(180.0, black(0.70), black(0.0)), 0.0);
    p.rect(inner_x, back_bot, 18.0, back_top - back_bot, grad(90.0, black(0.50), black(0.0)), 0.0);
    p.rect(inner_x + inner_w - 24.0, back_bot, 24.0, back_top - back_bot, grad(90.0, black(0.0), black(0.40)), 0.0);
    p.rect(inner_x, back_bot, inner_w, 10.0, grad(180.0, black(0.0), black(0.38)), 0.0);

    // Shelf top surface (foreshortened): dark at the back wall, bright at the front lip.
    p.rect(inner_x, PLANK_FACE, inner_w, SLIVER, grad(180.0, lit(t.plank, -0.16), lit(t.plank, 0.02)), 0.0);
    p.texture(inner_x, PLANK_FACE, inner_w, SLIVER, &tex.grain_h, 512.0, 128.0, (40.0 + (row * 90 % 200) as f32, 20.0), 0.0);
    p.rect(inner_x, PLANK_FACE + SLIVER - 0.9, inner_w, 0.9, black(0.5), 0.0);
    p.rect(inner_x, PLANK_FACE, inner_w, 1.1, white(0.30), 0.0);
    // Bevelled front face.
    p.rect(inner_x, 0.0, inner_w, PLANK_FACE, grad(180.0, lit(t.plank, 0.075), lit(t.plank, -0.09)), 0.0);
    p.texture(inner_x, 0.0, inner_w, PLANK_FACE, &tex.grain_h, 512.0, 128.0, (((row * 131) % 300) as f32, 60.0), 0.0);
    p.rect(inner_x, PLANK_FACE - 1.6, inner_w, 1.6, white(0.34), 0.0); // chamfer catches the light
    p.rect(inner_x, PLANK_FACE - 2.6, inner_w, 1.0, black(0.20), 0.0);
    p.rect(inner_x, 0.0, inner_w, 1.2, black(0.55), 0.0);

    // Posts.
    for (x, left) in [(0.0, true), (w - POST, false)] {
        let (a, bcol) = if left { (lit(t.post, 0.06), lit(t.post, -0.03)) } else { (lit(t.post, -0.03), lit(t.post, -0.13)) };
        p.rect(x, 0.0, POST, ROW_H, grad(90.0, a, bcol), 0.0);
        p.texture(x, 0.0, POST, ROW_H, &tex.grain_v, 128.0, 512.0, (if left { 10.0 } else { 70.0 }, (row * 97 % 300) as f32), 0.0);
        if left {
            p.rect(0.0, 0.0, 1.4, ROW_H, white(0.26), 0.0);
            p.rect(POST - 1.2, 0.0, 1.2, ROW_H, black(0.55), 0.0);
        } else {
            p.rect(x, 0.0, 1.2, ROW_H, black(0.55), 0.0);
            p.rect(w - 1.2, 0.0, 1.2, ROW_H, black(0.35), 0.0);
        }
        // routed groove down the post
        p.rect(x + POST * 0.5 - 0.5, 8.0, 1.0, ROW_H - 16.0, black(0.25), 0.0);
        p.rect(x + POST * 0.5 + 0.5, 8.0, 0.8, ROW_H - 16.0, white(0.10), 0.0);
    }
}

/// Over-everything lighting for a row: theme-aware ambient light and a vignette. Painted last.
pub fn paint_row_light(win: &mut Window, cx: &App, light: Lighting, b: Bounds<Pixels>, first: bool, last: bool) {
    let w = f32::from(b.size.width);
    let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
    let v = if light.dark { 0.34 } else { 0.16 };
    p.rect(0.0, 0.0, 26.0, ROW_H, grad(90.0, black(v), black(0.0)), 0.0);
    p.rect(w - 26.0, 0.0, 26.0, ROW_H, grad(90.0, black(0.0), black(v * 1.1)), 0.0);
    if first {
        p.rect(0.0, ROW_H - 18.0, w, 18.0, grad(180.0, black(v * 0.8), black(0.0)), 0.0);
    }
    if last {
        p.rect(0.0, 0.0, w, 16.0, grad(180.0, black(0.0), black(v)), 0.0);
    }
}

pub fn paint_cornice(win: &mut Window, cx: &App, tex: &Textures, light: Lighting, b: Bounds<Pixels>) {
    let t = light.tones();
    let w = f32::from(b.size.width);
    let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
    let h = CORNICE_H;
    let c = lit(t.post, 0.02);
    p.shadow(0.0, 0.0, w, h, 1.0, 0.0, -2.0, 8.0, 0.0, black(0.5));
    // crown (top fillet, cove, bed) from the top down
    p.rect(0.0, h - 5.0, w, 5.0, grad(180.0, lit(c, 0.12), lit(c, 0.02)), 0.0);
    p.rect(2.0, h - 14.0, w - 4.0, 9.0, grad(180.0, lit(c, -0.12), lit(c, 0.05)), 0.0); // concave cove: dark at the top
    p.rect(0.0, h - 17.0, w, 3.0, grad(180.0, lit(c, 0.10), lit(c, -0.02)), 0.0);
    // dentils
    p.rect(3.0, 3.0, w - 6.0, h - 20.0, lit(c, -0.10), 0.0);
    let mut x = 6.0;
    while x < w - 8.0 {
        p.rect(x, 4.0, 6.0, h - 22.0, grad(90.0, lit(c, 0.07), lit(c, -0.04)), 0.0);
        p.rect(x + 6.0, 4.0, 1.4, h - 22.0, black(0.35), 0.0);
        x += 10.0;
    }
    p.rect(0.0, 0.0, w, 3.0, grad(180.0, lit(c, 0.03), lit(c, -0.10)), 0.0);
    p.texture(0.0, 0.0, w, h, &tex.grain_h, 512.0, 128.0, (100.0, 0.0), 0.0);
    p.rect(0.0, h - 0.8, w, 0.8, white(0.40), 0.0);
    p.rect(0.0, 0.0, w, 1.0, black(0.55), 0.0);
    // end shading
    p.rect(0.0, 0.0, 30.0, h, grad(90.0, black(if light.dark { 0.3 } else { 0.12 }), black(0.0)), 0.0);
    p.rect(w - 30.0, 0.0, 30.0, h, grad(90.0, black(0.0), black(if light.dark { 0.36 } else { 0.16 })), 0.0);
}

pub fn paint_plinth(win: &mut Window, cx: &App, tex: &Textures, light: Lighting, b: Bounds<Pixels>) {
    let t = light.tones();
    let w = f32::from(b.size.width);
    let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
    let h = PLINTH_H;
    let c = lit(t.post, 0.0);
    p.rect(0.0, 0.0, w, h, grad(180.0, lit(c, 0.05), lit(c, -0.10)), 0.0);
    p.texture(0.0, 0.0, w, h, &tex.grain_h, 512.0, 128.0, (200.0, 30.0), 0.0);
    p.rect(0.0, h - 1.2, w, 1.2, white(0.30), 0.0);
    // raised panel
    p.rect(14.0, 4.5, w - 28.0, h - 10.0, grad(180.0, lit(c, -0.09), lit(c, -0.02)), 1.0);
    p.inset_shadow(14.0, 4.5, w - 28.0, h - 10.0, 1.0, 0.8, -1.2, 2.6, 0.0, black(0.55));
    p.rect_border(14.0, 4.5, w - 28.0, h - 10.0, hsla(0.0, 0.0, 0.0, 0.0), 1.0, 0.8, white(0.12));
    p.rect(0.0, 0.0, w, 1.0, black(0.6), 0.0);
    p.rect(0.0, 0.0, 30.0, h, grad(90.0, black(if light.dark { 0.3 } else { 0.1 }), black(0.0)), 0.0);
    p.rect(w - 30.0, 0.0, 30.0, h, grad(90.0, black(0.0), black(if light.dark { 0.38 } else { 0.14 })), 0.0);
}

pub struct Doc2 {
    pub key: SharedString,
    pub data: Arc<[u8]>,
}
pub fn slot_docs() -> &'static (Doc2, Doc2) {
    static D: OnceLock<(Doc2, Doc2)> = OnceLock::new();
    D.get_or_init(|| {
        let label = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="44" height="11" viewBox="0 0 44 11"><text x="22" y="8" text-anchor="middle" font-family="{}" font-size="6.3" font-weight="700" letter-spacing="0.6" fill="black">ADD SKILL</text></svg>"#,
            super::look::SPINE_FONT
        );
        let plus = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12"><path d="M4.4 0h3.2v4.4H12v3.2H7.6V12H4.4V7.6H0V4.4h4.4z"/></svg>"#;
        (
            Doc2 { key: "shelf/slot/label".into(), data: label.into_bytes().into() },
            Doc2 { key: "shelf/slot/plus".into(), data: plus.as_bytes().to_vec().into() },
        )
    })
}

/// The install box: a little card-catalog drawer unit standing at the end of the last shelf.
/// `open` (0..1) pulls the drawer forward; `hover` brightens the brass.
pub fn paint_install_slot(win: &mut Window, cx: &App, tex: &Textures, light: Lighting, base: gpui::Point<Pixels>, open: f32, hover: bool, focus: bool, accent: Hsla) {
    let (w, h) = (58.0, 64.0);
    let docs = slot_docs();
    let t = light.tones();
    let wood = lit(t.plank, 0.02);
    let mut g = Pen::new(win, cx, base, 0.0, 1.0);
    g.shadow(2.0, 0.0, w, h * 0.98, 2.0, 3.5, -1.0, 6.0, 0.0, black(light.shadow() * 0.9));
    let mut p = Pen::new(g.win, cx, point(base.x, base.y - px(open * 5.0)), 0.0, 1.0);
    // carcass
    p.rect(0.0, 0.0, w, h, grad(160.0, lit(wood, 0.07), lit(wood, -0.10)), 2.0);
    p.texture(0.0, 0.0, w, h, &tex.grain_h, 512.0, 128.0, (30.0, 10.0), 2.0);
    p.rect_border(0.0, 0.0, w, h, hsla(0.0, 0.0, 0.0, 0.0), 2.0, 1.0, black(0.5));
    p.rect(1.0, h - 1.8, w - 2.0, 1.2, white(0.32), 0.0);
    // drawer front, recessed panel with a lip
    let (dx, dy, dw, dh) = (5.0, 5.0, w - 10.0, h - 28.0);
    p.rect(dx, dy, dw, dh, grad(180.0, lit(wood, -0.03), lit(wood, 0.04)), 1.5);
    p.texture(dx, dy, dw, dh, &tex.grain_h, 512.0, 128.0, (250.0, 50.0), 1.5);
    p.inset_shadow(dx, dy, dw, dh, 1.5, 0.0, -1.0, 2.4, 0.0, black(0.5));
    p.rect_border(dx, dy, dw, dh, hsla(0.0, 0.0, 0.0, 0.0), 1.5, 0.9, white(0.16));
    // brass plate with an engraved plus (the install pull)
    let (px_, py_, pw, ph) = (w * 0.5 - 15.0, dy + dh * 0.5 - 11.0, 30.0, 22.0);
    let (hi, lo) = if hover || open > 0.0 { (lit(BRASS_HI, 0.08), lit(BRASS_LO, 0.08)) } else { (BRASS_HI, BRASS_LO) };
    p.shadow(px_, py_, pw, ph, 3.0, 0.8, -1.2, 2.6, 0.0, black(0.55));
    p.rect(px_, py_, pw, ph, grad(155.0, hi, lo), 3.0);
    p.rect(px_, py_ + ph * 0.5, pw, ph * 0.5, grad(180.0, white(0.18), white(0.0)), 3.0);
    p.rect_border(px_, py_, pw, ph, hsla(0.0, 0.0, 0.0, 0.0), 3.0, 0.9, BRASS_DK);
    p.rect_border(px_ + 1.6, py_ + 1.6, pw - 3.2, ph - 3.2, hsla(0.0, 0.0, 0.0, 0.0), 2.0, 0.6, white(0.35));
    for (sx, sy) in [(3.6, 3.6), (pw - 3.6, 3.6), (3.6, ph - 3.6), (pw - 3.6, ph - 3.6)] {
        p.circle(px_ + sx, py_ + sy, 1.0, BRASS_DK);
    }
    let plus = &docs.1;
    p.svg(px_ + pw * 0.5 - 6.4, py_ + ph * 0.5 - 6.6, 12.8, 12.8, &plus.key, &plus.data, white(0.55));
    p.svg(px_ + pw * 0.5 - 6.4, py_ + ph * 0.5 - 6.2, 12.8, 12.8, &plus.key, &plus.data, hsla(0.08, 0.6, 0.12, 0.95));
    // label-card holder above: brass frame + paper card
    let (lx, ly, lw, lh) = (6.0, h - 21.0, w - 12.0, 15.0);
    p.shadow(lx, ly, lw, lh, 1.5, 0.6, -1.0, 2.0, 0.0, black(0.5));
    p.rect(lx, ly, lw, lh, grad(180.0, BRASS_HI, BRASS_LO), 1.5);
    p.rect_border(lx, ly, lw, lh, hsla(0.0, 0.0, 0.0, 0.0), 1.5, 0.7, BRASS_DK);
    p.rect(lx + 2.0, ly + 2.0, lw - 4.0, lh - 4.0, PAPER, 0.6);
    p.inset_shadow(lx + 2.0, ly + 2.0, lw - 4.0, lh - 4.0, 0.6, 0.0, -1.0, 1.4, 0.0, black(0.45));
    p.svg(lx + lw * 0.5 - 22.0, ly + lh * 0.5 - 5.5, 44.0, 11.0, &docs.0.key, &docs.0.data, hsla(0.08, 0.5, 0.16, 1.0));
    if focus {
        p.rect_border(-2.5, -2.5, w + 5.0, h + 5.0, hsla(0.0, 0.0, 0.0, 0.0), 4.0, 2.0, accent);
    }
    let _ = alpha;
}

/// A brass name plate that slides out on the plank under a hovered or focused book.
pub fn paint_plank_label(win: &mut Window, cx: &App, cx_win: f32, row_bottom_win: f32, key: &SharedString, data: &[u8], accent_ring: Option<Hsla>) {
    let (w, h) = (130.0, 12.0);
    let mut p = Pen::new(win, cx, point(px(cx_win - w * 0.5), px(row_bottom_win - (PLANK_FACE - h) * 0.5)), 0.0, 1.0);
    p.shadow(0.0, 0.0, w, h, 1.5, 0.5, -1.0, 2.2, 0.0, black(0.55));
    p.rect(0.0, 0.0, w, h, grad(180.0, lit(BRASS_HI, 0.04), BRASS_LO), 1.5);
    p.rect_border(0.0, 0.0, w, h, hsla(0.0, 0.0, 0.0, 0.0), 1.5, 0.7, BRASS_DK);
    p.rect(0.0, h - 1.2, w, 0.9, white(0.45), 0.0);
    p.svg(0.0, -0.8, w, 14.0, key, data, white(0.45));
    p.svg(0.0, -0.4, w, 14.0, key, data, hsla(0.08, 0.6, 0.12, 1.0));
    if let Some(c) = accent_ring {
        p.rect_border(-2.0, -2.0, w + 4.0, h + 4.0, hsla(0.0, 0.0, 0.0, 0.0), 3.0, 1.6, c);
    }
}
