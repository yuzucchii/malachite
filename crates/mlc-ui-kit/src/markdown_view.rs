//! Renders a [`MarkdownDoc`] with GPUI elements styled from the theme.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, ElementId, FontStyle, FontWeight, HighlightStyle, InteractiveText, Pixels, SharedString, StrikethroughStyle,
    StyledText, UnderlineStyle, Window, div, prelude::*, px,
};
use mlc_ui_theme::{ActiveTheme, Theme};

use crate::{
    code_block::CodeBlock,
    display::Divider,
    markdown::{Block, CodeHighlight, ListItem, MarkdownDoc, RichText},
    scroll::ScrollExt,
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
        Self {
            id: id.into(),
            doc,
            text_size: None,
            selectable_code: true,
            on_link: None,
        }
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
            on_link: self
                .on_link
                .unwrap_or_else(|| Rc::new(|url: &str, _: &mut Window, cx: &mut App| cx.open_url(url))),
            copy: self.selectable_code,
            code: &self.doc.code,
            code_ix: Cell::new(0),
        };
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap((base * 0.85).round())
            .w_full()
            .min_w_0()
            .text_size(base)
            .font_family(theme.fonts.ui.clone())
            .line_height((base * 1.6).round())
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
                1 => (ctx.base * 1.6).round(),
                2 => (ctx.base * 1.35).round(),
                3 => (ctx.base * 1.15).round(),
                _ => ctx.base,
            };
            div()
                .min_w_0()
                .pt(if *level <= 2 { px(5.) } else { px(2.) })
                .text_size(size)
                .line_height((size * 1.35).round())
                .font_weight(FontWeight::SEMIBOLD)
                .child(render_rich(text, ctx))
                .into_any_element()
        }
        Block::Paragraph(text) => div().w_full().min_w_0().child(render_rich(text, ctx)).into_any_element(),
        Block::List { ordered, items } => render_list(*ordered, items, ctx),
        Block::CodeBlock { lang, code } => {
            // Advance for every code block (diff or not): `doc.code` has one entry per block.
            let ix = ctx.code_ix.get();
            ctx.code_ix.set(ix + 1);
            let id = ctx.next_id("md-code");
            let (diff, label) = fence_label(lang.as_deref());
            // Highlighted when the document was parsed (never while drawing). The copy
            // button copies the code as written (tabs kept).
            let block = match ctx.code.get(ix) {
                Some(h) if !diff => CodeBlock::new(id, SharedString::from(h.code.clone())).spans(h.spans.clone()).copy_text(code.clone()),
                _ => CodeBlock::new(id, code.clone()),
            };
            block
                .diff(diff)
                // Keep large plain fences on the single-text layout path.
                .line_numbers(diff || numbered_fence(code))
                .maybe_lang(label.map(str::to_owned))
                .copy_button(ctx.copy)
                .header(lang.is_some() || ctx.copy)
                .into_any_element()
        }
        Block::Quote(blocks) => div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(8.))
            .px(px(12.))
            .py(px(6.))
            .bg(c.surface)
            .border_l_2()
            .border_color(c.accent)
            .text_color(c.text_muted)
            .children(blocks.iter().map(|b| render_block(b, ctx)))
            .into_any_element(),
        Block::Rule => div().py(px(4.)).child(Divider::horizontal()).into_any_element(),
        Block::Table { header, rows } => render_table(header, rows, ctx),
    }
}

/// How a fence label draws: `diff` / `diff:path` → a diff (labelled with the path), else code.
fn fence_label(lang: Option<&str>) -> (bool, Option<&str>) {
    let file = lang.and_then(|l| l.strip_prefix("diff:"));
    (file.is_some() || lang == Some("diff"), file.or(lang))
}

fn numbered_fence(code: &str) -> bool {
    matches!(code.lines().take(201).count(), 4..=200)
}

