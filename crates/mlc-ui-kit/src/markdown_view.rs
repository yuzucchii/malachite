//! Renders a [`MarkdownDoc`] with GPUI elements styled from the theme.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, ElementId, FontStyle, FontWeight, HighlightStyle, InteractiveText, Pixels,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window, div, prelude::*, px,
};
use mlc_ui_theme::{ActiveTheme, Theme};

use crate::{
    code_block::CodeBlock,
    display::Divider,
    markdown::{Block, CodeHighlight, ListItem, MarkdownDoc, RichText},
};

type LinkHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// Markdown element. `Markdown::new("msg-42", &text)` parses on construction;
/// prefer `Markdown::from_doc(id, cached_doc)` for long/static messages.
#[derive(IntoElement)]
pub struct Markdown {
    id: ElementId,
    doc: Arc<MarkdownDoc>,
    text_size: Option<Pixels>,
    selectable_code: bool,
    on_link: Option<LinkHandler>,
}

impl Markdown {
    pub fn new(id: impl Into<ElementId>, source: &str) -> Self {
        Self::from_doc(id, Arc::new(MarkdownDoc::parse(source)))
    }
    pub fn from_doc(id: impl Into<ElementId>, doc: Arc<MarkdownDoc>) -> Self {
        Self { id: id.into(), doc, text_size: None, selectable_code: true, on_link: None }
    }
    /// Base text size (default: theme `text_base`).
    pub fn text_size(mut self, size: Pixels) -> Self {
        self.text_size = Some(size);
        self
    }
    /// Show copy buttons on fenced code blocks (default true).
    pub fn code_copy_buttons(mut self, on: bool) -> Self {
        self.selectable_code = on;
        self
    }
    /// Link click handler (default: open in the system browser).
    pub fn on_link(mut self, f: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_link = Some(Rc::new(f));
        self
    }
}

struct Ctx<'a> {
    theme: &'a Theme,
    base: Pixels,
    counter: Cell<u64>,
    on_link: LinkHandler,
    copy: bool,
    /// The document's highlighted code blocks, and the next one to draw.
    code: &'a [CodeHighlight],
    code_ix: Cell<usize>,
}

impl Ctx<'_> {
    fn next_id(&self, kind: &'static str) -> ElementId {
        let n = self.counter.get();
        self.counter.set(n + 1);
        ElementId::NamedInteger(kind.into(), n)
    }
}

impl RenderOnce for Markdown {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme().clone();
        let base = self.text_size.unwrap_or(theme.metrics.text_base);
        let ctx = Ctx {
            theme: &theme,
            base,
            counter: Cell::new(0),
            on_link: self.on_link.unwrap_or_else(|| Rc::new(|url: &str, _: &mut Window, cx: &mut App| cx.open_url(url))),
            copy: self.selectable_code,
            code: &self.doc.code,
            code_ix: Cell::new(0),
        };
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap(px(8.))
            .w_full()
            .min_w_0()
            .text_size(base)
            .line_height((base * 1.5).round())
            .text_color(theme.colors.text)
            .children(self.doc.blocks.iter().map(|b| render_block(b, &ctx)))
    }
}

