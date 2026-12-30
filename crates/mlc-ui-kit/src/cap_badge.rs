//! [`CapBadge`]: one thing a model can do and who does it: the model itself ([`CapState::Native`]), Malachite with a
//! tool ([`CapState::Provided`]) or nobody ([`CapState::Unavailable`]). [`CapLegend`] explains the three looks.
//!
//! Kept free of `mlc-protocol`: a capability is its slug (`image_in`, `web_search`, … as in
//! `docs/specs/capabilities.md` §2). A slug this build does not know (a newer daemon added it) gets a neutral glyph
//! and a name made from the slug, never a panic.
//!
//! The state never rests on colour alone: the full badge says the word, the compact square has a look per state
//! (filled, outlined, dashed and struck through) plus a tooltip and an accessible label with the whole sentence
//! ("Images: provided by Malachite (read_file)").

use gpui::{
    AnyView, App, Context, Div, ElementId, FontWeight, Hsla, PathBuilder, Pixels, Role, SharedString, Stateful, Window, canvas,
    div, point, prelude::*, px,
};
use mlc_ui_theme::{ActiveTheme, icons};

/// The capability slugs this build knows, in display order (`Capability::ALL` in `mlc_protocol::capability`).
pub const CAP_SLUGS: [&str; 11] = [
    "image_in",
    "file_in",
    "audio_in",
    "image_out",
    "audio_out",
    "tools",
    "reasoning",
    "structured_output",
    "web_search",
    "web_fetch",
    "browser",
];

/// The glyph of a capability; [`icons::CAPABILITY`] for a slug this build does not know.
pub fn cap_glyph(slug: &str) -> &'static str {
    match slug {
        "image_in" => icons::IMAGE,
        "file_in" => icons::FILE,
        "audio_in" => icons::EAR,
        "image_out" => icons::PAINT_BRUSH,
        "audio_out" => icons::SPEAKER,
        "tools" => icons::TOOL,
        "reasoning" => icons::BRAIN,
        "structured_output" => icons::BRACES,
        "web_search" => icons::WEB,
        "web_fetch" => icons::LINK,
        "browser" => icons::BROWSER,
        _ => icons::CAPABILITY,
    }
}

/// The name of a capability ("Images", "Web search"; the same words as `Capability::label`). A slug this build does
/// not know is shown as words ("video_in" → "Video in"), an empty one as "Capability".
pub fn cap_label(slug: &str) -> SharedString {
    let known = match slug {
        "image_in" => "Images",
        "file_in" => "PDFs and files",
        "audio_in" => "Audio",
        "image_out" => "Makes images",
        "audio_out" => "Makes audio",
        "tools" => "Tools",
        "reasoning" => "Reasoning",
        "structured_output" => "Structured output",
        "web_search" => "Web search",
        "web_fetch" => "Reads web pages",
        "browser" => "Browser",
        _ => "",
    };
    if !known.is_empty() {
        return known.into();
    }
    let words = slug.split(['_', '-']).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()).into(),
        None => "Capability".into(),
    }
}

/// The debug selector of a badge: `cap-<slug>`.
pub fn cap_selector(slug: &str) -> String { format!("cap-{slug}") }

/// Who does a capability for an agent. Ordered best first: `Native < Provided < Unavailable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapState {
    /// The model or its backend does it itself, on the route Malachite uses.
    Native,
    /// Malachite fills the gap with a tool or a helper model.
    Provided,
    /// Nobody can do it.
    Unavailable,
}

impl CapState {
    pub const ALL: [CapState; 3] = [CapState::Native, CapState::Provided, CapState::Unavailable];

    /// The word on a full badge and in the legend.
    pub fn word(self) -> &'static str {
        match self {
            CapState::Native => "Native",
            CapState::Provided => "Malachite",
            CapState::Unavailable => "Unavailable",
        }
    }
    /// The state inside a sentence ("Images: provided by Malachite").
    pub fn phrase(self) -> &'static str {
        match self {
            CapState::Native => "native",
            CapState::Provided => "provided by Malachite",
            CapState::Unavailable => "unavailable",
        }
    }
    /// What the state means, for the legend and for a tooltip with nothing more specific to say.
    pub fn meaning(self) -> &'static str {
        match self {
            CapState::Native => "The model does it itself",
            CapState::Provided => "Malachite fills the gap with a tool",
            CapState::Unavailable => "Nobody can do it",
        }
    }
    /// Stable name for selectors (`cap-legend-native`).
    pub fn slug(self) -> &'static str {
        match self {
            CapState::Native => "native",
            CapState::Provided => "provided",
            CapState::Unavailable => "unavailable",
        }
    }
    pub fn color(self, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        match self {
            CapState::Native => c.success,
            CapState::Provided => c.info,
            CapState::Unavailable => c.text_faint,
        }
    }
}

