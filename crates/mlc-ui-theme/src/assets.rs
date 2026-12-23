//! Embedded fonts and brand assets. Sub-zero stages only the `malachite-ui` binary
//! (`ui/builds/<id>/malachite-ui`), so nothing may be read from disk at runtime: everything here is
//! `include_bytes!`. Files live in `crates/mlc-ui-theme/assets/` (licenses in `assets/licenses/`).
//!
//! * [`load_fonts`] registers Geist, Geist Mono and Phosphor with the text system ([`crate::init`]
//!   calls it, once per `App`).
//! * [`Assets`] serves the brand marks to `svg().path(..)` / `img(..)`. Install it with
//!   `gpui_platform::application().with_assets(mlc_ui_theme::assets::Assets)`. Without it (tests,
//!   demos) those elements paint nothing.
use std::borrow::Cow;

use gpui::{App, AssetSource, Global, SharedString};

/// Geist Regular (400). Family "Geist".
pub const GEIST_REGULAR: &[u8] = include_bytes!("../assets/fonts/Geist-Regular.ttf");
/// Geist Medium (500). Typographic family "Geist", so `FontWeight::MEDIUM` picks it.
pub const GEIST_MEDIUM: &[u8] = include_bytes!("../assets/fonts/Geist-Medium.ttf");
/// Geist SemiBold (600). Typographic family "Geist"; `SEMIBOLD` and `BOLD` resolve to it.
pub const GEIST_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Geist-SemiBold.ttf");
/// Geist Mono Regular. Family "Geist Mono".
pub const GEIST_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/GeistMono-Regular.ttf");
/// Phosphor Regular 2.1.2 icon font (PUA code points, see [`crate::icons`]). Family "Phosphor".
pub const PHOSPHOR: &[u8] = include_bytes!("../assets/fonts/Phosphor.ttf");

/// Every embedded font, in registration order (about 1 MB).
pub const FONTS: [&[u8]; 5] = [GEIST_REGULAR, GEIST_MEDIUM, GEIST_SEMIBOLD, GEIST_MONO_REGULAR, PHOSPHOR];

/// The font licenses as `(font, license text)`. The SIL OFL requires the license to accompany the
/// fonts; embedding it keeps it inside every binary that embeds them (an "About / Licenses" view
/// can show it).
pub const LICENSES: [(&str, &str); 3] = [
    ("Geist", include_str!("../assets/licenses/OFL-Geist.txt")),
    ("Geist Mono", include_str!("../assets/licenses/OFL-Geist-Mono.txt")),
    ("Phosphor Icons", include_str!("../assets/licenses/Phosphor-LICENSE")),
];

/// 512×512 RGBA app icon (PNG), e.g. for a runtime Dock icon. Also served as `brand/icon-512.png`.
pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/brand/icon-512.png");

/// Blue mark (the titlebar brand). Single-color, so `svg().text_color(..)` recolors it.
pub const MARK_SVG: &[u8] = include_bytes!("../assets/brand/mark-blue.svg");

/// Paths served by [`Assets`]. `mark.svg` is the path the titlebar uses.
const FILES: [(&str, &[u8]); 9] = [
    ("mark.svg", MARK_SVG),
    ("brand/mark.svg", MARK_SVG),
    ("brand/mark-blue.svg", MARK_SVG),
    ("brand/mark-white.svg", include_bytes!("../assets/brand/mark-white.svg")),
    ("brand/mark-black.svg", include_bytes!("../assets/brand/mark-black.svg")),
    ("brand/logo-dark.svg", include_bytes!("../assets/brand/logo-dark.svg")),
    ("brand/logo-light.svg", include_bytes!("../assets/brand/logo-light.svg")),
    ("brand/logo-negative.svg", include_bytes!("../assets/brand/logo-negative.svg")),
    ("brand/icon-512.png", APP_ICON_PNG),
];

struct FontsLoaded;
impl Global for FontsLoaded {}

/// Register the embedded fonts with the text system, once per `App` (later calls are no-ops).
/// Never panics: a failure is logged and text falls back to the platform's font stack (icons then
/// render as missing glyphs). In `#[gpui::test]` the text system is a no-op, so this costs nothing.
pub fn load_fonts(cx: &mut App) {
    if cx.has_global::<FontsLoaded>() {
        return;
    }
    cx.set_global(FontsLoaded);
    let fonts = FONTS.iter().map(|bytes| Cow::Borrowed(*bytes)).collect();
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        tracing::warn!("embedded fonts failed to load: {error:#}");
    }
}

