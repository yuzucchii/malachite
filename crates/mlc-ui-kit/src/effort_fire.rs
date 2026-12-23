//! The fire of the effort slider's last stop: [`paint_fire`] draws one frame of it.
//!
//! * Procedural and without state: the picture is a function of the time and the intensity, so the caller keeps
//!   nothing but a clock. Every tongue and ember is dealt anew from a hash each time it is reborn, and tongues are
//!   reborn out of step, so there is no loop to notice.
//! * A tongue is one outline: a foot on the track, a waist, a tip pulled about by noise that travels upwards. All tongues
//!   are drawn once per shell, from the wide, dim, red one to the small white-hot one; stacked they read
//!   as a soft body of flame. A shell is a single path, so a frame costs [`SHELLS`] paths, two shadows and a few quads.
//! * The track itself glows like a coal under the flames, which hides their feet and ties them into one fire.
//! * The fire starts at the thumb and spreads to the start of the track as `intensity` rises, and dies back the same way.

use std::f32::consts::TAU;

use gpui::{
    Bounds, BoxShadow, Corners, FillOptions, FillRule, Hsla, PathBuilder, PathStyle, Pixels, Point, Rgba, Window, fill,
    linear_color_stop, linear_gradient, point, px, size,
};

/// How far above the middle of the track flames reach (embers fly a little further and fade): the room to leave free.
pub(crate) const FIRE_RISE: f32 = 34.;

/// Distance between the feet of neighbouring tongues.
const PITCH: f32 = 4.;
/// Points along each side of a tongue.
const STEPS: usize = 6;
const SHELLS: usize = 7;
const EMBERS: u32 = 16;

/// Paints one frame of the fire, from the start of `track` to `thumb` (its centre). Call it in the paint phase after the
/// track and before the thumb, which then stands in the flames. Nothing is clipped here: see [`FIRE_RISE`].
///
/// `intensity`: 0 is out, 1 burns fully; animate it to ignite and to die down. `time_s`: seconds, always growing.
pub(crate) fn paint_fire(
    track: Bounds<Pixels>,
    thumb: Point<Pixels>,
    intensity: f32,
    time_s: f32,
    dark: bool,
    window: &mut Window,
) {
    let intensity = if intensity.is_finite() { intensity.clamp(0., 1.) } else { 0. };
    let left = f32::from(track.left());
    let bed = Bed {
        left,
        right: f32::from(thumb.x).max(left),
        base: f32::from(track.center().y),
        half: f32::from(track.size.height) / 2.,
        intensity,
        time: time_s,
    };
    if intensity <= 0.004 || track.size.width <= px(0.) {
        return;
    }
    paint_glow(&bed, dark, window);
    let tongues = tongues(&bed);
    for shell in 0..SHELLS {
        paint_shell(&bed, &tongues, shell as f32 / (SHELLS - 1) as f32, dark, window);
    }
    paint_coal(&bed, dark, window);
    paint_embers(&bed, dark, window);
}

/// Where the fire burns, in window pixels.
struct Bed {
    left: f32,
    right: f32,
    base: f32,
    half: f32,
    intensity: f32,
    time: f32,
}

impl Bed {
    /// How strongly it burns at `x`: the front runs from the thumb to the start of the track.
    fn heat(&self, x: f32) -> f32 {
        let away = ((self.right - x) / (self.right - self.left).max(60.)).clamp(0., 1.);
        smooth((self.intensity * 1.7 - away * 0.9) / 0.8)
    }

    /// The length of track, counted from the thumb, that is alight.
    fn lit(&self) -> f32 { (self.right - self.left) * (self.intensity * 1.9 - 0.12).clamp(0., 1.) }

    /// How tall flames stand at `x` before chance: low at the start of the track, a blaze around the thumb.
    fn height(&self, x: f32) -> f32 {
        let along = ((x - self.left) / (self.right - self.left).max(60.)).clamp(0., 1.);
        let near = (-((x - self.right) / 17.).powi(2)).exp();
        let gust = 0.72 + 0.56 * noise(x * 0.035 - self.time * 0.5, self.time * 1.1);
        (10. + 6. * along + 8. * near) * gust * self.heat(x)
    }
}

