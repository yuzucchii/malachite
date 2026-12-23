//! The colours of the terminal: the sixteen of the shell in the tones of the theme, the 256 of xterm, and any other.
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui::{Hsla, Rgba, rgb};
use mlc_ui_theme::{Appearance, Theme};

const DARK: [u32; 16] = [
    0x3a3a37, 0xe5786d, 0x8fbf7f, 0xe0b25c, 0x74aaff, 0xc79bdb, 0x6fc3c0, 0xd6d4cc, //
    0x85837a, 0xf0938a, 0xa8d498, 0xf0ca7c, 0x97c0ff, 0xd9b6ea, 0x8fd9d5, 0xfaf9f5,
];
/// "White" is a grey that can be read on white.
const LIGHT: [u32; 16] = [
    0x2a2925, 0xb3372b, 0x3d7a35, 0x8a6200, 0x2459bf, 0x8a3fa0, 0x1a7475, 0x5e5c54, //
    0x75736a, 0xc9483b, 0x4b8f42, 0x9c7210, 0x2f6fe8, 0x9f52b5, 0x23888a, 0x1f1e1b,
];

fn hex(c: Rgb) -> Hsla { rgb(u32::from(c.r) << 16 | u32::from(c.g) << 8 | u32::from(c.b)).into() }

/// A colour as a program asked for it: `overrides` is what it changed itself.
pub(super) fn resolve(color: Color, theme: &Theme, overrides: &Colors) -> Hsla {
    match color {
        Color::Spec(c) => hex(c),
        Color::Indexed(ix) => overrides[ix as usize].map_or_else(|| indexed(ix, theme), hex),
        Color::Named(name) => overrides[name].map_or_else(|| named(name, theme), hex),
    }
}

fn named(name: NamedColor, theme: &Theme) -> Hsla {
    let c = &theme.colors;
    match name {
        NamedColor::Background => c.background,
        NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::Cursor => c.text,
        NamedColor::DimForeground => c.text_muted,
        // The dim ones follow the bright foreground: each is its colour, softer.
        name if name as usize >= NamedColor::DimBlack as usize => indexed((name as usize - NamedColor::DimBlack as usize) as u8, theme).opacity(0.7),
        name => indexed(name as usize as u8, theme),
    }
}

fn indexed(ix: u8, theme: &Theme) -> Hsla {
    let own = if theme.appearance == Appearance::Dark { &DARK } else { &LIGHT };
    let level = |n: u8| if n == 0 { 0 } else { u32::from(n) * 40 + 55 };
    rgb(match ix {
        0..16 => own[ix as usize],
        16..232 => {
            let n = ix - 16;
            level(n / 36) << 16 | level(n / 6 % 6) << 8 | level(n % 6)
        }
        _ => (u32::from(ix - 232) * 10 + 8) * 0x010101,
    })
    .into()
}

/// The answer to a program that asks for a colour.
pub(super) fn answer(ix: usize, theme: &Theme, overrides: &Colors) -> Option<Rgb> {
    let color = match ix {
        0..256 => overrides[ix].map_or_else(|| indexed(ix as u8, theme), hex),
        _ if ix == NamedColor::Background as usize => theme.colors.background,
        _ if ix == NamedColor::Foreground as usize || ix == NamedColor::Cursor as usize => theme.colors.text,
        _ => return None,
    };
    let c = Rgba::from(color);
    let byte = |v: f32| (v * 255.).round() as u8;
    Some(Rgb { r: byte(c.r), g: byte(c.g), b: byte(c.b) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_of_every_kind() {
        let theme = Theme::dark();
        let mut own = Colors::default();
        let rgb_of = |c: Color, own: &Colors| {
            let c = Rgba::from(resolve(c, &theme, own));
            [c.r, c.g, c.b].map(|v| (v * 255.).round() as u8)
        };
        assert_eq!(rgb_of(Color::Named(NamedColor::Red), &own), [0xe5, 0x78, 0x6d]);
        assert_eq!(rgb_of(Color::Indexed(196), &own), [255, 0, 0]);
        assert_eq!(rgb_of(Color::Indexed(255), &own), [238, 238, 238]);
        assert_eq!(rgb_of(Color::Spec(Rgb { r: 1, g: 2, b: 3 }), &own), [1, 2, 3]);
        own[NamedColor::Red] = Some(Rgb { r: 9, g: 9, b: 9 });
        assert_eq!(rgb_of(Color::Named(NamedColor::Red), &own), [9, 9, 9]);
        assert_eq!(resolve(Color::Named(NamedColor::Background), &theme, &own), theme.colors.background);
        assert!(resolve(Color::Named(NamedColor::DimWhite), &theme, &own).a < 1.);
        assert_eq!(answer(NamedColor::Background as usize, &theme, &own), Some(Rgb { r: 0x1b, g: 0x1b, b: 0x19 }));
    }
}
