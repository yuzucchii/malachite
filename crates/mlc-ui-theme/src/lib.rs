//! # mlc-ui-theme — design tokens
//!
//! Warm grey surfaces, one blue accent and embedded Geist / Geist Mono / Phosphor fonts shared
//! across all widgets. Every UI crate reads colors and sizes only from here: `cx.theme().colors.text`.
//!
//! ```ignore
//! mlc_ui_theme::init(cx);                 // registers the embedded fonts, installs Theme::dark()
//! let t = cx.theme();                     // via ActiveTheme
//! div().font(t.ui_font())                 // on every render root (window, tooltip, drag preview)
//!     .bg(t.colors.surface).text_color(t.colors.text)
//! ```
//!
//! * [`icons`] are Phosphor Regular code points. They render only in the `Phosphor` family:
//!   components set it themselves, and plain strings resolve it through the fallback that
//!   [`Theme::ui_font`] carries. So set `.font(cx.theme().ui_font())` on every render root.
//!   `Styled::font` also resets weight and style, so use it on roots only; nested elements
//!   inherit the fallback (or set `text_style().font_fallbacks = Some(icon_fallbacks())`).
//! * [`assets`] embeds the fonts and the brand marks (`include_bytes!`): sub-zero stages only the
//!   binary, nothing is read from disk. [`init`] loads the fonts once per `App`.
//! * [`keys::label`] spells shortcuts in the platform's notation ("⌘⇧P" on macOS).
//! * [`frost`] dims (and, with the `frost-blur` feature, blurs) the window under a popup, [`backdrop`] also blocks it; [`Translucency`]
//!   makes the pane surfaces see-through over the window vibrancy (the module doc of `frost` has the why).
//! * [`Theme::desktop_for`] applies zoom and high contrast; [`Theme::frame`] tints the window frame
//!   over the OS blur.

pub mod assets;
pub mod icons;
pub mod keys;
pub mod provider_logos;
/// Reference geometry for the command palette, widget browser and forms.
pub const DIALOG_WIDTH: f32 = 640.;
pub const DIALOG_HEIGHT: f32 = 512.;
/// The reference dialog size, shrunk to keep a 16 px margin inside small viewports.
pub fn dialog_bounds(viewport: gpui::Size<Pixels>) -> gpui::Size<Pixels> {
    gpui::size(
        px(DIALOG_WIDTH).min((viewport.width - px(32.)).max(px(1.))),
        px(DIALOG_HEIGHT).min((viewport.height - px(32.)).max(px(1.))),
    )
}
mod frost;
pub use frost::{Floors, ReduceEffects, Translucency, backdrop, frost, refresh_surfaces, shade_for};

use gpui::{App, Global, Hsla, Pixels, SharedString, px, rgb, rgba};
use std::sync::atomic::{AtomicU8, Ordering};

/// How rounded corners are drawn. The radius tokens in [`Metrics`] are the same for `Smooth` and
/// `Round`; `Square` keeps corners to [`CornerStyle::SQUARE_MAX`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CornerStyle {
    /// G2 continuous curvature (the iOS "squircle"): the curve eases into the straight edge.
    /// GPUI quads only draw circular arcs, so `mlc_ui_kit::corner` paints these as paths.
    #[default]
    Smooth,
    /// G1 circular arcs: what GPUI draws natively.
    Round,
    /// Square with barely rounded corners.
    Square,
}

impl CornerStyle {
    /// Largest radius `Square` allows, in logical pixels.
    pub const SQUARE_MAX: f32 = 2.;
    pub const ALL: [CornerStyle; 3] = [CornerStyle::Smooth, CornerStyle::Round, CornerStyle::Square];

    /// Stable id used when persisting the choice.
    pub fn id(self) -> &'static str {
        match self {
            CornerStyle::Smooth => "smooth",
            CornerStyle::Round => "round",
            CornerStyle::Square => "square",
        }
    }

    /// Lenient inverse of [`CornerStyle::id`]; anything unknown is `None` (callers keep the default).
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            CornerStyle::Smooth => "Smooth",
            CornerStyle::Round => "Round",
            CornerStyle::Square => "Square",
        }
    }

    /// Resolve a radius token for this style.
    pub fn radius(self, token: Pixels) -> Pixels {
        match self {
            CornerStyle::Smooth | CornerStyle::Round => token,
            CornerStyle::Square => token.min(px(Self::SQUARE_MAX)),
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            CornerStyle::Smooth => 0,
            CornerStyle::Round => 1,
            CornerStyle::Square => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => CornerStyle::Round,
            2 => CornerStyle::Square,
            _ => CornerStyle::Smooth,
        }
    }
}