/// One tongue in one frame.
struct Tongue {
    x: f32,
    /// Where the foot is; above the track once the tongue has torn off.
    foot: f32,
    height: f32,
    /// Half its greatest width.
    girth: f32,
    lean: f32,
    seed: f32,
}

fn tongues(bed: &Bed) -> Vec<Tongue> {
    let slots = ((bed.right - bed.left) / PITCH).ceil() as u32 + 3;
    let mut out = Vec::with_capacity(slots as usize);
    for slot in 0..slots {
        // Slots count from the thumb, so its flames stay put when the track is resized.
        let seat = bed.right + 7. - slot as f32 * PITCH;
        let life = 0.55 + 0.6 * hash(slot, 1);
        let clock = bed.time / life + hash(slot, 2) * 7.;
        let (turn, age) = (clock.floor() as i32 as u32, clock.fract());
        let deal = |n: u32| hash(slot.wrapping_mul(7919) ^ turn.wrapping_mul(104_729), n);

        let x = seat + (deal(3) - 0.5) * PITCH * 1.6;
        if x < bed.left + 3. {
            continue;
        }
        // Quick to leap up, slower to go; a third tear off at the end and burn out in the air.
        let grow = smooth(age / 0.38);
        let fade = 1. - smooth((age - 0.55) / 0.45);
        let torn = if deal(4) < 0.36 { smooth((age - 0.5) / 0.5) } else { 0. };
        let dealt = bed.height(x) * (0.5 + 1.05 * deal(5) * deal(5) + 0.35 * deal(6));
        // Eased under 30, so that even the tallest keeps within FIRE_RISE.
        let full = dealt / (1. + (dealt / 30.).powi(4)).powf(0.25);
        let height = full * (0.25 + 0.75 * grow) * (0.3 + 0.7 * fade) * (1. - 0.35 * torn);
        if height < 1.2 {
            continue;
        }
        out.push(Tongue {
            x,
            foot: bed.base - full * 0.75 * torn,
            height,
            girth: (2.6 + 2.2 * deal(7) + height * 0.07) * (0.55 + 0.45 * fade) * (1. - 0.6 * torn),
            lean: (deal(8) - 0.5) * 0.35,
            seed: slot as f32 * 1.7 + (turn % 512) as f32 * 3.1,
        });
    }
    out
}

/// One pass over all tongues. `u`: 0 is the outermost, coolest shell, 1 the white-hot heart.
fn paint_shell(bed: &Bed, tongues: &[Tongue], u: f32, dark: bool, window: &mut Window) {
    // All outlines run the same way round, so where tongues overlap they join.
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions { fill_rule: FillRule::NonZero }));
    let mut any = false;
    for tongue in tongues {
        let height = tongue.height * (1.12 - 0.72 * u);
        let girth = tongue.girth * (1.15 - 0.72 * u);
        if height < 1. || girth < 0.35 {
            continue;
        }
        any = true;
        outline(&mut path, tongue, height, girth, bed.time);
    }
    if !any {
        return;
    }
    let Ok(path) = path.build() else { return };
    let (foot, tip) = shell_colors(u, dark);
    let power = smooth(bed.intensity * 2.5);
    window.paint_path(path, linear_gradient(0., linear_color_stop(foot.opacity(power), 0.1), linear_color_stop(tip.opacity(power), 1.)));
}

