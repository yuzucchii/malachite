//! Book colours, all derived from the active theme (no fixed palette): a skill's state picks a tone, the tone is a
//! theme colour mixed into the theme's `elevated` surface, and four shades make the spine (light edge, body, shadow
//! side, hairline). Pure functions of `(Theme, SkillView)`: unit-tested without a window.

use super::model::{Risk, SkillState, SkillView};
use gpui::{Hsla, Rgba, hsla};
use mlc_ui_theme::{Appearance, Theme};

/// `a` mixed `t` of the way towards `b` in sRGB (alpha too).
pub fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (Rgba::from(a), Rgba::from(b));
    Rgba { r: a.r + (b.r - a.r) * t, g: a.g + (b.g - a.g) * t, b: a.b + (b.b - a.b) * t, a: a.a + (b.a - a.a) * t }.into()
}
pub fn white(a: f32) -> Hsla {
    hsla(0., 0., 1., a)
}
pub fn black(a: f32) -> Hsla {
    hsla(0., 0., 0., a)
}

/// What colours a book. State decides, never the skill's own taste, except among the neutral tints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Not loaded (installed, scanned, planning, waiting): a neutral book with one of five faint tints.
    Plain(u8),
    /// Loaded: the theme's success green.
    Loaded,
    /// Blocked or harmful: the theme's danger red.
    Danger,
    /// Denied: muted grey.
    Denied,
}

pub const PLAIN_TINTS: u8 = 5;