/// The person's corner choice. A process-wide preference (the UI is one process with one theme
/// global) so that every rebuild of the theme (zoom, contrast, light/dark) keeps it without the
/// callers knowing: [`Theme::dark`] and [`Theme::light`] read it.
static CORNER_STYLE: AtomicU8 = AtomicU8::new(0);

/// The corner style new themes are built with.
pub fn corner_style() -> CornerStyle {
    CornerStyle::from_u8(CORNER_STYLE.load(Ordering::Relaxed))
}

/// Choose the corner style: remembered for later theme rebuilds and applied to the installed
/// theme at once. Callers should `cx.refresh_windows()`.
pub fn set_corner_style(style: CornerStyle, cx: &mut App) {
    CORNER_STYLE.store(style.to_u8(), Ordering::Relaxed);
    if cx.has_global::<Theme>() {
        let mut t = cx.global::<Theme>().clone();
        // Only the radii change; zoomed text sizes and row heights stay as they are.
        let radii = Metrics::default().for_corner(style);
        t.metrics.radius_sm = radii.radius_sm;
        t.metrics.radius = radii.radius;
        t.metrics.radius_lg = radii.radius_lg;
        t.corner = style;
        cx.set_global(t);
    }
}

/// The one colour of the interface: the primary action, links, progress and the mark. Everything else is grey, and a
/// colour otherwise only says a state (done, waiting, failed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Accent {
    /// Malachite's own colour.
    #[default]
    Blue,
    Violet,
    Teal,
    Green,
    Orange,
    Pink,
    /// No colour at all.
    Graphite,
}

impl Accent {
    pub const ALL: [Accent; 7] =
        [Accent::Blue, Accent::Violet, Accent::Teal, Accent::Green, Accent::Orange, Accent::Pink, Accent::Graphite];

    /// Stable id used when persisting the choice.
    pub fn id(self) -> &'static str {
        match self {
            Accent::Blue => "blue",
            Accent::Violet => "violet",
            Accent::Teal => "teal",
            Accent::Green => "green",
            Accent::Orange => "orange",
            Accent::Pink => "pink",
            Accent::Graphite => "graphite",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Accent::Blue => "Blue",
            Accent::Violet => "Violet",
            Accent::Teal => "Teal",
            Accent::Green => "Green",
            Accent::Orange => "Orange",
            Accent::Pink => "Pink",
            Accent::Graphite => "Graphite",
        }
    }

    /// Lenient inverse of [`Accent::id`]; anything unknown is `None` (callers keep the default).
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    /// The fill, the fill under the pointer, and the text on it.
    fn shades(self, appearance: Appearance) -> [Hsla; 3] {
        let dark = appearance == Appearance::Dark;
        match self {
            Accent::Blue if dark => [0x74aaff, 0x93bdff, 0x0b1a30],
            Accent::Blue => [0x2b62d9, 0x2352bb, 0xffffff],
            Accent::Violet if dark => [0xb9a2f7, 0xcab8fa, 0x1c1333],
            Accent::Violet => [0x6d4bd0, 0x5b3cb5, 0xffffff],
            Accent::Teal if dark => [0x6fcfc0, 0x8edbcf, 0x08241f],
            Accent::Teal => [0x0f766e, 0x0b625b, 0xffffff],
            Accent::Green if dark => [0x82cf95, 0x9cdaab, 0x0d2413],
            Accent::Green => [0x267337, 0x1e5f2c, 0xffffff],
            Accent::Orange if dark => [0xeda565, 0xf2b985, 0x2b1705],
            Accent::Orange => [0xa8490c, 0x8f3d08, 0xffffff],
            Accent::Pink if dark => [0xee9bb8, 0xf3b3c9, 0x30101c],
            Accent::Pink => [0xb8326e, 0x9d285c, 0xffffff],
            Accent::Graphite if dark => [0xd3d1c8, 0xe3e1da, 0x1b1b19],
            Accent::Graphite => [0x3d3c37, 0x2b2a26, 0xffffff],
        }
        .map(c)
    }

    /// The fill in `appearance`, for a swatch of the choice.
    pub fn color(self, appearance: Appearance) -> Hsla {
        self.shades(appearance)[0]
    }
}

/// How long a line of a conversation gets before it wraps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ReadingWidth {
    Narrow,
    #[default]
    Normal,
    Wide,
}

impl ReadingWidth {
    pub const ALL: [ReadingWidth; 3] = [ReadingWidth::Narrow, ReadingWidth::Normal, ReadingWidth::Wide];