/// Brand assets for `svg().path(..)` / `img(..)`: `mark.svg`, `brand/mark-{blue,white,black}.svg`,
/// `brand/logo-{dark,light,negative}.svg`, `brand/icon-512.png`.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if let Some(stem) = path.strip_prefix("providers/").and_then(|p| p.strip_suffix(".svg")) {
            return Ok(crate::provider_logos::LOGOS.iter().find(|(s, _)| *s == stem).map(|(_, bytes)| Cow::Borrowed(*bytes)));
        }
        Ok(FILES.iter().find(|(name, _)| *name == path).map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let logos = crate::provider_logos::LOGOS.iter().map(|(stem, _)| format!("providers/{stem}.svg"));
        let brand = FILES.iter().map(|(name, _)| (*name).to_string());
        Ok(brand.chain(logos).filter(|name| name.starts_with(path)).map(SharedString::from).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActiveTheme;

    #[test]
    fn assets_serve_the_brand_files() {
        let mark = Assets.load("mark.svg").unwrap().expect("mark.svg");
        assert!(mark.starts_with(b"<svg"));
        assert!(Assets.load("nope.svg").unwrap().is_none());
        let all = Assets.list("").unwrap();
        assert_eq!(all.len(), FILES.len() + crate::provider_logos::LOGOS.len());
        for path in &all {
            let bytes = Assets.load(path).unwrap().unwrap_or_else(|| panic!("{path} listed but not served"));
            assert!(!bytes.is_empty(), "{path}");
        }
        assert!(Assets.load("providers/zai.svg").unwrap().is_some());
        let brand = Assets.list("brand/").unwrap();
        assert!(!brand.iter().any(|p| p == "mark.svg") && brand.iter().any(|p| p == "brand/logo-dark.svg"));
        assert!(APP_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));
        for (font, text) in LICENSES {
            assert!(text.len() > 500, "{font} license looks truncated");
        }
    }

    #[test]
    fn fonts_are_truetype() {
        for bytes in FONTS {
            assert_eq!(&bytes[..4], b"\x00\x01\x00\x00");
        }
    }

    /// The real Core Text system accepts the embedded data under the families `Fonts::default()`
    /// names, Geist's weights join one family, and every icon constant has a Phosphor glyph.
    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_fonts_resolve_by_family_and_cover_every_icon() {
        use gpui::{Font, FontWeight, font};
        let text = gpui_platform::current_text_system();
        text.add_fonts(FONTS.iter().map(|bytes| Cow::Borrowed(*bytes)).collect()).unwrap();
        let names = text.all_font_names();
        for family in ["Geist", "Geist Mono", crate::icons::FONT] {
            assert!(names.iter().any(|n| n == family), "{family} not registered");
        }
        let fonts = crate::Fonts::default();
        let weight = |weight| text.font_id(&Font { weight, ..font(fonts.ui.clone()) }).unwrap();
        let (regular, medium, semibold) = (weight(FontWeight::NORMAL), weight(FontWeight::MEDIUM), weight(FontWeight::SEMIBOLD));
        assert!(regular != medium && medium != semibold && regular != semibold, "Geist weights collapsed");
        text.font_id(&font(fonts.mono.clone())).unwrap();
        let phosphor = text.font_id(&font(crate::icons::FONT)).unwrap();
        for (name, glyph) in crate::icons::all() {
            let ch = glyph.chars().next().unwrap();
            assert!(text.glyph_for_char(phosphor, ch).is_some(), "icons::{name} ({:x}) is not in Phosphor", ch as u32);
        }
        for (name, glyph) in crate::icons::CHANNEL_ICONS {
            let ch = glyph.chars().next().unwrap();
            assert!(text.glyph_for_char(phosphor, ch).is_some(), "channel icon {name} ({:x}) is not in Phosphor", ch as u32);
        }
    }

    #[gpui::test]
    fn load_fonts_is_idempotent(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert!(!cx.has_global::<FontsLoaded>());
            crate::init(cx);
            assert!(cx.has_global::<FontsLoaded>());
            crate::init(cx);
            load_fonts(cx);
            assert!(cx.has_global::<FontsLoaded>());
            assert_eq!(cx.theme().fonts.ui.as_ref(), "Geist");
        });
    }
}
