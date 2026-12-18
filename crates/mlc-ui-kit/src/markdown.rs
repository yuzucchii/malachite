//! Markdown → block model (pure, GPUI-free). Rendering lives in
//! [`crate::markdown_view`].

use std::ops::Range;
use std::sync::Arc;

use crate::highlight::{SyntaxSpan, fence_language, highlight};

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// Inline style flags for a span of [`RichText`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    /// Link destination, if this span is inside a link.
    pub link: Option<String>,
}

impl InlineStyle {
    pub fn is_plain(&self) -> bool {
        *self == InlineStyle::default()
    }
}

/// A styled byte range of [`RichText::text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub style: InlineStyle,
}

/// Flat text with non-overlapping, sorted style spans (plain text has no span).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichText {
    pub text: String,
    pub spans: Vec<Span>,
}

impl RichText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), spans: Vec::new() }
    }

    fn push(&mut self, s: &str, style: &InlineStyle) {
        if s.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(s);
        let end = self.text.len();
        if style.is_plain() {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.range.end == start
            && last.style == *style
        {
            last.range.end = end;
            return;
        }
        self.spans.push(Span { range: start..end, style: style.clone() });
    }

    /// Spans that carry a link, as `(range, url)`.
    pub fn links(&self) -> Vec<(Range<usize>, String)> {
        self.spans
            .iter()
            .filter_map(|s| s.style.link.clone().map(|l| (s.range.clone(), l)))
            .collect()
    }

    fn trim_end(&mut self) {
        let trimmed = self.text.trim_end().len();
        self.text.truncate(trimmed);
        self.spans.retain_mut(|s| {
            s.range.end = s.range.end.min(trimmed);
            s.range.start < s.range.end
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    /// `Some(checked)` for task-list items (`- [x]`).
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

/// Block-level markdown element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, text: RichText },
    Paragraph(RichText),
    /// `ordered = Some(start)` for numbered lists.
    List { ordered: Option<u64>, items: Vec<ListItem> },
    CodeBlock { lang: Option<String>, code: String },
    Quote(Vec<Block>),
    Table { header: Vec<RichText>, rows: Vec<Vec<RichText>> },
    Rule,
}

/// A fenced code block as drawn: tabs expanded, highlighted once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeHighlight {
    /// The code with tabs expanded to four spaces (what the block shows).
    pub code: Arc<str>,
    /// Spans over `code` (empty without a language or for unknown ones). The fence label may
    /// be a path (`src/main.rs`): its extension names the language ([`fence_language`]).
    pub spans: Arc<[SyntaxSpan]>,
}

/// A parsed markdown document. Cheap to keep around (cache it per message):
/// fenced code blocks are highlighted when it is parsed, not when it is drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MarkdownDoc {
    pub blocks: Vec<Block>,
    /// One entry per [`Block::CodeBlock`], depth first in document order (the
    /// order [`crate::markdown_view`] draws them in).
    pub code: Vec<CodeHighlight>,
}

impl MarkdownDoc {
    pub fn parse(source: &str) -> Self {
        let blocks = parse_markdown(source);
        let code = code_highlights(&blocks);
        Self { blocks, code }
    }

    /// Concatenated plain text (for copy / search).
    pub fn plain_text(&self) -> String {
        fn walk(blocks: &[Block], out: &mut String) {
            for b in blocks {
                match b {
                    Block::Heading { text, .. } | Block::Paragraph(text) => {
                        out.push_str(&text.text);
                        out.push('\n');
                    }
                    Block::List { items, .. } => {
                        for it in items {
                            walk(&it.blocks, out);
                        }
                    }
                    Block::CodeBlock { code, .. } => {
                        out.push_str(code);
                        out.push('\n');
                    }
                    Block::Quote(inner) => walk(inner, out),
                    Block::Table { header, rows } => {
                        for row in std::iter::once(header).chain(rows.iter()) {
                            let cells: Vec<&str> = row.iter().map(|c| c.text.as_str()).collect();
                            out.push_str(&cells.join("\t"));
                            out.push('\n');
                        }
                    }
                    Block::Rule => out.push('\n'),
                }
            }
        }
        let mut s = String::new();
        walk(&self.blocks, &mut s);
        s
    }
}

/// [`CodeHighlight`]s of every code block of `blocks`, depth first.
pub fn code_highlights(blocks: &[Block]) -> Vec<CodeHighlight> {
    fn walk(blocks: &[Block], out: &mut Vec<CodeHighlight>) {
        for b in blocks {
            match b {
                Block::CodeBlock { lang, code } => {
                    let code: Arc<str> = if code.contains('\t') { code.replace('\t', "    ").into() } else { code.as_str().into() };
                    let spans = lang.as_deref().map(|l| highlight(&code, fence_language(l))).unwrap_or_default();
                    out.push(CodeHighlight { code, spans: spans.into() });
                }
                Block::List { items, .. } => items.iter().for_each(|it| walk(&it.blocks, out)),
                Block::Quote(inner) => walk(inner, out),
                Block::Heading { .. } | Block::Paragraph(_) | Block::Table { .. } | Block::Rule => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(blocks, &mut out);
    out
}

enum Container {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List { ordered: Option<u64>, items: Vec<ListItem> },
    Item { checked: Option<bool>, blocks: Vec<Block> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineKind {
    Paragraph,
    Heading(u8),
    Cell,
}

struct Builder {
    stack: Vec<Container>,
    inline: Option<(InlineKind, RichText)>,
    style: InlineStyle,
    bold: usize,
    italic: usize,
    strike: usize,
    links: Vec<String>,
    code: Option<(Option<String>, String)>,
    table: Option<(Vec<RichText>, Vec<Vec<RichText>>)>,
    row: Vec<RichText>,
    in_head: bool,
}

impl Builder {
    fn new() -> Self {
        Self {
            stack: vec![Container::Root(Vec::new())],
            inline: None,
            style: InlineStyle::default(),
            bold: 0,
            italic: 0,
            strike: 0,
            links: Vec::new(),
            code: None,
            table: None,
            row: Vec::new(),
            in_head: false,
        }
    }

    fn refresh_style(&mut self) {
        self.style.bold = self.bold > 0;
        self.style.italic = self.italic > 0;
        self.style.strike = self.strike > 0;
        self.style.link = self.links.last().cloned();
    }

    fn push_block(&mut self, block: Block) {
        match self.stack.last_mut() {
            Some(Container::Root(b)) | Some(Container::Quote(b)) => b.push(block),
            Some(Container::Item { blocks, .. }) => blocks.push(block),
            Some(Container::List { items, .. }) => {
                // Shouldn't happen (blocks inside a list belong to an item).
                items.push(ListItem { checked: None, blocks: vec![block] });
            }
            None => {}
        }
    }

    fn flush_inline(&mut self) {
        if let Some((kind, mut text)) = self.inline.take() {
            text.trim_end();
            match kind {
                InlineKind::Paragraph => {
                    if !text.text.is_empty() {
                        self.push_block(Block::Paragraph(text));
                    }
                }
                InlineKind::Heading(level) => self.push_block(Block::Heading { level, text }),
                InlineKind::Cell => self.row.push(text),
            }
        }
    }

    fn text(&mut self, s: &str) {
        if let Some((_, buf)) = &mut self.code {
            buf.push_str(s);
            return;
        }
        if self.inline.is_none() {
            self.inline = Some((InlineKind::Paragraph, RichText::default()));
        }
        let style = self.style.clone();
        if let Some((_, rt)) = &mut self.inline {
            rt.push(s, &style);
        }
    }

    fn inline_code(&mut self, s: &str) {
        if self.inline.is_none() {
            self.inline = Some((InlineKind::Paragraph, RichText::default()));
        }
        let mut style = self.style.clone();
        style.code = true;
        if let Some((_, rt)) = &mut self.inline {
            rt.push(s, &style);
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.flush_inline();
                self.inline = Some((InlineKind::Paragraph, RichText::default()));
            }
            Tag::Heading { level, .. } => {
                self.flush_inline();
                self.inline = Some((InlineKind::Heading(level as u8), RichText::default()));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.stack.push(Container::Quote(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        let l = l.split_whitespace().next().unwrap_or("").to_string();
                        (!l.is_empty()).then_some(l)
                    }
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::HtmlBlock => self.flush_inline(),
            Tag::List(start) => {
                self.flush_inline();
                self.stack.push(Container::List { ordered: start, items: Vec::new() });
            }
            Tag::Item => {
                self.flush_inline();
                self.stack.push(Container::Item { checked: None, blocks: Vec::new() });
            }
            Tag::Table(_) => {
                self.flush_inline();
                self.table = Some((Vec::new(), Vec::new()));
            }
            Tag::TableHead => {
                self.in_head = true;
                self.row.clear();
            }
            Tag::TableRow => self.row.clear(),
            Tag::TableCell => {
                self.inline = Some((InlineKind::Cell, RichText::default()));
            }
            Tag::Emphasis => {
                self.italic += 1;
                self.refresh_style();
            }
            Tag::Strong => {
                self.bold += 1;
                self.refresh_style();
            }
            Tag::Strikethrough => {
                self.strike += 1;
                self.refresh_style();
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.links.push(dest_url.to_string());
                self.refresh_style();
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush_inline(),
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(Container::Quote(blocks)) = self.stack.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, mut code)) = self.code.take() {
                    if code.ends_with('\n') {
                        code.pop();
                    }
                    self.push_block(Block::CodeBlock { lang, code });
                }
            }
            TagEnd::HtmlBlock => self.flush_inline(),
            TagEnd::List(_) => {
                self.flush_inline();
                if let Some(Container::List { ordered, items }) = self.stack.pop() {
                    self.push_block(Block::List { ordered, items });
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                if let Some(Container::Item { checked, blocks }) = self.stack.pop()
                    && let Some(Container::List { items, .. }) = self.stack.last_mut()
                {
                    items.push(ListItem { checked, blocks });
                }
            }
            TagEnd::TableCell => self.flush_inline(),
            TagEnd::TableHead => {
                self.in_head = false;
                if let Some((header, _)) = &mut self.table {
                    *header = std::mem::take(&mut self.row);
                }
            }
            TagEnd::TableRow => {
                if let Some((_, rows)) = &mut self.table {
                    rows.push(std::mem::take(&mut self.row));
                }
            }
            TagEnd::Table => {
                if let Some((header, rows)) = self.table.take() {
                    self.push_block(Block::Table { header, rows });
                }
            }
            TagEnd::Emphasis => {
                self.italic = self.italic.saturating_sub(1);
                self.refresh_style();
            }
            TagEnd::Strong => {
                self.bold = self.bold.saturating_sub(1);
                self.refresh_style();
            }
            TagEnd::Strikethrough => {
                self.strike = self.strike.saturating_sub(1);
                self.refresh_style();
            }
            TagEnd::Link | TagEnd::Image => {
                self.links.pop();
                self.refresh_style();
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush_inline();
        if let Some((lang, code)) = self.code.take() {
            self.push_block(Block::CodeBlock { lang, code });
        }
        // Unwind any unclosed containers (defensive; pulldown always closes).
        while self.stack.len() > 1 {
            match self.stack.pop() {
                Some(Container::Quote(b)) => self.push_block(Block::Quote(b)),
                Some(Container::List { ordered, items }) => self.push_block(Block::List { ordered, items }),
                Some(Container::Item { checked, blocks }) => {
                    if let Some(Container::List { items, .. }) = self.stack.last_mut() {
                        items.push(ListItem { checked, blocks });
                    } else {
                        for b in blocks {
                            self.push_block(b);
                        }
                    }
                }
                _ => {}
            }
        }
        match self.stack.pop() {
            Some(Container::Root(b)) => b,
            _ => Vec::new(),
        }
    }
}

/// Parse markdown (CommonMark + tables, strikethrough, task lists).
pub fn parse_markdown(source: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut b = Builder::new();
    for event in Parser::new_ext(source, opts) {
        match event {
            Event::Start(tag) => b.start(tag),
            Event::End(tag) => b.end(tag),
            Event::Text(t) => b.text(&t),
            Event::Code(t) => b.inline_code(&t),
            Event::InlineMath(t) | Event::DisplayMath(t) => b.inline_code(&t),
            Event::Html(t) | Event::InlineHtml(t) => b.text(&t),
            Event::FootnoteReference(t) => b.text(&format!("[{t}]")),
            Event::SoftBreak => b.text(" "),
            Event::HardBreak => b.text("\n"),
            Event::Rule => {
                b.flush_inline();
                b.push_block(Block::Rule);
            }
            Event::TaskListMarker(checked) => {
                if let Some(Container::Item { checked: c, .. }) = b.stack.last_mut() {
                    *c = Some(checked);
                }
            }
        }
    }
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn para(blocks: &[Block], ix: usize) -> &RichText {
        match &blocks[ix] {
            Block::Paragraph(t) => t,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn headings_and_paragraphs() {
        let b = parse_markdown("# Title\n\nHello *world* and **bold**.\nnext line");
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], Block::Heading { level: 1, text: RichText::plain("Title") });
        let p = para(&b, 1);
        assert_eq!(p.text, "Hello world and bold. next line");
        assert_eq!(p.spans.len(), 2);
        assert_eq!(&p.text[p.spans[0].range.clone()], "world");
        assert!(p.spans[0].style.italic);
        assert_eq!(&p.text[p.spans[1].range.clone()], "bold");
        assert!(p.spans[1].style.bold);
    }

    #[test]
    fn inline_code_and_links() {
        let b = parse_markdown("Run `cargo test` then see [docs](https://x.y/z).");
        let p = para(&b, 0);
        assert_eq!(p.text, "Run cargo test then see docs.");
        let code = p.spans.iter().find(|s| s.style.code).unwrap();
        assert_eq!(&p.text[code.range.clone()], "cargo test");
        let links = p.links();
        assert_eq!(links.len(), 1);
        assert_eq!(&p.text[links[0].0.clone()], "docs");
        assert_eq!(links[0].1, "https://x.y/z");
    }

    #[test]
    fn fenced_code_blocks() {
        let b = parse_markdown("```rust title\nfn main() {}\n```\n\n    indented\n");
        assert_eq!(b[0], Block::CodeBlock { lang: Some("rust".into()), code: "fn main() {}".into() });
        assert_eq!(b[1], Block::CodeBlock { lang: None, code: "indented".into() });
    }

    #[test]
    fn unterminated_code_block_while_streaming() {
        let b = parse_markdown("text\n\n```py\nprint(1)\n");
        assert_eq!(b.len(), 2);
        assert!(matches!(&b[1], Block::CodeBlock { lang: Some(l), code } if l == "py" && code == "print(1)"));
    }

    #[test]
    fn tight_and_nested_lists() {
        let b = parse_markdown("- one\n- two\n  1. a\n  2. b\n- [x] done\n");
        let Block::List { ordered: None, items } = &b[0] else { panic!("{b:?}") };
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].blocks, vec![Block::Paragraph(RichText::plain("one"))]);
        assert_eq!(items[1].blocks.len(), 2);
        let Block::List { ordered: Some(1), items: sub } = &items[1].blocks[1] else {
            panic!("{:?}", items[1].blocks)
        };
        assert_eq!(sub.len(), 2);
        assert_eq!(items[2].checked, Some(true));
        assert_eq!(items[2].blocks, vec![Block::Paragraph(RichText::plain("done"))]);
    }

    #[test]
    fn quotes_rules_tables() {
        let b = parse_markdown("> quoted\n\n---\n\n| a | b |\n|---|---|\n| 1 | **2** |\n");
        assert_eq!(b[0], Block::Quote(vec![Block::Paragraph(RichText::plain("quoted"))]));
        assert_eq!(b[1], Block::Rule);
        let Block::Table { header, rows } = &b[2] else { panic!("{b:?}") };
        assert_eq!(header.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1].text, "2");
        assert!(rows[0][1].spans[0].style.bold);
    }

    #[test]
    fn nested_styles_split_spans() {
        let b = parse_markdown("**bold *both* ~~gone~~**");
        let p = para(&b, 0);
        assert_eq!(p.text, "bold both gone");
        let both = p.spans.iter().find(|s| &p.text[s.range.clone()] == "both").unwrap();
        assert!(both.style.bold && both.style.italic);
        let gone = p.spans.iter().find(|s| &p.text[s.range.clone()] == "gone").unwrap();
        assert!(gone.style.strike && gone.style.bold);
    }

    #[test]
    fn hard_breaks_and_plain_text() {
        let doc = MarkdownDoc::parse("a  \nb\n\n```\ncode\n```");
        assert_eq!(para(&doc.blocks, 0).text, "a\nb");
        assert_eq!(doc.plain_text(), "a\nb\ncode\n");
    }

    #[test]
    fn code_blocks_are_highlighted_once_when_parsed() {
        let src = "```rust\nfn a() {}\n```\n\n- item\n\n  ```\n  plain\n  ```\n\n> ```py\n> \tdef b(): pass\n> ```\n";
        let doc = MarkdownDoc::parse(src);
        // Depth first, in document order: the top block, the list's, the quote's.
        assert_eq!(doc.code.len(), 3);
        assert_eq!(&*doc.code[0].code, "fn a() {}");
        assert_eq!(&doc.code[0].code[doc.code[0].spans[0].0.clone()], "fn");
        assert!(doc.code[1].spans.is_empty(), "no language, no spans");
        assert_eq!(&*doc.code[2].code, "    def b(): pass", "tabs expanded, spans over what is drawn");
        assert_eq!(&doc.code[2].code[doc.code[2].spans[0].0.clone()], "def");
    }
}