/// `CapBadge::new("image_in", CapState::Provided).tool("read_file").note("Gemini 3.5 Flash (vision helper)")`.
///
/// Full (default): glyph, name and state word, as tall as a [`crate::Chip`]. `.compact(true)`: an icon-only square
/// of the same height. Both carry the debug selector `cap-<slug>` and a tooltip (the sentence, then the note or what
/// the state means). For screen readers the compact square is an image whose label is the sentence, the full badge
/// a text whose value is the sentence; the tooltip's second line is the accessible description.
#[derive(IntoElement)]
pub struct CapBadge {
    slug: SharedString,
    state: CapState,
    id: Option<ElementId>,
    label: Option<SharedString>,
    tool: Option<SharedString>,
    note: Option<SharedString>,
    compact: bool,
    size: Option<Pixels>,
    tooltip: bool,
}

impl CapBadge {
    pub fn new(slug: impl Into<SharedString>, state: CapState) -> Self {
        Self {
            slug: slug.into(),
            state,
            id: None,
            label: None,
            tool: None,
            note: None,
            compact: false,
            size: None,
            tooltip: true,
        }
    }
    /// Element id (default `cap-<slug>`); needed when one parent shows the same slug twice.
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }
    /// The name to show instead of [`cap_label`] (e.g. `Capability::label` from a newer protocol).
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    /// The tool that does it, named in brackets: Malachite's (`read_file`, `web_search`) or the backend's own
    /// (`Read`, `WebSearch`). Empty = none.
    pub fn tool(mut self, tool: impl Into<SharedString>) -> Self {
        self.tool = Some(tool.into()).filter(|t| !t.trim().is_empty());
        self
    }
    /// One line under the sentence in the tooltip: who does the work ("Brave Search") or the fix ("Add a Brave
    /// Search or Firecrawl key in Settings → Providers"). Empty = none.
    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into()).filter(|n| !n.trim().is_empty());
        self
    }
    /// Icon-only square.
    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }
    /// Side of the compact square (default: a [`crate::Chip`]'s height); the glyph scales with it.
    pub fn size(mut self, side: Pixels) -> Self {
        self.size = Some(side);
        self
    }
    /// Show the tooltip on hover (default on). Turn it off where a parent already explains the badge.
    pub fn tooltip(mut self, show: bool) -> Self {
        self.tooltip = show;
        self
    }

    pub fn state(&self) -> CapState { self.state }
    /// The capability's name: [`Self::label`] or [`cap_label`].
    pub fn name(&self) -> SharedString { self.label.clone().unwrap_or_else(|| cap_label(&self.slug)) }
    /// The accessible label and the tooltip's first line: "Images: provided by Malachite (read_file)".
    pub fn sentence(&self) -> SharedString {
        let mut s = format!("{}: {}", self.name(), self.state.phrase());
        if let Some(tool) = &self.tool {
            s.push_str(&format!(" ({tool})"));
        }
        s.into()
    }
    /// The tooltip's second line: the note, else what the state means.
    pub fn detail(&self) -> SharedString { self.note.clone().unwrap_or_else(|| self.state.meaning().into()) }
}