fn render_block(block: &Block, ctx: &Ctx) -> AnyElement {
    let t = ctx.theme;
    let c = &t.colors;
    match block {
        Block::Heading { level, text } => {
            let size = match level {
                1 => t.metrics.text_xl,
                2 => t.metrics.text_lg + px(1.),
                3 => t.metrics.text_lg,
                _ => ctx.base,
            };
            div()
                .pt(if *level <= 2 { px(6.) } else { px(2.) })
                .text_size(size)
                .line_height((size * 1.35).round())
                .font_weight(if *level <= 2 { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                .child(render_rich(text, ctx))
                .into_any_element()
        }
        Block::Paragraph(text) => div().w_full().min_w_0().child(render_rich(text, ctx)).into_any_element(),
        Block::List { ordered, items } => render_list(*ordered, items, ctx),
        Block::CodeBlock { lang, code } => {
            let ix = ctx.code_ix.get();
            ctx.code_ix.set(ix + 1);
            let id = ctx.next_id("md-code");
            // Highlighted when the document was parsed (never while drawing).
            let block = match ctx.code.get(ix) {
                Some(h) => CodeBlock::new(id, SharedString::from(h.code.clone())).spans(h.spans.clone()).copy_text(code.clone()),
                None => CodeBlock::new(id, code.clone()),
            };
            block.maybe_lang(lang.clone()).copy_button(ctx.copy).header(lang.is_some() || ctx.copy).into_any_element()
        }
        Block::Quote(blocks) => div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .pl(px(12.))
            .border_l_2()
            .border_color(c.border_strong)
            .text_color(c.text_muted)
            .children(blocks.iter().map(|b| render_block(b, ctx)))
            .into_any_element(),
        Block::Rule => div().py(px(4.)).child(Divider::horizontal()).into_any_element(),
        Block::Table { header, rows } => render_table(header, rows, ctx),
    }
}

fn render_list(ordered: Option<u64>, items: &[ListItem], ctx: &Ctx) -> AnyElement {
    let c = &ctx.theme.colors;
    let rows = items.iter().enumerate().map(|(ix, item)| {
        let marker: SharedString = match (item.checked, ordered) {
            (Some(true), _) => "☑".into(),
            (Some(false), _) => "☐".into(),
            (None, Some(start)) => format!("{}.", start + ix as u64).into(),
            (None, None) => "•".into(),
        };
        div()
            .flex()
            .gap(px(6.))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .min_w(px(16.))
                    .text_color(if item.checked == Some(true) { c.success } else { c.text_muted })
                    .child(marker),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .children(item.blocks.iter().map(|b| render_block(b, ctx))),
            )
    });
    div().flex().flex_col().gap(px(3.)).pl(px(4.)).children(rows).into_any_element()
}

fn render_table(header: &[RichText], rows: &[Vec<RichText>], ctx: &Ctx) -> AnyElement {
    let c = &ctx.theme.colors;
    let ncols = header.len().max(rows.iter().map(|r| r.len()).max().unwrap_or(0)).max(1);
    let render_row = |cells: &[RichText], head: bool| {
        div()
            .flex()
            .w_full()
            .when(head, |d| d.bg(c.surface).font_weight(FontWeight::SEMIBOLD))
            .border_b_1()
            .border_color(c.border)
            .children((0..ncols).map(|i| {
                let cell = cells.get(i);
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(8.))
                    .py(px(4.))
                    .when(i > 0, |d| d.border_l_1().border_color(c.border))
                    .children(cell.map(|rt| render_rich(rt, ctx)))
            }))
    };
    div()
        .flex()
        .flex_col()
        .w_full()
        .border_1()
        .border_color(c.border)
        .rounded(ctx.theme.metrics.radius_sm)
        .overflow_hidden()
        .text_size(ctx.theme.metrics.text_sm)
        .when(!header.is_empty(), |d| d.child(render_row(header, true)))
        .children(rows.iter().map(|r| render_row(r, false)))
        .into_any_element()
}

/// Rich inline text → StyledText (or InteractiveText when it has links).
fn render_rich(rt: &RichText, ctx: &Ctx) -> AnyElement {
    let t = ctx.theme;
    let c = &t.colors;
    if rt.spans.is_empty() {
        return StyledText::new(SharedString::from(rt.text.clone())).into_any_element();
    }
    let mut highlights = Vec::with_capacity(rt.spans.len());
    let mut mono = Vec::new();
    for span in &rt.spans {
        let s = &span.style;
        let mut hl = HighlightStyle::default();
        if s.bold {
            hl.font_weight = Some(FontWeight::BOLD);
        }
        if s.italic {
            hl.font_style = Some(FontStyle::Italic);
        }
        if s.strike {
            hl.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
        }
        if s.code {
            hl.background_color = Some(c.code_bg);
            hl.color = Some(c.code_text);
            mono.push((span.range.clone(), t.fonts.mono.clone()));
        }
        if s.link.is_some() {
            hl.color = Some(c.accent_hover);
            hl.underline = Some(UnderlineStyle { thickness: px(1.), color: Some(c.accent.opacity(0.6)), wavy: false });
        }
        highlights.push((span.range.clone(), hl));
    }
    let styled = StyledText::new(SharedString::from(rt.text.clone()))
        .with_highlights(highlights)
        .with_font_family_overrides(mono);
    let links = rt.links();
    if links.is_empty() {
        return styled.into_any_element();
    }
    let ranges = links.iter().map(|(r, _)| r.clone()).collect();
    let urls: Vec<String> = links.into_iter().map(|(_, u)| u).collect();
    let on_link = ctx.on_link.clone();
    InteractiveText::new(ctx.next_id("md-text"), styled)
        .on_click(ranges, move |ix, window, cx| {
            if let Some(url) = urls.get(ix) {
                on_link(url, window, cx);
            }
        })
        .into_any_element()
}
