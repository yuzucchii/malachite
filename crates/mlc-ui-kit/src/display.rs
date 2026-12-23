//! Small display primitives: Chip, Badge, Avatar, StatusDot, Kbd, Divider,
//! Spinner, HighlightedLabel, SectionHeader, Label.

use std::{ops::Range, rc::Rc, time::Duration};

use gpui::{
    Animation, AnimationExt, AnyElement, App, ClickEvent, ElementId, FontWeight, HighlightStyle, Hsla, Pixels, SharedString,
    StyledText, Window, div, prelude::*, px,
};
use mlc_ui_theme::{ActiveTheme, color_for};

use crate::{select, tooltip::Tooltip};

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

// ── Chip ────────────────────────────────────────────────────────────────────

/// Rounded pill label, optionally clickable (model chip, permission-mode chip).
#[derive(IntoElement)]
pub struct Chip {
    id: Option<ElementId>,
    label: SharedString,
    icon: Option<SharedString>,
    icon_end: Option<SharedString>,
    color: Option<Hsla>,
    selected: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Chip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            id: None,
            label: label.into(),
            icon: None,
            icon_end: None,
            color: None,
            selected: false,
            tooltip: None,
            on_click: None,
        }
    }
    /// Element id (needed when several clickable chips share a label).
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }
    pub fn icon(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon = Some(glyph.into());
        self
    }
    pub fn icon_end(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon_end = Some(glyph.into());
        self
    }
    /// Tint (text + subtle background) — e.g. `theme.colors.warning`.
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }
    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let (bg, fg, border) = match (self.color, self.selected) {
            (Some(col), _) => (col.opacity(0.14), col, col.opacity(0.35)),
            (None, true) => (c.accent_subtle, c.text, c.accent),
            (None, false) => (c.elevated, c.text_muted, c.border),
        };
        let hover = c.hover;
        let base = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .h(t.metrics.text_xs + px(10.))
            .px(px(8.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .when_some(self.icon, |d, i| d.child(i))
            .child(self.label.clone())
            .when_some(self.icon_end, |d, i| d.child(div().opacity(0.7).child(i)));
        if self.on_click.is_none() && self.tooltip.is_none() {
            return base.into_any_element();
        }
        let id = self.id.unwrap_or_else(|| ElementId::Name(self.label.clone()));
        let on_click = self.on_click;
        base.id(id)
            .when(on_click.is_some(), |d| d.cursor_pointer().hover(move |s| s.bg(hover)))
            .when_some(self.tooltip, |d, t| d.tooltip(Tooltip::text(t)))
            .when_some(on_click, |d, h| {
                d.on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    h(ev, window, cx)
                })
            })
            .into_any_element()
    }
}

// ── Badge ───────────────────────────────────────────────────────────────────

/// Small count / status pill. `Badge::count(3)`, `Badge::new("NEW").color(c)`.
#[derive(IntoElement)]
pub struct Badge {
    text: SharedString,
    color: Option<Hsla>,
    solid: bool,
}

impl Badge {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            color: None,
            solid: false,
        }
    }
    /// Solid accent pill with a number (99+ capped).
    pub fn count(n: usize) -> Self {
        let text = if n > 99 { "99+".to_string() } else { n.to_string() };
        Self {
            text: text.into(),
            color: None,
            solid: true,
        }
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// Filled background instead of tinted.
    pub fn solid(mut self, solid: bool) -> Self {
        self.solid = solid;
        self
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let col = self.color.unwrap_or(t.colors.accent);
        let (bg, fg) = if self.solid {
            (col, t.colors.accent_text)
        } else {
            (col.opacity(0.16), col)
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .min_w(t.metrics.text_xs + px(6.))
            .h(t.metrics.text_xs + px(6.))
            .px(px(5.))
            .rounded_full()
            .bg(bg)
            .text_color(fg)
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::SEMIBOLD)
            .whitespace_nowrap()
            .child(self.text)
    }
}

// ── StatusDot ───────────────────────────────────────────────────────────────

/// Presence / agent state colors (mapped to theme `status_*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DotStatus {
    Idle,
    Busy,
    Waiting,
    Error,
    Online,
    Offline,
    Custom(Hsla),
}

impl DotStatus {
    pub fn color(self, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        match self {
            DotStatus::Idle => c.status_idle,
            DotStatus::Busy => c.status_busy,
            DotStatus::Waiting => c.status_waiting,
            DotStatus::Error => c.status_error,
            DotStatus::Online => c.success,
            DotStatus::Offline => c.text_faint,
            DotStatus::Custom(h) => h,
        }
    }
}

