//! # mlc-ui-theme — design tokens
//!
//! Dark-first palette inspired by the DeepSeek harness (near-black surfaces,
//! single blue accent) with Discord-like sidebar density. Every UI crate reads
//! colors/sizes ONLY from here: `cx.theme().colors.text`.
//!
//! ```ignore
//! mlc_ui_theme::init(cx);                 // installs Theme::dark() as a Global
//! let t = cx.theme();                     // via ActiveTheme
//! div().bg(t.colors.surface).text_color(t.colors.text)
//! ```

use gpui::{App, Global, Hsla, Pixels, SharedString, px, rgb, rgba};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Appearance {
    Dark,
    Light,
}

#[derive(Clone, Debug)]
pub struct Colors {
    /// Window background (chat area).
    pub background: Hsla,
    /// Sidebar / nav background.
    pub sidebar: Hsla,
    /// Cards, composer, panels.
    pub surface: Hsla,
    /// Popovers, menus, hovered rows.
    pub elevated: Hsla,
    pub hover: Hsla,
    /// Selected row (current channel).
    pub selected: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    /// Brand accent (buttons, active tab underline, links).
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_text: Hsla,
    pub accent_subtle: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub info: Hsla,
    /// Code blocks / tool output.
    pub code_bg: Hsla,
    pub code_text: Hsla,
    pub diff_added_bg: Hsla,
    pub diff_added_text: Hsla,
    pub diff_removed_bg: Hsla,
    pub diff_removed_text: Hsla,
    pub scrollbar: Hsla,
    /// Status dot colors for agents.
    pub status_idle: Hsla,
    pub status_busy: Hsla,
    pub status_waiting: Hsla,
    pub status_error: Hsla,
}

#[derive(Clone, Debug)]
pub struct Metrics {
    pub sidebar_width: Pixels,
    pub right_panel_width: Pixels,
    pub row_height: Pixels,
    pub header_height: Pixels,
    pub radius_sm: Pixels,
    pub radius: Pixels,
    pub radius_lg: Pixels,
    pub gap_xs: Pixels,
    pub gap_sm: Pixels,
    pub gap: Pixels,
    pub gap_lg: Pixels,
    pub text_xs: Pixels,
    pub text_sm: Pixels,
    pub text_base: Pixels,
    pub text_lg: Pixels,
    pub text_xl: Pixels,
}

#[derive(Clone, Debug)]
pub struct Fonts {
    pub ui: SharedString,
    pub mono: SharedString,
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub appearance: Appearance,
    pub colors: Colors,
    pub metrics: Metrics,
    pub fonts: Fonts,
}

impl Global for Theme {}

fn c(hex: u32) -> Hsla { rgb(hex).into() }
fn ca(hex: u32) -> Hsla { rgba(hex).into() }

impl Theme {
    pub fn dark() -> Self {
        Self {
            appearance: Appearance::Dark,
            colors: Colors {
                background: c(0x0f1115),
                sidebar: c(0x131519),
                surface: c(0x1a1d22),
                elevated: c(0x22262c),
                hover: ca(0xffffff0d),
                selected: ca(0x4d6bfe29),
                border: c(0x262a31),
                border_strong: c(0x353a43),
                text: c(0xe6e8eb),
                text_muted: c(0x9aa0a9),
                text_faint: c(0x5f6670),
                accent: c(0x4d6bfe),
                accent_hover: c(0x6680ff),
                accent_text: c(0xffffff),
                accent_subtle: ca(0x4d6bfe1f),
                success: c(0x3fb950),
                warning: c(0xd29922),
                danger: c(0xf2555a),
                info: c(0x58a6ff),
                code_bg: c(0x0b0d10),
                code_text: c(0xd6d9de),
                diff_added_bg: ca(0x3fb95026),
                diff_added_text: c(0x7ee787),
                diff_removed_bg: ca(0xf2555a26),
                diff_removed_text: c(0xff9a9e),
                scrollbar: ca(0xffffff1f),
                status_idle: c(0x5f6670),
                status_busy: c(0x4d6bfe),
                status_waiting: c(0xd29922),
                status_error: c(0xf2555a),
            },
            metrics: Metrics::default(),
            fonts: Fonts::default(),
        }
    }

    pub fn light() -> Self {
        Self {
            appearance: Appearance::Light,
            colors: Colors {
                background: c(0xffffff),
                sidebar: c(0xf5f6f8),
                surface: c(0xf7f8fa),
                elevated: c(0xffffff),
                hover: ca(0x0000000a),
                selected: ca(0x4d6bfe1f),
                border: c(0xe3e5e8),
                border_strong: c(0xcfd3d8),
                text: c(0x1b1e23),
                text_muted: c(0x5c636e),
                text_faint: c(0x9aa0a9),
                accent: c(0x4d6bfe),
                accent_hover: c(0x3a58ea),
                accent_text: c(0xffffff),
                accent_subtle: ca(0x4d6bfe14),
                success: c(0x1a7f37),
                warning: c(0x9a6700),
                danger: c(0xcf222e),
                info: c(0x0969da),
                code_bg: c(0xf3f4f6),
                code_text: c(0x1b1e23),
                diff_added_bg: ca(0x1a7f371f),
                diff_added_text: c(0x1a7f37),
                diff_removed_bg: ca(0xcf222e1f),
                diff_removed_text: c(0xcf222e),
                scrollbar: ca(0x00000026),
                status_idle: c(0x9aa0a9),
                status_busy: c(0x4d6bfe),
                status_waiting: c(0x9a6700),
                status_error: c(0xcf222e),
            },
            metrics: Metrics::default(),
            fonts: Fonts::default(),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            sidebar_width: px(264.),
            right_panel_width: px(380.),
            row_height: px(30.),
            header_height: px(48.),
            radius_sm: px(4.),
            radius: px(8.),
            radius_lg: px(14.),
            gap_xs: px(2.),
            gap_sm: px(4.),
            gap: px(8.),
            gap_lg: px(16.),
            text_xs: px(11.),
            text_sm: px(12.5),
            text_base: px(14.),
            text_lg: px(16.),
            text_xl: px(20.),
        }
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self { ui: ".SystemUIFont".into(), mono: "Menlo".into() }
    }
}

/// Access the active theme from any `App`/`Context`/`Window` holder.
pub trait ActiveTheme {
    fn theme(&self) -> &Theme;
}

impl ActiveTheme for App {
    fn theme(&self) -> &Theme { self.global::<Theme>() }
}

/// Install the dark theme (call once at startup).
pub fn init(cx: &mut App) {
    cx.set_global(Theme::dark());
}

/// Switch appearance at runtime; callers should `cx.refresh_windows()`.
pub fn set_appearance(appearance: Appearance, cx: &mut App) {
    cx.set_global(match appearance {
        Appearance::Dark => Theme::dark(),
        Appearance::Light => Theme::light(),
    });
}

/// Deterministic color for avatars/agents from a string (e.g. agent name).
pub fn color_for(key: &str) -> Hsla {
    let mut h: u32 = 2166136261;
    for b in key.bytes() { h = (h ^ b as u32).wrapping_mul(16777619); }
    gpui::hsla((h % 360) as f32 / 360., 0.55, 0.58, 1.0)
}