    pub fn id(self) -> &'static str {
        match self {
            ReadingWidth::Narrow => "narrow",
            ReadingWidth::Normal => "normal",
            ReadingWidth::Wide => "wide",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ReadingWidth::Narrow => "Narrow",
            ReadingWidth::Normal => "Normal",
            ReadingWidth::Wide => "Wide",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.id() == id)
    }

    /// Characters to a line.
    fn characters(self) -> f32 {
        match self {
            ReadingWidth::Narrow => 62.,
            ReadingWidth::Normal => 72.,
            ReadingWidth::Wide => 96.,
        }
    }
}

/// The person's accent and reading width: process-wide for the same reason as [`CORNER_STYLE`]. Every theme built
/// after [`set_accent`] and [`set_reading_width`] has them.
static ACCENT: AtomicU8 = AtomicU8::new(0);
static READING_WIDTH: AtomicU8 = AtomicU8::new(1);

/// The accent new themes are built with.
pub fn accent() -> Accent {
    Accent::ALL[ACCENT.load(Ordering::Relaxed) as usize % Accent::ALL.len()]
}

/// Remember the accent for the themes built from now on; the caller installs one ([`Theme::desktop_for`]).
pub fn set_accent(accent: Accent) {
    ACCENT.store(Accent::ALL.iter().position(|a| *a == accent).unwrap_or(0) as u8, Ordering::Relaxed);
}

pub fn reading_width() -> ReadingWidth {
    ReadingWidth::ALL[READING_WIDTH.load(Ordering::Relaxed) as usize % ReadingWidth::ALL.len()]
}

/// Like [`set_accent`], for the length of a line.
pub fn set_reading_width(width: ReadingWidth) {
    READING_WIDTH.store(ReadingWidth::ALL.iter().position(|w| *w == width).unwrap_or(1) as u8, Ordering::Relaxed);
}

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
    /// Fill of a chosen option. Neutral: colour is for state and for the one primary action.
    pub accent_subtle: Hsla,
    /// Ring and border of what has the keyboard focus.
    pub focus: Hsla,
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
    /// Corner style the radii in `metrics` were resolved with.
    pub corner: CornerStyle,
    /// What [`Theme::with_translucency`] applied (solid panes until it runs).
    pub translucency: Translucency,
}

impl Global for Theme {}

impl Theme {
    /// Resolve a radius token (for example `t.metrics.radius_lg + px(4.)`) for the corner style.
    pub fn radius(&self, token: Pixels) -> Pixels {
        self.corner.radius(token)
    }
}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}
fn ca(hex: u32) -> Hsla {
    rgba(hex).into()
}

impl Theme {
    /// Window-frame fill. With a `Blurred` window background the OS composites its blur
    /// (NSVisualEffectView on macOS) under the frame; the tint (`translucency.window`, 0.84 by default)
    /// keeps labels legible even over a white desktop. `opaque` (reduce transparency / high contrast)
    /// paints it solid. The panes on top are translucent by `translucency.widget`.
    pub fn frame(&self, opaque: bool) -> Hsla {
        let base = Hsla { a: 1., ..self.colors.sidebar };
        if opaque {
            base
        } else {
            base.opacity(self.translucency.window)
        }
    }

    /// Density, type scale and contrast are applied together for every panel.
    /// Always dark; use [`Theme::desktop_for`] to keep the current appearance.
    pub fn desktop(zoom: i8, contrast: bool) -> Self {
        Self::desktop_for(Appearance::Dark, zoom, contrast)
    }

    /// [`Theme::desktop`] for an explicit appearance, so a zoom or contrast change doesn't
    /// silently switch a light window to dark. `zoom` is clamped to -1..=4 type-scale steps.
    pub fn desktop_for(appearance: Appearance, zoom: i8, contrast: bool) -> Self {
        let mut t = match appearance {
            Appearance::Dark => Self::dark(),
            Appearance::Light => Self::light(),
        };
        let delta = px(zoom.clamp(-1, 4) as f32);
        let m = &mut t.metrics;
        m.text_xs = (m.text_xs + delta).max(px(12.));
        m.text_sm += delta;
        m.text_base += delta;
        m.text_lg += delta;
        m.text_xl += delta;
        m.row_height += delta * 2.;
        m.header_height += delta * 2.;
        if contrast {
            let k = &mut t.colors;
            match appearance {
                Appearance::Dark => {
                    k.text = c(0xffffff);
                    k.text_muted = c(0xebe9e2);
                    k.text_faint = c(0xcfcdc5);
                    k.border = c(0x6d6c66);
                    k.border_strong = c(0x969489);
                    k.selected = c(0x474641);
                }
                // Darker text tiers (faint ≥ 7:1 on every light surface), borders ≥ 3:1.
                Appearance::Light => {
                    k.text = c(0x000000);
                    k.text_muted = c(0x302f2a);
                    k.text_faint = c(0x4a4841);
                    k.border = c(0x85837a);
                    k.border_strong = c(0x625f56);
                    k.selected = c(0xe2e0d8);
                }
            }
        }
        t
    }