/// A colored circle. `StatusDot::new(DotStatus::Busy).pulse(true)`.
#[derive(IntoElement)]
pub struct StatusDot {
    status: DotStatus,
    size: Pixels,
    pulse: bool,
    ring: Option<Hsla>,
}

impl StatusDot {
    pub fn new(status: DotStatus) -> Self {
        Self {
            status,
            size: px(8.),
            pulse: false,
            ring: None,
        }
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }
    /// Animate opacity (e.g. while an agent is busy).
    pub fn pulse(mut self, pulse: bool) -> Self {
        self.pulse = pulse;
        self
    }
    /// Draw a ring in `color` around the dot (to separate it from an avatar).
    pub fn ring(mut self, color: Hsla) -> Self {
        self.ring = Some(color);
        self
    }
}

impl RenderOnce for StatusDot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.status.color(cx);
        let dot = div()
            .flex_none()
            .size(self.size)
            .rounded_full()
            .bg(color)
            .when_some(self.ring, |d, r| d.border_2().border_color(r));
        if self.pulse {
            dot.with_animation(
                ElementId::Name(format!("dot-pulse-{:?}", self.status).into()),
                Animation::new(Duration::from_millis(1200)).repeat(),
                |d, delta| {
                    let v = (delta * std::f32::consts::TAU).cos() * 0.5 + 0.5;
                    d.opacity(0.35 + 0.65 * v)
                },
            )
            .into_any_element()
        } else {
            dot.into_any_element()
        }
    }
}

// ── Avatar ──────────────────────────────────────────────────────────────────

/// Up to two uppercase initials from a display name ("claude code" → "CC",
/// "gpt-5" → "G5", "#general" → "G").
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut out = String::new();
    match words.as_slice() {
        [] => {}
        [one] => {
            let mut chars = one.chars();
            if let Some(c) = chars.next() {
                out.extend(c.to_uppercase());
            }
            // camelCase second initial
            if let Some(c) = one.chars().skip(1).find(|c| c.is_uppercase()) {
                out.extend(c.to_uppercase());
            }
        }
        [a, b, ..] => {
            for w in [a, b] {
                if let Some(c) = w.chars().next() {
                    out.extend(c.to_uppercase());
                }
            }
        }
    }
    out.truncate(out.char_indices().nth(2).map_or(out.len(), |(end, _)| end));
    out
}

/// Rounded avatar with initials on a deterministic color (`color_for(name)`).
#[derive(IntoElement)]
pub struct Avatar {
    name: SharedString,
    size: Pixels,
    glyph: Option<SharedString>,
    color: Option<Hsla>,
    status: Option<DotStatus>,
}

impl Avatar {
    pub fn new(name: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            size: px(28.),
            glyph: None,
            color: None,
            status: None,
        }
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }
    /// Show a glyph instead of initials (e.g. "✦" for an agent).
    pub fn glyph(mut self, glyph: impl Into<SharedString>) -> Self {
        self.glyph = Some(glyph.into());
        self
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// Presence dot in the bottom-right corner.
    pub fn status(mut self, status: Option<DotStatus>) -> Self {
        self.status = status;
        self
    }
}

impl RenderOnce for Avatar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let bg = self.color.unwrap_or_else(|| color_for(&self.name));
        let label = self.glyph.unwrap_or_else(|| match self.name.as_ref() {
            "Atlas" => crate::icons::ATLAS.into(),
            "Bolt" => crate::icons::BOLT.into(),
            "Quill" => crate::icons::QUILL.into(),
            "Iris" => crate::icons::IRIS.into(),
            _ => initials(&self.name).into(),
        });
        let s = self.size;
        let ring = t.colors.background;
        let is_icon = label.chars().next().is_some_and(|c| ('\u{e000}'..='\u{f8ff}').contains(&c));
        let factor = if is_icon {
            0.65
        } else if label.chars().count() > 1 {
            0.43
        } else {
            0.54
        };
        div()
            .relative()
            .flex_none()
            .size(s)
            .child(
                div()
                    .size_full()
                    .rounded((s * 0.28).round())
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(bg.opacity(0.14))
                    .text_color(bg)
                    .text_size((s * factor).round().max(px(10.)))
                    .line_height(s)
                    .whitespace_nowrap()
                    .when(is_icon, |d| d.font_family(mlc_ui_theme::icons::FONT))
                    .when(!is_icon, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(label),
            )
            .when_some(self.status, |d, st| {
                let dot = (s * 0.33).round().max(px(8.));
                d.child(
                    div()
                        .absolute()
                        .right(px(-2.))
                        .bottom(px(-2.))
                        .child(StatusDot::new(st).size(dot).ring(ring)),
                )
            })
    }
}

