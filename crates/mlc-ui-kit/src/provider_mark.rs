//! One mark per provider (docs/specs/providers.md §13). **Owner: package L2 (`provider-mark`).**
//!
//! Resolution, in this order: a Phosphor logo glyph when Phosphor has one for the provider (`icons::X_LOGO` for xAI,
//! `OPENAI_LOGO`, `GOOGLE_LOGO`, `META_LOGO`, `AMAZON_LOGO`; the claude CLI keeps the quill) -> a vendored SVG
//! (`mlc_ui_theme::provider_logos::logo_path`) -> a monogram badge (first letter of the name on a tint derived from
//! the key). The kit knows no protocol types: callers pass `ProviderId::mark_key()` and `ProviderId::display_name()`.
//! Every place that draws a provider goes through here; do not write another `match` on the provider.

use gpui::{AnyElement, App, FontWeight, Hsla, Pixels, div, prelude::*, px, svg};
use mlc_ui_theme::{ActiveTheme, Appearance, color_for, icons};

/// How a glyph mark is tinted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tint {
    /// The theme's text color: the logos that are monochrome by design.
    Text,
    /// A named brand color of `mlc_ui_theme::color_for`.
    Brand(&'static str),
    /// The theme's info color: the generic marks.
    Info,
}

/// What a key resolves to, before anything is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolved {
    Glyph(&'static str, Tint),
    Svg(&'static str),
    Monogram,
}

fn resolve(key: &str) -> Resolved {
    match key {
        "xai" | "grok-cli" => Resolved::Glyph(icons::X_LOGO, Tint::Brand("Bolt")),
        "chatgpt" | "openai" => Resolved::Glyph(icons::OPENAI_LOGO, Tint::Text),
        "google" | "google-ai-studio" | "google-vertex" | "google-cloud" | "google-adk" => Resolved::Glyph(icons::GOOGLE_LOGO, Tint::Text),
        "meta" => Resolved::Glyph(icons::META_LOGO, Tint::Text),
        "amazon" | "amazon-bedrock" | "amazon-nova" => Resolved::Glyph(icons::AMAZON_LOGO, Tint::Text),
        "claude-code" | "anthropic" => Resolved::Glyph(icons::QUILL, Tint::Brand("Quill")),
        // A fork reads as "routes to many".
        "openrouter" => Resolved::Glyph(icons::FORK, Tint::Info),
        "custom" => Resolved::Glyph(icons::IRIS, Tint::Info),
        _ => match mlc_ui_theme::provider_logos::logo_path(key) {
            Some(path) => Resolved::Svg(path),
            None => Resolved::Monogram,
        },
    }
}

/// The brand tints are pastels made for the dark theme; on the light canvas they would fall under 3:1, so they darken.
fn for_theme(tint: Hsla, appearance: Appearance) -> Hsla {
    match appearance {
        Appearance::Dark => tint,
        Appearance::Light => Hsla { l: tint.l * 0.68, s: (tint.s * 1.1).min(1.), ..tint },
    }
}

/// Draw the mark of the provider known by `key` (a `mark_key`) and `name`, `size` pixels square.
pub fn provider_mark(key: &str, name: &str, size: Pixels, cx: &App) -> AnyElement {
    let frame = || div().flex().flex_none().items_center().justify_center().size(size);
    let (colors, appearance) = (&cx.theme().colors, cx.theme().appearance);
    match resolve(key) {
        Resolved::Glyph(glyph, tint) => {
            let color: Hsla = match tint {
                Tint::Text => colors.text,
                Tint::Brand(name) => for_theme(color_for(name), appearance),
                Tint::Info => colors.info,
            };
            frame()
                .font_family(icons::FONT)
                .font_weight(FontWeight::NORMAL)
                .text_size(size)
                .line_height(size)
                .text_color(color)
                .child(glyph)
                .into_any_element()
        }
        // A single-color mask: the theme's text color keeps it legible in light and dark.
        Resolved::Svg(path) => frame().child(svg().path(path).size(size * 0.9).text_color(colors.text)).into_any_element(),
        Resolved::Monogram => {
            let letter = name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
            let tint = for_theme(color_for(key), appearance);
            frame()
                .rounded((size * 0.25).max(px(3.)))
                .bg(tint.opacity(0.18))
                .text_color(tint)
                .text_size(size * 0.62)
                .line_height(size)
                .font_weight(FontWeight::SEMIBOLD)
                .child(letter)
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xai_is_the_x_logo_never_the_bolt() {
        assert_eq!(resolve("xai"), Resolved::Glyph(icons::X_LOGO, Tint::Brand("Bolt")));
        for key in ["xai", "grok-cli", "chatgpt", "openai", "google-vertex", "google-cloud", "google-adk", "meta", "amazon-bedrock", "claude-code", "openrouter", "custom"] {
            assert!(!matches!(resolve(key), Resolved::Glyph(g, _) if g == icons::BOLT), "{key} is drawn with the bolt");
        }
    }

    #[test]
    fn the_google_sign_in_rows_use_the_google_logo() {
        for key in ["google-cloud", "google-adk"] {
            assert_eq!(resolve(key), Resolved::Glyph(icons::GOOGLE_LOGO, Tint::Text), "{key}");
        }
    }

    #[test]
    fn an_unknown_key_falls_through_to_the_monogram() {
        assert_eq!(resolve("no-such-provider-zz"), Resolved::Monogram);
        assert_eq!(resolve(""), Resolved::Monogram);
    }
}