/// The outline of a tongue: up its left side, over the tip, down its right side, round the foot.
fn outline(path: &mut PathBuilder, tongue: &Tongue, height: f32, girth: f32, time: f32) {
    let mut left = [point(px(0.), px(0.)); STEPS];
    let mut right = left;
    let sway = 1.5 + tongue.height * 0.3;
    for step in 0..STEPS {
        let s = step as f32 / STEPS as f32;
        // The bend runs up the flame: noise sampled along its real height, moving with time.
        let rise = s * height;
        let bend = noise(tongue.seed + tongue.x * 0.03, rise * 0.085 - time * 2.6) - 0.5;
        let middle = tongue.x + tongue.lean * rise + bend * 2. * sway * (rise / tongue.height).powf(1.25);
        let width = girth * (0.95 + 0.85 * s) * (1. - s).powf(1.15);
        let y = px(tongue.foot - rise);
        left[step] = point(px(middle - width), y);
        right[step] = point(px(middle + width), y);
    }
    let bend = noise(tongue.seed + tongue.x * 0.03, height * 0.085 - time * 2.6) - 0.5;
    let tip = point(
        px(tongue.x + tongue.lean * height + bend * 2. * sway * (height / tongue.height).powf(1.25)),
        px(tongue.foot - height),
    );
    let mid = |a: Point<Pixels>, b: Point<Pixels>| point((a.x + b.x) / 2., (a.y + b.y) / 2.);

    path.move_to(left[0]);
    for step in 1..STEPS - 1 {
        path.curve_to(mid(left[step], left[step + 1]), left[step]);
    }
    path.curve_to(tip, left[STEPS - 1]);
    path.curve_to(mid(right[STEPS - 1], right[STEPS - 2]), right[STEPS - 1]);
    for step in (1..STEPS - 1).rev() {
        path.curve_to(mid(right[step], right[step - 1]), right[step]);
    }
    path.line_to(right[0]);
    let belly = point(px(tongue.x), px(tongue.foot + girth * 0.8));
    path.curve_to(left[0], belly);
    path.close();
}

/// The color of a shell at its foot and at its highest tip.
fn shell_colors(u: f32, dark: bool) -> (Hsla, Hsla) {
    // On white a flame is seen by its red and orange edge, on black by its light.
    const DARK: [[f32; 4]; 5] =
        [[0.62, 0.07, 0.02, 0.42], [0.86, 0.19, 0.03, 0.5], [1., 0.42, 0.05, 0.62], [1., 0.72, 0.18, 0.78], [1., 0.96, 0.78, 0.95]];
    const LIGHT: [[f32; 4]; 5] =
        [[0.9, 0.2, 0.05, 0.34], [0.94, 0.27, 0.04, 0.55], [0.99, 0.46, 0.06, 0.7], [1., 0.7, 0.14, 0.85], [1., 0.94, 0.66, 0.95]];
    let ramp = if dark { &DARK } else { &LIGHT };
    let foot = ramp_at(ramp, u);
    // Cooler and thinner towards the tip.
    let mut tip = ramp_at(ramp, (u - 0.28).max(0.));
    tip.a *= if dark { 0.35 } else { 0.5 };
    (foot.into(), tip.into())
}

fn ramp_at(ramp: &[[f32; 4]; 5], u: f32) -> Rgba {
    let at = u.clamp(0., 1.) * 4.;
    let i = (at as usize).min(3);
    let mix = |c: usize| ramp[i][c] + (ramp[i + 1][c] - ramp[i][c]) * (at - i as f32);
    Rgba { r: mix(0), g: mix(1), b: mix(2), a: mix(3) }
}