    /// The UI font with the icon font as fallback. Set it on every root of a rendered tree
    /// (window root, tooltip, drag preview, anything drawn outside the root's text style) so
    /// Phosphor code points in plain strings resolve. `Styled::font` also resets weight and
    /// style: don't use it on nested text.
    pub fn ui_font(&self) -> gpui::Font {
        gpui::Font { fallbacks: Some(icon_fallbacks()), ..gpui::font(self.fonts.ui.clone()) }
    }

    /// [`Theme::ui_font`] for monospace roots. Mono text nested under a `ui_font()` root
    /// (`.font_family(t.fonts.mono.clone())`) already inherits the fallback.
    pub fn mono_font(&self) -> gpui::Font {
        gpui::Font { fallbacks: Some(icon_fallbacks()), ..gpui::font(self.fonts.mono.clone()) }
    }
    pub fn dark() -> Self {
        let [accent, accent_hover, accent_text] = accent().shades(Appearance::Dark);
        Self {
            appearance: Appearance::Dark,
            colors: Colors {
                background: c(0x1b1b19),
                sidebar: c(0x21211f),
                surface: c(0x262624),
                elevated: c(0x2f2f2d),
                hover: ca(0xffffff0d),
                selected: ca(0xffffff17),
                border: c(0x343431),
                border_strong: c(0x4a4a46),
                text: c(0xf5f4ef),
                text_muted: c(0xcfcdc5),
                text_faint: c(0xb5b3aa),
                accent,
                accent_hover,
                accent_text,
                accent_subtle: ca(0xffffff17),
                focus: c(0x98968c),
                success: c(0x74d3a0),
                warning: c(0xefbf6a),
                danger: c(0xf58b86),
                info: c(0x8fc3f5),
                code_bg: c(0x20201e),
                code_text: c(0xe6e4dc),
                diff_added_bg: ca(0x48bd8621),
                diff_added_text: c(0x8edab4),
                diff_removed_bg: ca(0xde656526),
                diff_removed_text: c(0xf29c98),
                scrollbar: ca(0xffffff30),
                status_idle: c(0xa8a69c),
                status_busy: accent,
                status_waiting: c(0xefbf6a),
                status_error: c(0xf58b86),
            },
            metrics: Metrics::default().for_corner(corner_style()),
            fonts: Fonts::default(),
            corner: corner_style(),
            translucency: Translucency::SOLID,
        }
    }

    pub fn light() -> Self {
        let [accent, accent_hover, accent_text] = accent().shades(Appearance::Light);
        Self {
            appearance: Appearance::Light,
            colors: Colors {
                background: c(0xffffff),
                sidebar: c(0xf4f3ee),
                surface: c(0xfaf9f5),
                elevated: c(0xffffff),
                hover: ca(0x0000000a),
                selected: ca(0x00000012),
                border: c(0xe6e4db),
                border_strong: c(0xd0cdc2),
                text: c(0x1f1e1b),
                text_muted: c(0x55534b),
                text_faint: c(0x625f57),
                accent,
                accent_hover,
                accent_text,
                accent_subtle: ca(0x0000000f),
                focus: c(0x77756b),
                success: c(0x1a7f37),
                warning: c(0x8a5a00),
                danger: c(0xc22a30),
                info: c(0x0969da),
                code_bg: c(0xf5f4ef),
                code_text: c(0x1f1e1b),
                diff_added_bg: ca(0x1a7f371f),
                diff_added_text: c(0x1a7f37),
                diff_removed_bg: ca(0xcf222e1f),
                diff_removed_text: c(0xcf222e),
                scrollbar: ca(0x00000026),
                status_idle: c(0x8f8d83),
                status_busy: accent,
                status_waiting: c(0x8a5a00),
                status_error: c(0xc22a30),
            },
            metrics: Metrics::default().for_corner(corner_style()),
            fonts: Fonts::default(),
            corner: corner_style(),
            translucency: Translucency::SOLID,
        }
    }
}

impl Metrics {
    /// Running text is a step larger than dense workspace controls.
    pub fn prose_size(&self) -> Pixels {
        self.text_base + px(1.)
    }
    /// Geist Regular zero advances by 663/1000 em in the bundled font.
    pub fn prose_measure(&self) -> Pixels {
        (self.prose_size() * (reading_width().characters() * 0.663)).round()
    }
}