// ── Kbd ─────────────────────────────────────────────────────────────────────

/// Keyboard shortcut hint, e.g. `Kbd::new("⌘K")`.
#[derive(IntoElement)]
pub struct Kbd {
    keys: SharedString,
}

impl Kbd {
    pub fn new(keys: impl Into<SharedString>) -> Self {
        Self { keys: keys.into() }
    }
}

impl RenderOnce for Kbd {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        div()
            .flex_none()
            .px(px(5.))
            .py(px(1.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(t.colors.border_strong)
            .bg(t.colors.elevated)
            .text_size(t.metrics.text_xs)
            .text_color(t.colors.text_muted)
            .font_family(t.fonts.ui.clone())
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(self.keys)
    }
}

// ── Divider ─────────────────────────────────────────────────────────────────

/// 1px separator line in `theme.colors.border`.
#[derive(IntoElement)]
pub struct Divider {
    vertical: bool,
    color: Option<Hsla>,
    inset: Pixels,
}

impl Divider {
    pub fn horizontal() -> Self {
        Self {
            vertical: false,
            color: None,
            inset: px(0.),
        }
    }
    pub fn vertical() -> Self {
        Self {
            vertical: true,
            color: None,
            inset: px(0.),
        }
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// Margin on both ends.
    pub fn inset(mut self, inset: Pixels) -> Self {
        self.inset = inset;
        self
    }
}

impl RenderOnce for Divider {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().colors.border);
        let d = div().flex_none().bg(color);
        if self.vertical {
            d.w(px(1.)).h_full().my(self.inset)
        } else {
            d.h(px(1.)).w_full().mx(self.inset)
        }
    }
}

// ── Spinner ─────────────────────────────────────────────────────────────────

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Animated braille spinner (streaming / busy indicator).
#[derive(IntoElement)]
pub struct Spinner {
    id: ElementId,
    color: Option<Hsla>,
    label: Option<SharedString>,
}

impl Spinner {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            color: None,
            label: None,
        }
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// Text shown after the spinner, e.g. "Thinking…".
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
}

impl RenderOnce for Spinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let color = self.color.unwrap_or(t.colors.accent);
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(t.metrics.text_sm)
            .child(
                div()
                    .flex_none()
                    .text_color(color)
                    .font_family(t.fonts.mono.clone())
                    .with_animation(self.id, Animation::new(Duration::from_millis(800)).repeat(), |d, delta| {
                        let ix = ((delta * SPINNER_FRAMES.len() as f32) as usize).min(SPINNER_FRAMES.len() - 1);
                        d.child(SPINNER_FRAMES[ix])
                    }),
            )
            .when_some(self.label, |d, l| d.child(div().text_color(t.colors.text_muted).child(l)))
    }
}

// ── BusyLine ────────────────────────────────────────────────────────────────

/// The words of the busy line, changed every few seconds (Malachite's own, with a few from the mine).
pub const BUSY_VERBS: &[&str] = &[
    "Sprouting", "Cooking", "Spelunking", "Prospecting", "Faceting", "Smelting", "Percolating", "Simmering", "Noodling", "Tinkering",
    "Conjuring", "Crystallizing", "Excavating", "Polishing", "Brewing", "Forging", "Chiseling", "Geoding", "Pondering", "Weaving",
    "Distilling", "Foraging", "Kneading", "Mulling", "Unearthing", "Whittling",
];
/// How long one word stays.
const VERB_MS: u64 = 5_000;

/// `4m 26s` style elapsed time.
pub fn elapsed_text(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

/// `842` or `12.6k`.
pub fn tokens_text(n: u64) -> String {
    if n < 1000 { n.to_string() } else { format!("{:.1}k", n as f64 / 1000.) }
}

/// The word shown `elapsed_ms` after the start for a line with this `seed` (a stable number per message, so two
/// agents working at once do not show the same word).
pub fn busy_verb(seed: u64, elapsed_ms: u64) -> &'static str {
    BUSY_VERBS[((seed % BUSY_VERBS.len() as u64) + elapsed_ms / VERB_MS) as usize % BUSY_VERBS.len()]
}