fn render_list(ordered: Option<u64>, items: &[ListItem], ctx: &Ctx) -> AnyElement {
    let c = &ctx.theme.colors;
    let marker_width = ordered.map_or(ctx.base + px(1.), |start| {
        let last = start.saturating_add(items.len().saturating_sub(1) as u64);
        (ctx.base * (last.max(1).ilog10() as f32 + 2.) * 0.68).round()
    });
    let rows = items.iter().enumerate().map(|(ix, item)| {
        let marker: SharedString = match (item.checked, ordered) {
            (Some(true), _) => crate::icons::CHECK_BOX.into(),
            (Some(false), _) => crate::icons::BOX.into(),
            (None, Some(start)) => format!("{}.", start.saturating_add(ix as u64)).into(),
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
                    .w(marker_width)
                    .flex()
                    .justify_end()
                    .when(item.checked.is_some(), |d| {
                        d.font_family(crate::icons::FONT).text_size(ctx.base + px(1.))
                    })
                    .when(ordered.is_some() && item.checked.is_none(), |d| {
                        d.font_family(ctx.theme.fonts.mono.clone())
                    })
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
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .min_w_0()
        .children(rows)
        .into_any_element()
}

fn render_table(header: &[RichText], rows: &[Vec<RichText>], ctx: &Ctx) -> AnyElement {
    let c = &ctx.theme.colors;
    let ncols = header.len().max(rows.iter().map(|r| r.len()).max().unwrap_or(0)).max(1);
    let render_row = |cells: &[RichText], head: bool, separator: bool| {
        div()
            .flex()
            .w_full()
            .when(head, |d| d.bg(c.surface).font_weight(FontWeight::SEMIBOLD))
            .when(separator, |d| d.border_t_1().border_color(c.border))
            .children((0..ncols).map(|i| {
                let cell = cells.get(i);
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(8.))
                    .py(px(6.))
                    .when(i > 0, |d| d.border_l_1().border_color(c.border))
                    .children(cell.map(|rt| render_rich(rt, ctx)))
            }))
    };
    // Give wide tables a local scroll viewport, keeping the message at its reading width. A sideways scroller
    // inside a vertical page: a vertical wheel over it scrolls the page (docs/specs/scroll.md). The id is taken
    // here, before the rows draw, so the counter hands out the same numbers it did before.
    div()
        .flex()
        .w_full()
        .min_w_0()
        .border_1()
        .border_color(c.border)
        .rounded(ctx.theme.metrics.radius_sm)
        .scroll_x(ctx.next_id("md-table"))
        .text_size(ctx.theme.metrics.text_sm)
        .line_height(ctx.theme.metrics.text_sm + px(7.))
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .min_w((ctx.theme.metrics.text_sm * (7.7 * ncols as f32)).round())
                .when(!header.is_empty(), |d| d.child(render_row(header, true, false)))
                .children(
                    rows.iter()
                        .enumerate()
                        .map(|(i, r)| render_row(r, false, i > 0 || !header.is_empty())),
                ),
        )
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
    let mut ranges = Vec::new();
    let mut urls = Vec::new();
    for span in &rt.spans {
        let s = &span.style;
        let mut hl = HighlightStyle::default();
        if s.bold {
            hl.font_weight = Some(FontWeight::SEMIBOLD);
        }
        if s.italic {
            hl.font_style = Some(FontStyle::Italic);
        }
        if s.strike {
            hl.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.),
                color: None,
            });
        }
        if s.code {
            hl.background_color = Some(c.hover);
            hl.color = Some(c.code_text);
            mono.push((span.range.clone(), t.fonts.mono.clone()));
        }
        if let Some(url) = &s.link {
            ranges.push(span.range.clone());
            urls.push(url.clone());
            hl.color = Some(c.accent_hover);
            hl.underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(c.accent.opacity(0.6)),
                wavy: false,
            });
        }
        highlights.push((span.range.clone(), hl));
    }
    let styled = StyledText::new(SharedString::from(rt.text.clone()))
        .with_highlights(highlights)
        .with_font_family_overrides(mono);
    if urls.is_empty() {
        return styled.into_any_element();
    }
    let on_link = ctx.on_link.clone();
    InteractiveText::new(ctx.next_id("md-text"), styled)
        .on_click(ranges, move |ix, window, cx| {
            if let Some(url) = urls.get(ix) {
                on_link(url, window, cx);
            }
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{fence_label, numbered_fence};
    use crate::{
        SyntaxToken::{self, *},
        code_block::highlighted_lines,
        markdown::{Block, MarkdownDoc},
    };

    #[test]
    fn diff_fences_are_labelled_with_their_path() {
        assert_eq!(fence_label(Some("diff:src/a.rs")), (true, Some("src/a.rs")));
        assert_eq!(fence_label(Some("diff")), (true, Some("diff")));
        assert_eq!(fence_label(Some("rust")), (false, Some("rust")));
        assert_eq!(fence_label(Some("crates/x/src/main.rs")), (false, Some("crates/x/src/main.rs")));
        assert_eq!(fence_label(None), (false, None));
    }

    /// A fence of 4..=200 lines draws in line-number mode, and keeps the spans
    /// highlighted when the document was parsed, cut per line.
    #[test]
    fn numbered_fences_keep_their_highlighting() {
        let doc = MarkdownDoc::parse("```rust\nfn a() {\n\tlet x = 1;\n\tx\n}\n// end\n```\n\n```src/lib.rs\nfn b() {}\n```\n");
        let Block::CodeBlock { lang, code } = &doc.blocks[0] else { panic!("{:?}", doc.blocks) };
        assert!(numbered_fence(code), "5 lines");
        assert_eq!(fence_label(lang.as_deref()), (false, Some("rust")));
        let h = &doc.code[0];
        let rows: Vec<Vec<(&str, SyntaxToken)>> = highlighted_lines(&h.code, Some(&h.spans))
            .map(|(line, hl)| hl.into_iter().map(|(r, t)| (&line[r], t)).collect())
            .collect();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], [("fn", Keyword)]);
        assert_eq!(rows[1], [("let", Keyword), ("1", Number)], "tabs expanded, spans still line up");
        assert!(rows[2].is_empty() && rows[3].is_empty());
        assert_eq!(rows[4], [("// end", Comment)]);
        // A fence labelled with a path is highlighted by its extension.
        assert_eq!(&doc.code[1].code[doc.code[1].spans[0].0.clone()], "fn");
    }

    #[test]
    fn standard_fences_only_build_rows_for_medium_snippets() {
        assert!(!numbered_fence("a\nb\nc\n"));
        assert!(numbered_fence("a\nb\nc\nd\n"));
        assert!(numbered_fence(&"x\n".repeat(200)));
        assert!(!numbered_fence(&"x\n".repeat(201)));
    }
}