pub fn tone_of(sk: &SkillView, seed: u32) -> Tone {
    if sk.state == SkillState::Blocked || sk.risk == Risk::Harmful {
        Tone::Danger
    } else if sk.state == SkillState::Denied {
        Tone::Denied
    } else if sk.state == SkillState::Loaded {
        Tone::Loaded
    } else {
        Tone::Plain((seed % PLAIN_TINTS as u32) as u8)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BookColors {
    /// Left, lit edge of the spine gradient.
    pub lit: Hsla,
    /// Right, shaded side.
    pub shade: Hsla,
    /// Hairline around the book.
    pub edge: Hsla,
    /// One-pixel highlight inside the left edge.
    pub highlight: Hsla,
    /// Faint head and tail bands.
    pub band: Hsla,
    pub text: Hsla,
    pub glyph: Hsla,
    /// Contact shadow on the ledge.
    pub shadow: Hsla,
}

fn tint(t: &Theme, i: u8) -> Hsla {
    let p = t.channel_palette(); // red orange yellow green teal sky blue purple pink
    match i {
        0 => p[5].1,
        1 => p[6].1,
        2 => p[7].1,
        3 => p[8].1,
        _ => t.colors.text_faint,
    }
}

pub fn colors(t: &Theme, tone: Tone) -> BookColors {
    let c = &t.colors;
    let dark = t.appearance == Appearance::Dark;
    let (body, glyph, text) = match tone {
        Tone::Plain(i) => (mix(c.elevated, tint(t, i), if dark { 0.17 } else { 0.20 }), c.text_muted, c.text),
        Tone::Loaded => (mix(c.elevated, c.success, if dark { 0.34 } else { 0.30 }), mix(c.text, c.success, 0.30), c.text),
        Tone::Danger => (mix(c.elevated, c.danger, if dark { 0.34 } else { 0.28 }), mix(c.text, c.danger, 0.30), c.text),
        Tone::Denied => {
            let muted = if dark { c.text_faint } else { mix(c.text_muted, c.text, 0.35) };
            (mix(c.surface, c.text_faint, if dark { 0.08 } else { 0.14 }), muted, muted)
        }
    };
    BookColors {
        lit: mix(body, white(1.), if dark { 0.07 } else { 0.45 }),
        shade: mix(body, black(1.), if dark { 0.20 } else { 0.08 }),
        edge: mix(body, if dark { white(1.) } else { black(1.) }, if dark { 0.20 } else { 0.18 }),
        highlight: white(if dark { 0.16 } else { 0.7 }),
        band: if dark { white(0.06) } else { black(0.06) },
        text,
        glyph,
        shadow: black(if dark { 0.55 } else { 0.20 }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::model::{SkillState as S, SkillView};

    fn lum(c: Hsla) -> f32 {
        let c = Rgba::from(c);
        let l = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * l(c.r) + 0.7152 * l(c.g) + 0.0722 * l(c.b)
    }
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let (a, b) = (lum(a) + 0.05, lum(b) + 0.05);
        a.max(b) / a.min(b)
    }
    fn view(state: S, risk: Risk) -> SkillView {
        SkillView {
            id: "x".into(),
            name: "x".into(),
            description: "".into(),
            state,
            risk,
            source: "".into(),
            commands: vec![],
            findings: vec![],
        }
    }

    #[test]
    fn mix_ends_and_middle() {
        let (a, b) = (hsla(0.1, 0.5, 0.2, 1.), hsla(0.6, 0.4, 0.8, 1.));
        let m = Rgba::from(mix(a, b, 0.));
        let a = Rgba::from(a);
        assert!((m.r - a.r).abs() < 1e-5 && (m.g - a.g).abs() < 1e-5 && (m.b - a.b).abs() < 1e-5);
        let m = Rgba::from(mix(black(1.), white(1.), 0.5));
        assert!((m.r - 0.5).abs() < 1e-3 && (m.a - 1.).abs() < 1e-6);
    }

    #[test]
    fn state_picks_the_tone_and_harm_wins() {
        assert_eq!(tone_of(&view(S::Loaded, Risk::Harmless), 3), Tone::Loaded);
        assert_eq!(tone_of(&view(S::Scanned, Risk::Caution), 7), Tone::Plain(2), "caution is a ribbon, not a colour");
        assert_eq!(tone_of(&view(S::Held, Risk::Harmless), 0), Tone::Plain(0), "waiting is a lock, not a colour");
        assert_eq!(tone_of(&view(S::Blocked, Risk::Harmful), 1), Tone::Danger);
        assert_eq!(tone_of(&view(S::Loaded, Risk::Harmful), 1), Tone::Danger, "an overridden harmful skill still shows red");
        assert_eq!(tone_of(&view(S::Denied, Risk::Caution), 1), Tone::Denied);
    }

    #[test]
    fn titles_read_on_every_tone_in_both_themes() {
        for t in [Theme::dark(), Theme::light()] {
            let mut tones = vec![Tone::Loaded, Tone::Danger, Tone::Denied];
            tones.extend((0..PLAIN_TINTS).map(Tone::Plain));
            for tone in tones {
                let k = colors(&t, tone);
                for side in [k.lit, k.shade] {
                    assert!(contrast(k.text, side) >= 4.5, "{tone:?} text on spine {:?}: {}", t.appearance, contrast(k.text, side));
                    assert!(contrast(k.glyph, side) >= 3.0, "{tone:?} glyph on spine {:?}: {}", t.appearance, contrast(k.glyph, side));
                }
            }
        }
    }

    #[test]
    fn loaded_danger_and_plain_are_told_apart_by_colour() {
        for t in [Theme::dark(), Theme::light()] {
            let body = |tone| Rgba::from(colors(&t, tone).lit);
            let d = |a: Rgba, b: Rgba| ((a.r - b.r).powi(2) + (a.g - b.g).powi(2) + (a.b - b.b).powi(2)).sqrt() * 255.;
            for i in 0..PLAIN_TINTS {
                assert!(d(body(Tone::Loaded), body(Tone::Plain(i))) > 18., "loaded vs plain {i} in {:?}", t.appearance);
                assert!(d(body(Tone::Danger), body(Tone::Plain(i))) > 18., "danger vs plain {i} in {:?}", t.appearance);
            }
            assert!(d(body(Tone::Loaded), body(Tone::Danger)) > 25., "{}", d(body(Tone::Loaded), body(Tone::Danger)));
        }
    }
}