/// `* Sprouting… (4m 26s · ↓ 12.6k tokens · thinking with high effort)`: the line under a message that is being
/// written. The clock and the word are read while the animation runs, so the line moves with no re-render of the chat.
#[derive(IntoElement)]
pub struct BusyLine {
    id: ElementId,
    started_ms: u64,
    seed: u64,
    tokens: u64,
    note: Option<SharedString>,
    color: Option<Hsla>,
}

impl BusyLine {
    /// `started_ms`: when the message began (epoch milliseconds).
    pub fn new(id: impl Into<ElementId>, started_ms: u64) -> Self {
        Self { id: id.into(), started_ms, seed: started_ms, tokens: 0, note: None, color: None }
    }
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }
    /// Tokens written so far (shown when not zero).
    pub fn tokens(mut self, tokens: u64) -> Self {
        self.tokens = tokens;
        self
    }
    /// What it is doing: `thinking with high effort`, `running bash`.
    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for BusyLine {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let accent = self.color.unwrap_or(t.colors.accent);
        let muted = t.colors.text_muted;
        let Self { id, started_ms, seed, tokens, note, .. } = self;
        let text_id = ElementId::NamedChild(std::sync::Arc::new(id.clone()), "text".into());
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(t.metrics.text_sm)
            .child(
                div()
                    .flex_none()
                    .text_color(accent)
                    .font_family(t.fonts.mono.clone())
                    .with_animation(id, Animation::new(Duration::from_millis(800)).repeat(), |d, delta| {
                        let ix = ((delta * SPINNER_FRAMES.len() as f32) as usize).min(SPINNER_FRAMES.len() - 1);
                        d.child(SPINNER_FRAMES[ix])
                    }),
            )
            .child(div().flex().items_center().gap(px(6.)).with_animation(text_id, Animation::new(Duration::from_millis(500)).repeat(), move |d, _| {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(started_ms);
                let elapsed = now.saturating_sub(started_ms);
                let mut parts = vec![elapsed_text(elapsed)];
                if tokens > 0 {
                    parts.push(format!("\u{2193} {} tokens", tokens_text(tokens)));
                }
                if let Some(n) = &note {
                    parts.push(n.to_string());
                }
                d.child(div().text_color(accent).child(format!("{}\u{2026}", busy_verb(seed, elapsed))))
                    .child(div().text_color(muted).child(format!("({})", parts.join(" \u{b7} "))))
            }))
    }
}

// ── HighlightedLabel ────────────────────────────────────────────────────────

/// Merge matched char byte positions into highlight ranges.
pub fn highlight_ranges(text: &str, positions: &[usize]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut sorted: Vec<usize> = positions.iter().copied().filter(|&p| p < text.len()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    for p in sorted {
        if !text.is_char_boundary(p) {
            continue;
        }
        let len = text[p..].chars().next().map(|c| c.len_utf8()).unwrap_or(0);
        match out.last_mut() {
            Some(last) if last.end == p => last.end = p + len,
            _ => out.push(p..p + len),
        }
    }
    out
}

/// Text with fuzzy-match positions emphasized (accent + semibold).
#[derive(IntoElement)]
pub struct HighlightedLabel {
    text: SharedString,
    positions: Vec<usize>,
    color: Option<Hsla>,
}

impl HighlightedLabel {
    pub fn new(text: impl Into<SharedString>, positions: Vec<usize>) -> Self {
        Self {
            text: text.into(),
            positions,
            color: None,
        }
    }
    /// Base text color (default: inherited).
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for HighlightedLabel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let accent = cx.theme().colors.accent_hover;
        let ranges = highlight_ranges(&self.text, &self.positions);
        let hl = HighlightStyle {
            color: Some(accent),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        div()
            .min_w_0()
            .truncate()
            .when_some(self.color, |d, c| d.text_color(c))
            .child(StyledText::new(self.text).with_highlights(ranges.into_iter().map(|r| (r, hl))))
    }
}

// ── SectionHeader / Label ───────────────────────────────────────────────────

/// Uppercase, small, faint section title with an optional trailing slot.
#[derive(IntoElement)]
pub struct SectionHeader {
    title: SharedString,
    end: Option<AnyElement>,
}

impl SectionHeader {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            end: None,
        }
    }
    pub fn end_slot(mut self, el: impl IntoElement) -> Self {
        self.end = Some(el.into_any_element());
        self
    }
}