/// The light the fire throws on what is behind it.
fn paint_glow(bed: &Bed, dark: bool, window: &mut Window) {
    let flicker = 0.78 + 0.44 * noise(bed.time * 5.3, 9.5);
    let power = bed.intensity * flicker;
    let strength = if dark { 1. } else { 0.6 };
    let lit = bed.lit();
    let glow = |r: f32, g: f32, b: f32, a: f32, blur: f32, rise: f32| BoxShadow {
        color: Rgba { r, g, b, a: (a * power * strength).min(1.) }.into(),
        offset: point(px(0.), px(-rise)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    };
    let along = Bounds::new(point(px(bed.right - lit), px(bed.base - bed.half - 3.)), size(px(lit), px(bed.half * 2. + 6.)));
    window.paint_drop_shadows(along, Corners::all(px(bed.half + 3.)), &[glow(0.98, 0.3, 0.04, 0.42, 9., 5.)]);
    let around = Bounds::new(point(px(bed.right - 11.), px(bed.base - 11.)), size(px(22.), px(22.)));
    window.paint_drop_shadows(around, Corners::all(px(11.)), &[glow(1., 0.48, 0.08, 0.6, 12., 6.)]);
}

/// The glowing track: deep red where the fire has just arrived, yellow by the thumb, breathing a little.
fn paint_coal(bed: &Bed, dark: bool, window: &mut Window) {
    let lit = bed.lit();
    if lit < 1. {
        return;
    }
    let breath = 0.85 + 0.15 * noise(bed.time * 2.1, 41.5);
    let arrived = smooth((bed.intensity - 0.5) / 0.5);
    let cool = Rgba { r: if dark { 0.85 } else { 0.92 }, g: 0.2 + 0.1 * breath, b: 0.03, a: arrived };
    let hot = Rgba { r: 1., g: 0.72 * breath, b: 0.24 * breath, a: smooth(bed.intensity * 3.) };
    let bar = Bounds::new(point(px(bed.right - lit), px(bed.base - bed.half)), size(px(lit), px(bed.half * 2.)));
    let glow = linear_gradient(90., linear_color_stop(cool, 0.), linear_color_stop(hot, 1.));
    window.paint_quad(fill(bar, glow).corner_radii(px(bed.half)));
}

/// Sparks torn off the flames: they rise, curl, cool from yellow to red and go out.
fn paint_embers(bed: &Bed, dark: bool, window: &mut Window) {
    for slot in 0..EMBERS {
        let life = 0.9 + 1.1 * hash(slot, 21);
        let clock = bed.time / life + hash(slot, 22) * 11.;
        let (turn, age) = (clock.floor() as i32 as u32, clock.fract());
        let deal = |n: u32| hash(slot.wrapping_mul(6151) ^ turn.wrapping_mul(49_157), n);
        // More of them where the fire is hottest.
        let from = bed.right + 6. - (bed.right - bed.left) * deal(23).powf(2.2);
        let heat = bed.heat(from);
        if deal(24) > 0.75 * heat {
            continue;
        }
        let rise = (14. + 26. * deal(25)) * (1. - (1. - age).powf(1.6));
        let curl = ((age * (1. + deal(26)) + deal(27)) * TAU).sin() * 2.6 * age;
        let drift = (deal(28) - 0.45) * 16. * age;
        let edge = (0.8 + 0.9 * deal(29)) * (1. - 0.45 * age);
        let alpha = smooth(age / 0.12) * (1. - smooth((age - 0.45) / 0.55)) * (0.75 + 0.25 * (bed.time * 23. + slot as f32).sin());
        let (green, blue) = if dark { (0.86 - 0.6 * age, 0.45 - 0.4 * age) } else { (0.55 - 0.4 * age, 0.06) };
        let color = Rgba { r: 1. - 0.12 * age, g: green, b: blue, a: alpha.clamp(0., 1.) };
        let at = point(px(from + curl + drift - edge), px(bed.base - 5. - rise - edge));
        window.paint_quad(fill(Bounds::new(at, size(px(edge * 2.), px(edge * 2.))), Hsla::from(color)).corner_radii(px(edge)));
    }
}

/// 0 below 0, 1 above 1, eased between.
fn smooth(v: f32) -> f32 {
    let v = v.clamp(0., 1.);
    v * v * (3. - 2. * v)
}

/// A number in 0..1 that depends on nothing but `a` and `b`.
fn hash(a: u32, b: u32) -> f32 {
    let mut h = a.wrapping_mul(0x9E37_79B1) ^ b.wrapping_mul(0x85EB_CA77).rotate_left(13);
    h = (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D);
    h = (h ^ (h >> 12)).wrapping_mul(0x297A_2D39);
    ((h ^ (h >> 15)) >> 8) as f32 / (1u32 << 24) as f32
}

/// Smooth noise in 0..1 over the plane.
fn noise(x: f32, y: f32) -> f32 {
    let (cx, cy) = (x.floor(), y.floor());
    let (fx, fy) = (smooth(x - cx), smooth(y - cy));
    let at = |dx: i32, dy: i32| hash((cx as i32).wrapping_add(dx) as u32, (cy as i32).wrapping_add(dy) as u32 ^ 0x5bd1);
    let top = at(0, 0) + (at(1, 0) - at(0, 0)) * fx;
    let bottom = at(0, 1) + (at(1, 1) - at(0, 1)) * fx;
    top + (bottom - top) * fy
}
