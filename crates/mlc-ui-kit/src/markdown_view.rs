//! Renders a [`MarkdownDoc`] with GPUI elements styled from the theme.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, ElementId, FontStyle, FontWeight, HighlightStyle, Pixels, SharedString, StrikethroughStyle, UnderlineStyle, Window,
    div, prelude::*, px,
};
use mlc_ui_theme::{ActiveTheme, Theme};

use crate::{
    code_block::CodeBlock,
    display::Divider,
    markdown::{Block, CodeHighlight, ListItem, MarkdownDoc, RichText},
    scroll::ScrollExt,
    select::{Piece, SelectText, auto_area, ground, scroller},
};

type LinkHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;

/// Debug selectors of a markdown table's scroll viewport and of the content inside it
/// (`VisualTestContext::debug_bounds`): the content's left minus the viewport's is how far the table is scrolled.
/// With several tables in one window these name the one drawn last.
pub const MARKDOWN_TABLE_SELECTOR: &str = "markdown-table";
/// See [`MARKDOWN_TABLE_SELECTOR`].
pub const MARKDOWN_TABLE_CONTENT_SELECTOR: &str = "markdown-table-content";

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
    /// How the next text is copied: what separates it from the one before, the marker of the list item it begins, and
    /// how deep in lists it is.
    gap: Cell<&'static str>,
    lead: Cell<SharedString>,
    depth: Cell<usize>,
}

/// Between two blocks.
const BLANK_LINE: &str = "\n\n";

impl Ctx<'_> {
    fn next_id(&self, kind: &'static str) -> ElementId {
        let n = self.counter.get();
        self.counter.set(n + 1);
        ElementId::NamedInteger(kind.into(), n)
    }

    /// `text` as the next text of the document.
    fn piece(&self, text: &str) -> Piece {
        Piece::new(text.to_owned()).gap(self.gap.replace(BLANK_LINE)).lead(self.lead.take())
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
            gap: Cell::new(BLANK_LINE),
            lead: Cell::default(),
            depth: Cell::new(0),
        };
        let select = ElementId::NamedChild(Arc::new(self.id.clone()), "select".into());
        let body = div()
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
            .children(self.doc.blocks.iter().map(|b| render_block(b, &ctx)));
        auto_area(select, ground(body))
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
            ctx.gap.set(BLANK_LINE);
            ctx.lead.take();
            let id = ctx.next_id("md-code");
            let (diff, label) = fence_label(lang.as_deref());
            // Highlighted when the document was parsed (never while drawing). The copy
            // button copies the code as written (tabs kept).
            let block = match ctx.code.get(ix) {
                Some(h) if !diff => CodeBlock::new(id, SharedString::from(h.code.clone())).spans(h.spans.clone()).written(code.clone()),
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
    let depth = ctx.depth.get();
    let rows = items.iter().enumerate().map(|(ix, item)| {
        if ix > 0 || depth > 0 {
            ctx.gap.set("\n");
        }
        ctx.lead.set(
            match (item.checked, ordered) {
                (Some(true), _) => format!("{}[x] ", "  ".repeat(depth)),
                (Some(false), _) => format!("{}[ ] ", "  ".repeat(depth)),
                (None, Some(start)) => format!("{}{}. ", "  ".repeat(depth), start.saturating_add(ix as u64)),
                (None, None) => format!("{}• ", "  ".repeat(depth)),
            }
            .into(),
        );
        ctx.depth.set(depth + 1);
        let blocks: Vec<AnyElement> = item.blocks.iter().map(|b| render_block(b, ctx)).collect();
        ctx.depth.set(depth);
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
                    .children(blocks),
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
                match i {
                    0 if separator => ctx.gap.set("\n"),
                    0 => {}
                    _ => ctx.gap.set("\t"),
                }
                ground(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(8.))
                        .py(px(6.))
                        .when(i > 0, |d| d.border_l_1().border_color(c.border))
                        .children(cell.map(|rt| render_rich(rt, ctx))),
                )
            }))
    };
    // Give wide tables a local scroll viewport, keeping the message at its reading width. A sideways scroller
    // inside a vertical page: a vertical wheel over it scrolls the page (docs/specs/scroll.md). The id is taken
    // here, before the rows draw, so the counter hands out the same numbers it did before.
    let id = ctx.next_id("md-table");
    let along = ElementId::NamedChild(Arc::new(id.clone()), "along".into());
    let table = div()
        .flex()
        .w_full()
        .min_w_0()
        .border_1()
        .border_color(c.border)
        .rounded(ctx.theme.metrics.radius_sm)
        .scroll_x(id)
        .debug_selector(|| MARKDOWN_TABLE_SELECTOR.into())
        .text_size(ctx.theme.metrics.text_sm)
        .line_height(ctx.theme.metrics.text_sm + px(7.))
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .min_w((ctx.theme.metrics.text_sm * (7.7 * ncols as f32)).round())
                .debug_selector(|| MARKDOWN_TABLE_CONTENT_SELECTOR.into())
                .when(!header.is_empty(), |d| d.child(render_row(header, true, false)))
                .children(
                    rows.iter()
                        .enumerate()
                        .map(|(i, r)| render_row(r, false, i > 0 || !header.is_empty())),
                ),
        );
    scroller(along, table).into_any_element()
}

