//! One mark per provider (docs/specs/providers.md §13). **Owner: package L2 (`provider-mark`).**
//!
//! Resolution, in this order: a Phosphor logo glyph when Phosphor has one for the provider (`icons::X_LOGO` for xAI,
//! `OPENAI_LOGO`, `GOOGLE_LOGO`, `META_LOGO`, `AMAZON_LOGO`; the claude CLI keeps the quill) -> a vendored SVG
//! (`mlc_ui_theme::provider_logos::logo_path`) -> a monogram badge (first letter of the name on a tint derived from
//! the key). The kit knows no protocol types: callers pass `ProviderId::mark_key()` and `ProviderId::display_name()`.
//! Phase-0 state: the monogram only.

use gpui::{div, prelude::*, px, AnyElement, App, Pixels};

/// Draw the mark of the provider known by `key` (a `mark_key`) and `name`, `size` pixels square.
pub fn provider_mark(key: &str, name: &str, size: Pixels, _cx: &App) -> AnyElement {
    let letter = name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
    let tint = mlc_ui_theme::color_for(key);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(size)
        .rounded(px(5.))
        .bg(tint.opacity(0.18))
        .text_color(tint)
        .text_size(size * 0.55)
        .child(letter)
        .into_any_element()
}
