//! Procedural, tileable overlay textures, generated once (`Textures::get`) and cached for the
//! life of the process. Every texture is an *overlay*: black or white pixels whose alpha carries the
//! pattern. The same grain therefore works over any wood/cloth/paper tone, in dark and in light themes.
//! Pixels are premultiplied BGRA, which is what gpui's atlas wants (see `swap_rgba_pa_to_bgra`).

use gpui::{ImageFrame, RenderImage};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub struct Textures {
    /// Horizontal wood grain 512x128 (planks, plinth, cornice).
    pub grain_h: Arc<RenderImage>,
    /// Vertical wood grain 128x512 (side posts, back boards).
    pub grain_v: Arc<RenderImage>,
    /// Paper fibres 256x256.
    pub fibre: Arc<RenderImage>,
    /// Woven cloth 128x128.
    pub cloth: Arc<RenderImage>,
    /// Pebbled leather 128x128.
    pub leather: Arc<RenderImage>,
}

static TEX: OnceLock<Textures> = OnceLock::new();

impl Textures {
    /// Built on first use (about 25 ms in release). In the app: call from a background task when the
    /// widget first opens and paint flat tones until it returns.
    pub fn get() -> &'static Textures {
        TEX.get_or_init(|| Textures {
            grain_h: make(512, 128, |x, y, w, h| wood(x, y, w, h, false)),
            grain_v: make(128, 512, |x, y, w, h| wood(y, x, h, w, true)),
            fibre: make(256, 256, paper),
            cloth: make(128, 128, cloth),
            leather: make(128, 128, leather),
        })
    }
}

fn make(w: u32, h: u32, f: impl Fn(u32, u32, u32, u32) -> f32) -> Arc<RenderImage> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            // v in -1..1: negative = dark streak, positive = light streak.
            let v = f(x, y, w, h).clamp(-1.0, 1.0);
            let (c, a) = if v < 0.0 { (0.0, -v) } else { (1.0, v) };
            let i = ((y * w + x) * 4) as usize;
            let a8 = (a * 255.0) as u8;
            let c8 = (c * a * 255.0) as u8; // premultiplied
            px[i] = c8;
            px[i + 1] = c8;
            px[i + 2] = c8;
            px[i + 3] = a8;
        }
    }
    let frame = ImageFrame::from_bgra(w, h, px, Duration::ZERO).expect("texture size");
    Arc::new(RenderImage::from_frames([frame]))
}

fn hash(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77) ^ seed.wrapping_mul(0xC2B2_AE3D);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h & 0xFFFF) as f32 / 65535.0
}

/// Value noise on a lattice that wraps after `px` x `py` cells, so the result tiles.
fn vnoise(x: f32, y: f32, px: i32, py: i32, seed: u32) -> f32 {
    let (xi, yi) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (x - xi as f32, y - yi as f32);
    let s = |t: f32| t * t * (3.0 - 2.0 * t);
    let g = |ix: i32, iy: i32| hash(ix.rem_euclid(px), iy.rem_euclid(py), seed);
    let a = g(xi, yi) + (g(xi + 1, yi) - g(xi, yi)) * s(fx);
    let b = g(xi, yi + 1) + (g(xi + 1, yi + 1) - g(xi, yi + 1)) * s(fx);
    a + (b - a) * s(fy)
}

fn fbm(x: f32, y: f32, px: i32, py: i32, seed: u32) -> f32 {
    let (mut sum, mut amp, mut norm) = (0.0, 1.0, 0.0);
    let (mut fx, mut fy, mut fpx, mut fpy) = (x, y, px, py);
    for o in 0..4 {
        sum += vnoise(fx, fy, fpx, fpy, seed + o) * amp;
        norm += amp;
        amp *= 0.5;
        fx *= 2.0;
        fy *= 2.0;
        fpx *= 2;
        fpy *= 2;
    }
    sum / norm
}

/// Wood. `x` runs along the grain. Streaks + growth rings + a few pores.
fn wood(x: u32, y: u32, w: u32, h: u32, _vertical: bool) -> f32 {
    let (xf, yf) = (x as f32, y as f32);
    // Long streaks: low frequency along the grain, high across it. Periods keep it tileable.
    let streak = fbm(xf / w as f32 * 4.0, yf / h as f32 * 40.0, 4, 40, 7);
    // Growth rings: wavy sinusoid across the grain, warped by noise along it.
    let warp = fbm(xf / w as f32 * 3.0, yf / h as f32 * 3.0, 3, 3, 21);
    let ring = (yf / h as f32 * 22.0 * std::f32::consts::TAU + warp * 9.0).sin() * 0.5 + 0.5;
    let mut v = (streak - 0.5) * 1.1 + (ring - 0.5) * 0.35;
    // Pores: short dark dashes along the grain.
    let pore = hash((x / 3) as i32, y as i32, 99);
    if pore > 0.985 {
        v -= 0.35;
    }
    v * 0.62
}

fn paper(x: u32, y: u32, w: u32, h: u32) -> f32 {
    let n = fbm(x as f32 / 6.0, y as f32 / 6.0, (w / 6) as i32, (h / 6) as i32, 5) - 0.5;
    let fine = hash(x as i32, y as i32, 3) - 0.5;
    // Fibres: sparse short strokes.
    let f = hash((x / 5) as i32, (y / 2) as i32, 11);
    let fibre = if f > 0.93 { 0.10 } else if f < 0.04 { -0.08 } else { 0.0 };
    n * 0.16 + fine * 0.07 + fibre
}

fn cloth(x: u32, y: u32, _w: u32, _h: u32) -> f32 {
    // Plain weave, 3 px thread pitch, with slub noise.
    let (u, v) = (x % 4, y % 4);
    let warp = if u < 2 { 0.14 } else { -0.10 };
    let weft = if v < 2 { 0.10 } else { -0.12 };
    let over = ((x / 4 + y / 4) % 2) == 0;
    let weave = if over { warp } else { weft };
    weave + (hash(x as i32, y as i32, 8) - 0.5) * 0.14
}

fn leather(x: u32, y: u32, w: u32, h: u32) -> f32 {
    // Jittered-grid Worley: dark cracks between pebbles, a soft highlight on top of each pebble.
    let cell = 7.0;
    let (cx, cy) = (x as f32 / cell, y as f32 / cell);
    let (nx, ny) = ((w as f32 / cell) as i32, (h as f32 / cell) as i32);
    let (ix, iy) = (cx.floor() as i32, cy.floor() as i32);
    let (mut d1, mut d2) = (9.0f32, 9.0f32);
    for oy in -1..=1 {
        for ox in -1..=1 {
            let (gx, gy) = (ix + ox, iy + oy);
            let px = gx as f32 + hash(gx.rem_euclid(nx), gy.rem_euclid(ny), 1) * 0.8 + 0.1;
            let py = gy as f32 + hash(gx.rem_euclid(nx), gy.rem_euclid(ny), 2) * 0.8 + 0.1;
            let d = ((cx - px).powi(2) + (cy - py).powi(2)).sqrt();
            if d < d1 {
                d2 = d1;
                d1 = d;
            } else if d < d2 {
                d2 = d;
            }
        }
    }
    let edge = (d2 - d1).clamp(0.0, 0.5);
    if edge < 0.12 { -0.45 + edge * 3.0 } else { 0.10 - d1 * 0.1 }
}