impl RenderOnce for SectionHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(t.metrics.gap)
            .h(px(24.))
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.colors.text_faint)
            .child(div().min_w_0().truncate().child(self.title.to_uppercase()))
            .children(self.end)
    }
}

/// Text in a theme role. `Label::muted("3 files")`.
#[derive(IntoElement)]
pub struct Label {
    text: SharedString,
    color: LabelColor,
    size: Option<Pixels>,
    small: bool,
    weight: Option<FontWeight>,
    mono: bool,
    truncate: bool,
    select: Option<ElementId>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LabelColor {
    Default,
    Muted,
    Faint,
    Accent,
    Success,
    Warning,
    Danger,
    Custom(Hsla),
}

impl Label {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            color: LabelColor::Default,
            size: None,
            small: false,
            weight: None,
            mono: false,
            truncate: false,
            select: None,
        }
    }
    pub fn muted(text: impl Into<SharedString>) -> Self {
        Self::new(text).color(LabelColor::Muted)
    }
    pub fn faint(text: impl Into<SharedString>) -> Self {
        Self::new(text).color(LabelColor::Faint)
    }
    pub fn color(mut self, color: LabelColor) -> Self {
        self.color = color;
        self
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = Some(size);
        self
    }
    /// Theme `text_sm`.
    pub fn small(mut self) -> Self {
        self.small = true;
        self
    }
    pub fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = Some(weight);
        self
    }
    pub fn bold(self) -> Self {
        self.weight(FontWeight::SEMIBOLD)
    }
    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
    /// Single line with ellipsis.
    pub fn truncate(mut self) -> Self {
        self.truncate = true;
        self
    }
    /// Can be selected and copied: for text to read, an error above all. Not together with [`Self::truncate`].
    pub fn selectable(mut self, id: impl Into<ElementId>) -> Self {
        self.select = Some(id.into());
        self
    }
}

impl RenderOnce for Label {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let color = match self.color {
            LabelColor::Default => c.text,
            LabelColor::Muted => c.text_muted,
            LabelColor::Faint => c.text_faint,
            LabelColor::Accent => c.accent,
            LabelColor::Success => c.success,
            LabelColor::Warning => c.warning,
            LabelColor::Danger => c.danger,
            LabelColor::Custom(h) => h,
        };
        div()
            .text_color(color)
            .when(self.small, |d| d.text_size(t.metrics.text_sm))
            .when_some(self.size, |d, s| d.text_size(s))
            .when_some(self.weight, |d, w| d.font_weight(w))
            .when(self.mono, |d| d.font_family(t.fonts.mono.clone()))
            .when(self.truncate, |d| d.min_w_0().truncate())
            .map(|d| match self.select {
                Some(id) => d.child(select::words(id, self.text)),
                None => d.child(self.text),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_rules() {
        assert_eq!(initials("claude code"), "CC");
        assert_eq!(initials("gpt-5"), "G5");
        assert_eq!(initials("#general"), "G");
        assert_eq!(initials("CommandPalette"), "CP");
        assert_eq!(initials(""), "");
        assert_eq!(initials("ß eta"), "SS");
        assert_eq!(initials("élan vital x"), "ÉV");
    }

    #[test]
    fn highlight_ranges_merge() {
        assert_eq!(highlight_ranges("general", &[0, 1, 2, 5]), vec![0..3, 5..6]);
        assert_eq!(highlight_ranges("aéb", &[1, 3]), vec![1..4]);
        assert_eq!(highlight_ranges("ab", &[9]), Vec::<Range<usize>>::new());
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    #[test]
    fn the_busy_line_words_and_numbers() {
        assert_eq!(elapsed_text(0), "0s");
        assert_eq!(elapsed_text(59_999), "59s");
        assert_eq!(elapsed_text(266_000), "4m 26s");
        assert_eq!(elapsed_text(3_900_000), "1h 5m");
        assert_eq!(tokens_text(842), "842");
        assert_eq!(tokens_text(12_600), "12.6k");
        // The word changes with time, differs between seeds and always exists.
        assert_ne!(busy_verb(7, 0), busy_verb(7, 5_000));
        assert_ne!(busy_verb(1, 0), busy_verb(2, 0));
        assert!(BUSY_VERBS.contains(&busy_verb(u64::MAX, u64::MAX)));
        assert!(BUSY_VERBS.contains(&"Sprouting") && BUSY_VERBS.contains(&"Cooking") && BUSY_VERBS.contains(&"Spelunking"));
    }
}