impl RenderOnce for CapBadge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let chip_h = t.metrics.text_xs + px(10.);
        let sentence = self.sentence();
        let detail = self.detail();
        let id = self.id.clone().unwrap_or_else(|| ElementId::Name(cap_selector(&self.slug).into()));
        let selector = cap_selector(&self.slug);
        let glyph = cap_glyph(&self.slug);
        let base = if self.compact {
            // An icon with alt text.
            square(div().id(id), self.state, glyph, self.size.unwrap_or(chip_h), cx).role(Role::Image).aria_label(sentence.clone())
        } else {
            let color = self.state.color(cx);
            let unavailable = self.state == CapState::Unavailable;
            look(div().id(id), self.state, color, t.metrics.radius_sm)
                // Text: a label's content is its value (AccessKit), so the visible words are read once, as a sentence.
                .role(Role::Label)
                .aria_value(sentence.clone())
                .gap(px(5.))
                .h(chip_h)
                .px(px(7.))
                .text_size(t.metrics.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(glyph_el(glyph, px(12.)).text_color(color))
                // Faint is for the look; the words stay readable (muted text keeps 4.5:1 on light surfaces).
                .child(div().text_color(if unavailable { c.text_muted } else { c.text }).child(self.name()))
                .child(div().text_color(c.text_faint).child("·"))
                .child(div().text_color(if unavailable { c.text_muted } else { color }).font_weight(FontWeight::SEMIBOLD).child(self.state.word()))
        };
        base.aria_description(detail.clone())
            .debug_selector(move || selector)
            .when(self.tooltip, |d| d.tooltip(CapTip::build(sentence, detail)))
    }
}

/// The shared border and fill per state: Native filled, Provided outlined, Unavailable dashed.
fn look(d: Stateful<Div>, state: CapState, color: Hsla, radius: Pixels) -> Stateful<Div> {
    let d = d.flex().flex_none().items_center().rounded(radius).border_1();
    match state {
        CapState::Native => d.border_color(color.opacity(0.45)).bg(color.opacity(0.14)),
        CapState::Provided => d.border_color(color.opacity(0.7)),
        CapState::Unavailable => d.border_dashed().border_color(color.opacity(0.8)),
    }
}

fn glyph_el(glyph: &'static str, size: Pixels) -> Div {
    div().flex_none().font_family(icons::FONT).text_size(size).line_height(size).child(glyph)
}

/// The icon-only square (compact badge and legend sample). Unavailable is struck through as well as dashed; the
/// stroke is darker than the faint glyph so the "no" reads first.
fn square(d: Stateful<Div>, state: CapState, glyph: &'static str, side: Pixels, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    let color = state.color(cx);
    let strike = t.colors.text_muted;
    let side_f = f32::from(side).max(8.);
    let radius = px(f32::from(t.metrics.radius_sm).min(side_f * 0.3));
    look(d, state, color, radius)
        .relative()
        .justify_center()
        .size(px(side_f))
        .text_color(color)
        .child(glyph_el(glyph, px((side_f * 0.6).round().max(8.))))
        .when(state == CapState::Unavailable, |d| {
            d.child(
                canvas(
                    |_, _, _| {},
                    move |b, _, window, _| {
                        let inset = f32::from(b.size.width).min(f32::from(b.size.height)) * 0.2;
                        let mut path = PathBuilder::stroke(px(1.5));
                        path.move_to(point(b.origin.x + px(inset), b.origin.y + px(inset)));
                        path.line_to(point(b.origin.x + b.size.width - px(inset), b.origin.y + b.size.height - px(inset)));
                        if let Ok(path) = path.build() {
                            window.paint_path(path, strike);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
        })
}

/// The tooltip: the sentence, then one muted line that may wrap (the kit's [`crate::Tooltip`] keeps its meta on one
/// line beside the text, too narrow for a fix like "Add a Brave Search or Firecrawl key in Settings → Providers").
struct CapTip {
    title: SharedString,
    detail: SharedString,
}

impl CapTip {
    fn build(title: SharedString, detail: SharedString) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        move |_, cx| cx.new(|_| CapTip { title: title.clone(), detail: detail.clone() }).into()
    }
}

impl Render for CapTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A delayed hover tip must not cover menu actions (as in `Tooltip`).
        if window.context_stack().iter().any(|key| key.contains("ContextMenu")) {
            return div();
        }
        let t = cx.theme();
        div().pl(px(8.)).pt(px(6.)).child(
            div()
                .debug_selector(|| "cap-tip".into())
                .flex()
                .flex_col()
                .max_w(px(380.))
                .gap(px(2.))
                .px(px(10.))
                .py(px(6.))
                .rounded(t.metrics.radius_sm + px(2.))
                .bg(t.colors.elevated)
                .border_1()
                .border_color(t.colors.border_strong)
                .shadow_md()
                .text_size(t.metrics.text_sm)
                .text_color(t.colors.text)
                .font(t.ui_font())
                .child(div().child(self.title.clone()))
                .child(div().text_size(t.metrics.text_xs).text_color(t.colors.text_muted).child(self.detail.clone())),
        )
    }
}

/// The three states side by side, each with a sample square, its word and (by default) what it means. Selectors
/// `cap-legend` and `cap-legend-<state>` (`native`, `provided`, `unavailable`).
#[derive(IntoElement)]
pub struct CapLegend {
    id: ElementId,
    meanings: bool,
}

impl Default for CapLegend {
    fn default() -> Self { Self::new() }
}

impl CapLegend {
    pub fn new() -> Self { Self { id: "cap-legend".into(), meanings: true } }
    /// Element id (default `cap-legend`); needed when one parent shows two legends.
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }
    /// Show what each state means after its word (default on).
    pub fn meanings(mut self, show: bool) -> Self {
        self.meanings = show;
        self
    }
}