impl Metrics {
    /// The radii resolved for `style`.
    pub fn for_corner(mut self, style: CornerStyle) -> Self {
        self.radius_sm = style.radius(self.radius_sm);
        self.radius = style.radius(self.radius);
        self.radius_lg = style.radius(self.radius_lg);
        self
    }

    /// Use this only for dense text controls. Document prose has its own rhythm.
    pub fn control_height(&self) -> Pixels {
        self.text_base + px(18.)
    }
    pub fn caption_height(&self) -> Pixels {
        self.text_base + px(38.)
    }
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            sidebar_width: px(264.),
            right_panel_width: px(380.),
            row_height: px(40.),
            header_height: px(56.),
            radius_sm: px(7.),
            radius: px(10.),
            radius_lg: px(14.),
            gap_xs: px(2.),
            gap_sm: px(4.),
            gap: px(8.),
            gap_lg: px(16.),
            text_xs: px(12.),
            text_sm: px(13.),
            text_base: px(14.),
            text_lg: px(17.),
            text_xl: px(20.),
        }
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self {
            ui: "Geist".into(),
            mono: "Geist Mono".into(),
        }
    }
}

/// Access the active theme from any `App`/`Context`/`Window` holder.
pub trait ActiveTheme {
    fn theme(&self) -> &Theme;
}

impl ActiveTheme for App {
    fn theme(&self) -> &Theme {
        self.global::<Theme>()
    }
}

/// Register the embedded fonts (once per `App`, see [`assets::load_fonts`]) and install the dark
/// theme. Call once at startup; calling it again only resets the theme to dark. Anything that
/// installs a `Theme` Global without `init` must call [`assets::load_fonts`] itself.
pub fn init(cx: &mut App) {
    assets::load_fonts(cx);
    cx.set_global(Theme::dark());
}

/// Fallback list that resolves Phosphor code points ([`icons`]) inside any other font. On macOS
/// memory fonts are invisible to Core Text's default cascade, so only an explicit fallback finds
/// the icon font; the system cascade still follows it for everything else.
pub fn icon_fallbacks() -> gpui::FontFallbacks {
    gpui::FontFallbacks::from_fonts(vec![icons::FONT.to_string()])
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
    match key {
        "Atlas" => return c(0x74aaff),
        "Quill" => return c(0xed936f),
        "Bolt" => return c(0xb9a4f5),
        "Iris" => return c(0x85d5c9),
        _ => {}
    }
    let mut h: u32 = 2166136261;
    for b in key.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    // Arbitrary hues at a fixed HSL lightness can leave blue names unreadable.
    const ACCENTS: [u32; 10] = [
        0x94baff, 0x85d5c9, 0xc5abf6, 0xe5b682, 0x99d49f, 0xeb9cac, 0x91cfef, 0xf1c77b, 0xe2a8d6, 0xbac5ea,
    ];
    c(ACCENTS[h as usize % ACCENTS.len()])
}

/// Shades of the channel icon colors as `(name, dark theme, light theme)`. The names are those of
/// `mlc_protocol::appearance::CHANNEL_COLORS`, in the same order (a test in `mlc-ui-nav` holds the two
/// lists together). The dark shades are the app's soft accents; the light ones are darker, so that every
/// color keeps 3:1 (WCAG for graphics) against the sidebar, the canvas and the selected row in both
/// themes, which a test here checks.
const CHANNEL_COLORS: [(&str, u32, u32); 9] = [
    ("red", 0xf58587, 0xc9332f),
    ("orange", 0xf0a060, 0xc2500f),
    ("yellow", 0xf1c77b, 0x946200),
    ("green", 0x99d49f, 0x2a7d3b),
    ("teal", 0x85d5c9, 0x0f7a6e),
    ("sky", 0x91cfef, 0x0a74a8),
    ("blue", 0x7ea6ff, 0x2f5bd9),
    ("purple", 0xc5abf6, 0x7a45d6),
    ("pink", 0xeb9cc2, 0xc22a78),
];

