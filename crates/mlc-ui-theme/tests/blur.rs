//! Translucency must never cost legibility: contrast is recomputed here from the theme colors at the
//! lowest opacities a theme accepts, against the worst desktop that can sit behind the window.
use gpui::{Hsla, Rgba, WindowBackgroundAppearance};
use mlc_ui_theme::{Appearance, Theme, Translucency};

const MIN_CONTRAST: f32 = 4.5;

fn rgb(c: Hsla) -> [f32; 3] {
    let c = Rgba::from(c);
    [c.r, c.g, c.b]
}

/// `top` (with its alpha) painted over the opaque `under`. Blending is in sRGB space, like the compositor.
fn over(top: Hsla, under: [f32; 3]) -> [f32; 3] {
    let t = rgb(top);
    [0, 1, 2].map(|i| t[i] * top.a + under[i] * (1. - top.a))
}

fn luminance(c: [f32; 3]) -> f32 {
    let lin = |v: f32| if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
}

fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The least legible backdrop: the opposite of the theme.
fn worst_desktop(appearance: Appearance) -> [f32; 3] {
    match appearance {
        Appearance::Dark => [1.; 3],
        Appearance::Light => [0.; 3],
    }
}

fn at_floor(appearance: Appearance) -> Theme {
    let theme = match appearance {
        Appearance::Dark => Theme::dark(),
        Appearance::Light => Theme::light(),
    };
    // Below the floor on purpose: it has to be clamped.
    theme.with_translucency(Translucency { window: 0.0, widget: 0.0, blur: true }, false)
}

#[test]
fn text_keeps_contrast_at_the_lowest_opacity_in_every_theme() {
    for appearance in [Appearance::Dark, Appearance::Light] {
        let solid = match appearance {
            Appearance::Dark => Theme::dark(),
            Appearance::Light => Theme::light(),
        };
        let t = at_floor(appearance);
        let floors = Translucency::floors(appearance);
        assert_eq!((t.translucency.window, t.translucency.widget), (floors.window, floors.widget), "{appearance:?} clamps to its floor");
        let frame = over(t.frame(false), worst_desktop(appearance));
        // Dialogs sit on a dimmed copy of everything above (the black shade of `shade_for`), with their own
        // translucent card on top.
        let dim = mlc_ui_theme::shade_for(10, false) + 0.12;
        let dimmed = |stack: [f32; 3]| stack.map(|v| v * (1. - dim));
        for (name, surface) in [("background", t.colors.background), ("sidebar", t.colors.sidebar)] {
            let pane = over(surface, frame);
            let dialog = over(surface, dimmed(pane));
            for (tier, text, solid_text, solid_surface) in [
                ("text", t.colors.text, solid.colors.text, if name == "background" { solid.colors.background } else { solid.colors.sidebar }),
                ("text_muted", t.colors.text_muted, solid.colors.text_muted, if name == "background" { solid.colors.background } else { solid.colors.sidebar }),
                ("text_faint", t.colors.text_faint, solid.colors.text_faint, if name == "background" { solid.colors.background } else { solid.colors.sidebar }),
            ] {
                // A tier that is already below 4.5:1 on the solid theme is not made worse by a
                // regression check here (light `text_faint` is a decorative tier).
                if contrast(rgb(solid_text), rgb(solid_surface)) < MIN_CONTRAST {
                    continue;
                }
                // Dialog and Settings cards are painted with `background`, never `sidebar`.
                for (layer, backdrop) in [("pane", Some(pane)), ("dialog", (name == "background").then_some(dialog))] {
                    let Some(backdrop) = backdrop else { continue };
                    let ratio = contrast(rgb(text), backdrop);
                    assert!(ratio >= MIN_CONTRAST, "{appearance:?} {tier} on translucent {name} ({layer}): {ratio:.2}:1");
                }
            }
        }
    }
}

#[test]
fn reduce_effects_forces_opaque() {
    for theme in [Theme::dark(), Theme::light()] {
        let wish = Translucency { window: 0.6, widget: 0.6, blur: true };
        let reduced = theme.clone().with_translucency(wish, true);
        assert_eq!(reduced.colors.background.a, 1.);
        assert_eq!(reduced.colors.sidebar.a, 1.);
        assert_eq!(reduced.frame(false).a, 1., "the frame is solid too");
        assert_eq!(wish.window_background(true), WindowBackgroundAppearance::Opaque);
        // ...and it comes back when the setting is turned off again (alpha is set, not multiplied).
        let back = reduced.with_translucency(wish, false);
        assert_eq!(back.colors.background.a, 0.6_f32.max(Translucency::floors(back.appearance).widget));
    }
}

#[test]
fn defaults_are_conservative_and_blurred() {
    let dark = Translucency::default_for(Appearance::Dark);
    let light = Translucency::default_for(Appearance::Light);
    assert_eq!((dark.widget, light.widget), (0.78, 0.82));
    assert!(dark.blur && light.blur);
    assert_eq!(dark.window_background(false), WindowBackgroundAppearance::Blurred);
    assert_eq!(Translucency { blur: false, ..dark }.window_background(false), WindowBackgroundAppearance::Transparent);
    // The defaults are inside their own floors, so they are applied as written.
    for appearance in [Appearance::Dark, Appearance::Light] {
        let d = Translucency::default_for(appearance);
        assert_eq!(d.clamped(appearance), d);
    }
    // Themes built by the crates that only read colors stay solid until the app applies the choice.
    assert_eq!(Theme::dark().colors.background.a, 1.);
    let applied = Theme::dark().with_translucency(dark, false);
    assert_eq!((applied.colors.background.a, applied.colors.sidebar.a), (0.78, 0.78));
    assert_eq!(applied.colors.surface.a, 1., "cards and menus stay opaque");
    assert_eq!(applied.colors.elevated.a, 1., "popovers stay opaque");
}

#[test]
fn bad_saved_values_never_panic_or_escape_the_range() {
    let wild = Translucency { window: f32::NAN, widget: f32::INFINITY, blur: false };
    let fixed = wild.clamped(Appearance::Dark);
    let d = Translucency::default_for(Appearance::Dark);
    assert_eq!((fixed.window, fixed.widget), (d.window, d.widget), "non-finite values fall back to the default");
    let low = Translucency { window: -5., widget: 9., blur: true }.clamped(Appearance::Light);
    assert_eq!(low.window, Translucency::floors(Appearance::Light).window);
    assert_eq!(low.widget, 1.);
}