/// Rich inline text, with its links.
fn render_rich(rt: &RichText, ctx: &Ctx) -> AnyElement {
    let t = ctx.theme;
    let c = &t.colors;
    if rt.spans.is_empty() {
        return SelectText::new(ctx.piece(&rt.text)).into_any_element();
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
    let styled = SelectText::new(ctx.piece(&rt.text)).styled(|text| text.with_highlights(highlights).with_font_family_overrides(mono));
    if urls.is_empty() {
        return styled.into_any_element();
    }
    let on_link = ctx.on_link.clone();
    styled
        .links(ctx.next_id("md-text"), ranges, move |ix, window, cx| {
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

/// A wide table is a sideways scroll container inside whatever shows the markdown (a chat message, the release notes,
/// an attachment preview): it moves for a sideways swipe only, and a vertical wheel over it scrolls what is behind it.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, ListAlignment, ListState, ScrollHandle, TestAppContext, Window, div, list, prelude::*, px};

    use super::{MARKDOWN_TABLE_CONTENT_SELECTOR, MARKDOWN_TABLE_SELECTOR, Markdown};
    use crate::test_scene::{open, pause, scrolled, swipe, wheel, y};
    use crate::{ListScrollExt, ScrollExt};

    /// A table of `cols` columns: its minimum width is about `cols` * 100 px.
    fn table(cols: usize) -> String {
        let row = |cell: &str| format!("| {} |\n", (0..cols).map(|i| format!("{cell}{i}")).collect::<Vec<_>>().join(" | "));
        format!("{}|{}\n{}", row("head"), "---|".repeat(cols), row("cell"))
    }

    /// How far the table is scrolled sideways. (Its content starts inside the 1 px border of the box.)
    fn table_x(cx: &mut gpui::VisualTestContext) -> f32 {
        scrolled(cx, MARKDOWN_TABLE_SELECTOR, MARKDOWN_TABLE_CONTENT_SELECTOR).0 - 1.
    }

    fn page(handle: &ScrollHandle, cols: usize) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let handle = handle.clone();
        move |_, _| {
            div()
                .size(px(400.))
                .scroll_y("page")
                .track_scroll(&handle)
                .child(div().h(px(50.)))
                .child(Markdown::new("md", &table(cols)))
                .child(div().h(px(800.)))
                .into_any_element()
        }
    }

    // The table covers y 50..116 of the page: (50, 80) is over it.
    const OVER_TABLE: (f32, f32) = (50., 80.);

    #[gpui::test]
    fn a_wide_table_pans_for_a_swipe_and_a_vertical_wheel_scrolls_the_page(cx: &mut TestAppContext) {
        let pg = ScrollHandle::new();
        let (_, cx) = open(cx, page(&pg, 12));
        let (v, c) = (cx.debug_bounds(MARKDOWN_TABLE_SELECTOR).unwrap(), cx.debug_bounds(MARKDOWN_TABLE_CONTENT_SELECTOR).unwrap());
        assert!(c.size.width > v.size.width + px(300.), "the table is much wider than its box: {:?} in {:?}", c.size, v.size);

        cx.simulate_event(wheel(OVER_TABLE.0, OVER_TABLE.1, -30.));
        assert_eq!((table_x(cx), y(&pg)), (0., -30.), "a vertical wheel over the table scrolls the page, not the table");
        pause(cx);
        // The page moved by 30: the table is at y 20..86 now.
        cx.simulate_event(swipe(OVER_TABLE.0, 50., -40.));
        assert_eq!((table_x(cx), y(&pg)), (-40., -30.), "a swipe pans the table and leaves the page alone");
    }

    #[gpui::test]
    fn a_table_that_fits_scrolls_nothing(cx: &mut TestAppContext) {
        let pg = ScrollHandle::new();
        let (_, cx) = open(cx, page(&pg, 2));
        cx.simulate_event(swipe(OVER_TABLE.0, OVER_TABLE.1, -40.));
        assert_eq!(table_x(cx), 0.);
        cx.simulate_event(wheel(OVER_TABLE.0, OVER_TABLE.1, -30.));
        assert_eq!((table_x(cx), y(&pg)), (0., -30.));
    }

    /// The chat transcript is a `gpui::list` of message rows, and a message may hold a wide table.
    #[gpui::test]
    fn a_wide_table_in_a_transcript_list_lets_the_vertical_wheel_scroll_the_list(cx: &mut TestAppContext) {
        let state = ListState::new(10, ListAlignment::Top, px(200.));
        let st = state.clone();
        let (_, cx) = open(cx, move |_, _| {
            let rows = st.clone();
            div()
                .size(px(400.))
                .child(
                    list(st.clone(), move |ix, _, _| match ix {
                        0 => div().w_full().child(Markdown::new("md", &table(12))).into_any_element(),
                        _ => div().w_full().h(px(100.)).into_any_element(),
                    })
                    .guard_scroll(&rows, "transcript")
                    .size_full(),
                )
                .into_any_element()
        });
        let list_y = |s: &ListState| f32::from(s.scroll_px_offset_for_scrollbar().y);
        cx.simulate_event(wheel(50., 30., -30.));
        assert_eq!(table_x(cx), 0., "the table does not move for a vertical wheel");
        assert_ne!(list_y(&state), 0., "the list does");
        pause(cx);
        cx.simulate_event(swipe(50., 20., -40.));
        assert_eq!(table_x(cx), -40., "a swipe pans the table");
    }
}