impl Theme {
    /// The colors a channel icon can take in this theme, as `(name, color)` in the picker's order.
    /// "No color" (the default tone) is not one of them.
    pub fn channel_palette(&self) -> [(&'static str, Hsla); CHANNEL_COLORS.len()] {
        let dark = self.appearance == Appearance::Dark;
        CHANNEL_COLORS.map(|(name, dark_shade, light_shade)| (name, c(if dark { dark_shade } else { light_shade })))
    }

    /// The color of the channel icon color `name` in this theme. `None` for `None` and for a name this
    /// build doesn't know (a newer client chose it): the caller then keeps the default tone.
    pub fn channel_color(&self, name: Option<&str>) -> Option<Hsla> {
        let name = name?;
        self.channel_palette().into_iter().find(|(known, _)| *known == name).map(|(_, color)| color)
    }
}

/// Colors of parts that stand beside each other in a chart, as (dark theme, light theme), in the order to use them.
/// Neighbours in this order stay apart also for people who see red and green alike (Machado's simulation of protanopia
/// and deuteranopia, distance in OKLab at least 11 of 100). The bar in Settings → Storage uses them.
const SERIES: [(u32, u32); 9] = [
    (0x338ced, 0x257de0), // blue
    (0xe76624, 0xe9661f), // orange
    (0x00a888, 0x00a888), // aqua
    (0xd28e05, 0xe09a00), // yellow
    (0xe24d8b, 0xe8609a), // magenta
    (0x9887ef, 0x6a4ce2), // violet
    (0x0aac23, 0x1f8f2f), // green
    (0x45bfe0, 0x0a9cc4), // sky
    (0xeb6263, 0xe0393b), // red
];

impl Theme {
    /// Colors for the parts of a chart, first to last. There is no tenth: what is left over is one part in a grey.
    pub fn series(&self) -> [Hsla; SERIES.len()] {
        let dark = self.appearance == Appearance::Dark;
        SERIES.map(|(dark_shade, light_shade)| c(if dark { dark_shade } else { light_shade }))
    }
}

/// Which control asked for a context menu (see [`control_menu`]).
#[derive(Clone)]
pub enum Control {
    /// A text input or text area (cut / copy / paste / select all).
    Editor,
    /// A dock tab.
    Tab,
    /// A code block: its text, and whether it is a diff.
    Code(gpui::SharedString, bool),
    /// Selected text that has no menu of its own around it.
    Text,
}
/// The handler behind [`ControlMenu`].
pub type ControlMenuFn = dyn Fn(Control, gpui::Point<Pixels>, &mut gpui::Window, &mut App);
/// App-level context-menu hook, installed as a Global by the app. Low crates (kit, workspace) ask
/// for a menu through [`control_menu`] without knowing the app's menus.
pub struct ControlMenu(pub std::rc::Rc<ControlMenuFn>);
impl Global for ControlMenu {}
/// Open the app's context menu for `which` at `position` and stop propagation. Does nothing when
/// no [`ControlMenu`] is installed (tests, demos).
pub fn control_menu(which: Control, position: gpui::Point<Pixels>, window: &mut gpui::Window, cx: &mut App) {
    if let Some(menu) = cx.try_global::<ControlMenu>().map(|m| m.0.clone()) {
        cx.stop_propagation();
        menu(which, position, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn luminance(color: Hsla) -> f32 {
        let rgb = gpui::Rgba::from(color);
        let linear = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
    }
    #[test]
    fn corner_style_defaults_to_smooth_and_square_clamps() {
        assert_eq!(CornerStyle::default(), CornerStyle::Smooth);
        assert_eq!(CornerStyle::Square.radius(px(18.)), px(2.));
        assert_eq!(CornerStyle::Square.radius(px(1.)), px(1.));
        assert_eq!(CornerStyle::Round.radius(px(18.)), px(18.));
        let m = Metrics::default().for_corner(CornerStyle::Square);
        assert!(m.radius_lg <= px(2.) && m.radius <= px(2.) && m.radius_sm <= px(2.));
        assert_eq!(CornerStyle::from_id("round"), Some(CornerStyle::Round));
        assert_eq!(CornerStyle::from_id("blob"), None);
    }

    #[test]
    fn compact_and_large_text_have_a_stable_reading_scale() {
        for zoom in -1..=4 {
            let t = Theme::desktop(zoom, false);
            let m = &t.metrics;
            assert!(m.text_xs >= px(12.) && m.text_sm >= m.text_xs && m.text_sm < m.text_base);
            assert!(m.text_base < m.prose_size() && m.prose_size() < m.text_lg && m.text_lg < m.text_xl);
            assert!(m.caption_height() >= m.control_height() + px(10.));
        }
    }
    #[test]
    fn frame_contrast_survives_a_white_desktop() {
        let t = Theme::dark();
        let solid = gpui::Rgba::from(t.frame(true));
        assert_eq!(solid.a, 1.);
        let mut frame = gpui::Rgba::from(t.frame(false));
        assert!(frame.a < 1.);
        frame.r = frame.r * frame.a + 1. - frame.a;
        frame.g = frame.g * frame.a + 1. - frame.a;
        frame.b = frame.b * frame.a + 1. - frame.a;
        frame.a = 1.;
        assert!((luminance(t.colors.text_faint) + 0.05) / (luminance(frame.into()) + 0.05) >= 4.5);
    }
    #[test]
    fn selections_preserve_secondary_text_contrast() {
        for high in [false, true] {
            let c = Theme::desktop(0, high).colors;
            for overlay in [c.hover, c.selected, c.accent_subtle] {
                let over = gpui::Rgba::from(overlay);
                for bg in [c.background, c.sidebar, c.surface, c.elevated] {
                    let mut back = gpui::Rgba::from(bg);
                    back.r += (over.r - back.r) * over.a;
                    back.g += (over.g - back.g) * over.a;
                    back.b += (over.b - back.b) * over.a;
                    let ratio = (luminance(c.text_faint) + 0.05) / (luminance(back.into()) + 0.05);
                    assert!(ratio >= 4.5, "{ratio} contrast for {bg:?} and {overlay:?}");
                }
            }
        }
    }
    #[test]
    fn dark_text_contrast_on_standard_surfaces() {
        let t = Theme::dark().colors;
        let backgrounds = [t.background, t.sidebar, t.surface, t.elevated, t.code_bg];
        let foregrounds = [
            t.text,
            t.text_muted,
            t.text_faint,
            t.success,
            t.danger,
            t.warning,
            t.accent,
            t.info,
        ];
        for fg in foregrounds.into_iter().chain((0..100).map(|i| color_for(&i.to_string()))) {
            for bg in backgrounds {
                let contrast = (luminance(fg) + 0.05) / (luminance(bg) + 0.05);
                assert!(contrast >= 4.5, "{fg:?} / {bg:?} = {contrast}");
            }
        }
        assert!((luminance(t.accent) + 0.05) / (luminance(t.accent_text) + 0.05) >= 4.5);
    }

    #[test]
    fn every_accent_reads_as_text_and_under_text() {
        for appearance in [Appearance::Dark, Appearance::Light] {
            let c = match appearance {
                Appearance::Dark => Theme::dark().colors,
                Appearance::Light => Theme::light().colors,
            };
            for accent in Accent::ALL {
                assert_eq!(Accent::from_id(accent.id()), Some(accent));
                let [fill, hover, ink] = accent.shades(appearance);
                assert_eq!(accent.color(appearance), fill);
                for bg in [c.background, c.sidebar, c.surface, c.elevated, c.code_bg] {
                    assert!(contrast(fill, bg) >= 4.5, "{accent:?} on {bg:?} in {appearance:?}: {}", contrast(fill, bg));
                }
                assert!(contrast(ink, fill) >= 4.5 && contrast(ink, hover) >= 4.5, "{accent:?} in {appearance:?}");
            }
        }
        assert_eq!(Accent::from_id("mint"), None);
        for width in ReadingWidth::ALL {
            assert_eq!(ReadingWidth::from_id(width.id()), Some(width));
        }
        assert_eq!((Accent::default(), ReadingWidth::default()), (Accent::Blue, ReadingWidth::Normal));
    }

    /// WCAG contrast ratio regardless of which color is lighter.
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
        a.max(b) / a.min(b)
    }
    #[test]
    fn desktop_for_keeps_light_appearance() {
        let base = Theme::light();
        let t = Theme::desktop_for(Appearance::Light, 2, false);
        assert_eq!(t.appearance, Appearance::Light);
        assert_eq!(t.colors.background, base.colors.background);
        assert_eq!(t.colors.text, base.colors.text);
        assert_eq!(t.metrics.text_base, base.metrics.text_base + px(2.));
        assert_eq!(t.metrics.row_height, base.metrics.row_height + px(4.));
        // `desktop` stays the dark variant the ARCHIVE app calls.
        let d = Theme::desktop(2, true);
        assert_eq!(d.appearance, Appearance::Dark);
        assert_eq!(d.colors.text, Theme::desktop_for(Appearance::Dark, 2, true).colors.text);
        // Zoom is clamped.
        assert_eq!(Theme::desktop_for(Appearance::Light, 100, false).metrics.text_base, base.metrics.text_base + px(4.));
    }
    #[test]
    fn light_high_contrast_raises_secondary_text_contrast() {
        let c = Theme::desktop_for(Appearance::Light, 0, true).colors;
        assert_eq!(c.text, super::c(0x000000));
        for overlay in [c.hover, c.selected, c.accent_subtle] {
            let over = gpui::Rgba::from(overlay);
            for bg in [c.background, c.sidebar, c.surface, c.elevated] {
                let mut back = gpui::Rgba::from(bg);
                back.r += (over.r - back.r) * over.a;
                back.g += (over.g - back.g) * over.a;
                back.b += (over.b - back.b) * over.a;
                let ratio = contrast(c.text_faint, back.into());
                assert!(ratio >= 4.5, "{ratio} contrast for {bg:?} and {overlay:?}");
            }
        }
        for bg in [c.background, c.sidebar, c.surface, c.elevated] {
            assert!(contrast(c.border, bg) >= 3.0, "border on {bg:?}");
            assert!(contrast(c.text_faint, bg) > contrast(Theme::light().colors.text_faint, bg));
        }
    }
    /// A color composited over an opaque background, as the screen shows it.
    fn over(background: Hsla, overlay: Hsla) -> Hsla {
        let (over, mut back) = (gpui::Rgba::from(overlay), gpui::Rgba::from(background));
        back.r += (over.r - back.r) * over.a;
        back.g += (over.g - back.g) * over.a;
        back.b += (over.b - back.b) * over.a;
        back.a = 1.;
        back.into()
    }
    #[test]
    fn channel_colors_read_on_every_surface() {
        for appearance in [Appearance::Dark, Appearance::Light] {
            for high_contrast in [false, true] {
                let t = Theme::desktop_for(appearance, 0, high_contrast);
                let c = &t.colors;
                for (name, color) in t.channel_palette() {
                    for bg in [c.background, c.sidebar, c.surface, c.elevated, c.code_bg] {
                        assert!(contrast(color, bg) >= 3.0, "{name} on {bg:?} in {appearance:?}: {}", contrast(color, bg));
                        for overlay in [c.hover, c.selected, c.accent_subtle] {
                            let ratio = contrast(color, over(bg, overlay));
                            assert!(ratio >= 3.0, "{name} on {bg:?} + {overlay:?} in {appearance:?}: {ratio}");
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn chart_colors_stand_out_from_the_cards_they_are_on() {
        for t in [Theme::dark(), Theme::light()] {
            for (i, color) in t.series().into_iter().enumerate() {
                for bg in [t.colors.background, t.colors.surface] {
                    assert!(contrast(color, bg) >= 2.2, "{i} on {bg:?} in {:?}: {}", t.appearance, contrast(color, bg));
                }
            }
        }
    }
    #[test]
    fn channel_colors_are_distinct_and_looked_up_by_name() {
        for t in [Theme::dark(), Theme::light()] {
            let palette = t.channel_palette();
            for (i, (a_name, a)) in palette.iter().enumerate() {
                assert_eq!(t.channel_color(Some(a_name)), Some(*a));
                let a = gpui::Rgba::from(*a);
                for (b_name, b) in &palette[i + 1..] {
                    assert_ne!(a_name, b_name);
                    let b = gpui::Rgba::from(*b);
                    // Distance in 0..=255 RGB: swatches must not blur into each other.
                    let d = ((a.r - b.r).powi(2) + (a.g - b.g).powi(2) + (a.b - b.b).powi(2)).sqrt() * 255.;
                    assert!(d >= 35., "{a_name} and {b_name} are only {d} apart in {:?}", t.appearance);
                }
            }
            // The default tone and names from the future are not colors.
            assert_eq!(t.channel_color(None), None);
            assert_eq!(t.channel_color(Some("")), None);
            assert_eq!(t.channel_color(Some("ultraviolet")), None);
        }
        // Light and dark shades differ: the same name must not look the same on both.
        for (dark, light) in Theme::dark().channel_palette().into_iter().zip(Theme::light().channel_palette()) {
            assert_eq!(dark.0, light.0);
            assert_ne!(dark.1, light.1, "{}", dark.0);
        }
    }
    #[test]
    fn ui_font_carries_the_icon_fallback() {
        let t = Theme::dark();
        for (font, family) in [(t.ui_font(), &t.fonts.ui), (t.mono_font(), &t.fonts.mono)] {
            assert_eq!(&font.family, family);
            assert_eq!(font.weight, gpui::FontWeight::default());
            let fallbacks = font.fallbacks.expect("icon fallback");
            assert_eq!(fallbacks.fallback_list(), [icons::FONT.to_string()]);
        }
        assert_eq!(t.fonts.ui.as_ref(), "Geist");
        assert_eq!(t.fonts.mono.as_ref(), "Geist Mono");
    }
    #[test]
    fn dialogs_fit_small_viewports() {
        let big = dialog_bounds(gpui::size(px(1440.), px(900.)));
        assert_eq!(big, gpui::size(px(DIALOG_WIDTH), px(DIALOG_HEIGHT)));
        let small = dialog_bounds(gpui::size(px(400.), px(300.)));
        assert_eq!(small, gpui::size(px(368.), px(268.)));
        assert!(dialog_bounds(gpui::size(px(0.), px(0.))).width > px(0.));
    }
}