impl RenderOnce for CapLegend {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let side = t.metrics.text_xs + px(6.);
        let meanings = self.meanings;
        let items = CapState::ALL.into_iter().enumerate().map(|(i, state)| {
            let selector = format!("cap-legend-{}", state.slug());
            div()
                .id(("cap-legend-item", i))
                .role(Role::ListItem)
                .aria_label(format!("{}: {}", state.word(), state.meaning().to_lowercase()))
                .debug_selector(move || selector)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .child(square(div().id(("cap-legend-sample", i)), state, icons::CAPABILITY, side, cx))
                .child(div().font_weight(FontWeight::MEDIUM).text_color(c.text).child(state.word()))
                .when(meanings, |d| d.child(div().text_color(c.text_muted).child(state.meaning())))
        });
        div()
            .id(self.id)
            .role(Role::List)
            .aria_label("What the capability badges mean")
            .debug_selector(|| "cap-legend".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(6.))
            .text_size(t.metrics.text_xs)
            .children(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_slug_has_its_own_glyph_and_name() {
        use std::collections::HashSet;
        let glyphs: HashSet<_> = CAP_SLUGS.iter().map(|s| cap_glyph(s)).collect();
        let labels: HashSet<_> = CAP_SLUGS.iter().map(|s| cap_label(s)).collect();
        assert_eq!((glyphs.len(), labels.len()), (CAP_SLUGS.len(), CAP_SLUGS.len()), "a glyph or a name is used twice");
        assert!(!glyphs.contains(icons::CAPABILITY), "a known slug fell back to the neutral glyph");
        assert_eq!(cap_label("image_in"), "Images");
        assert_eq!(cap_label("web_fetch"), "Reads web pages");
        assert_eq!(cap_selector("browser"), "cap-browser");
    }

    #[test]
    fn unknown_slugs_are_safe() {
        assert_eq!(cap_glyph("video_in"), icons::CAPABILITY);
        assert_eq!(cap_glyph(""), icons::CAPABILITY);
        assert_eq!(cap_glyph("IMAGE_IN"), icons::CAPABILITY);
        assert_eq!(cap_label("video_in"), "Video in");
        assert_eq!(cap_label("__"), "Capability");
        assert_eq!(cap_label(""), "Capability");
        assert_eq!(cap_label("émoji-out"), "Émoji out");
    }

    #[test]
    fn sentences_name_the_state_and_the_tool() {
        let b = CapBadge::new("image_in", CapState::Provided).tool("read_file");
        assert_eq!(b.sentence(), "Images: provided by Malachite (read_file)");
        assert_eq!(b.detail(), CapState::Provided.meaning());
        let b = CapBadge::new("web_search", CapState::Unavailable).note("Add a Brave Search or Firecrawl key in Settings → Providers");
        assert_eq!(b.sentence(), "Web search: unavailable");
        assert_eq!(b.detail(), "Add a Brave Search or Firecrawl key in Settings → Providers");
        let b = CapBadge::new("web_search", CapState::Native).tool("WebSearch").note("  ");
        assert_eq!(b.sentence(), "Web search: native (WebSearch)");
        assert_eq!(b.detail(), CapState::Native.meaning(), "a blank note is no note");
        assert_eq!(CapBadge::new("x", CapState::Native).tool("").sentence(), "X: native");
        assert_eq!(CapBadge::new("video_in", CapState::Native).label("Video").sentence(), "Video: native");
    }

    #[test]
    fn states_have_distinct_words_in_order() {
        assert!(CapState::Native < CapState::Provided && CapState::Provided < CapState::Unavailable);
        let words: std::collections::HashSet<_> = CapState::ALL.iter().map(|s| s.word()).collect();
        assert_eq!(words.len(), 3);
    }
}
