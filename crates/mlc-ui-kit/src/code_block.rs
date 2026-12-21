//! Monospace code / tool-output block on `code_bg`, with optional header,
//! copy button, syntax highlighting, diff coloring and line numbers.

use std::{ops::Range, sync::Arc};

use gpui::{AnyElement, App, ElementId, FontWeight, Hsla, Pixels, SharedString, StyledText, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

use crate::{
    copy_button::CopyButton,
    highlight::{self, SyntaxSpan, SyntaxToken},
    icons,
    scroll::ScrollExt,
    tooltip::Tooltip,
};

/// Debug selector of a code block's copy button (`VisualTestContext::debug_bounds`).
pub const CODE_COPY_SELECTOR: &str = "code-block-copy";

/// Per-line kind for diff coloring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Added,
    Removed,
    Hunk,
    Meta,
    Context,
}

/// Classify a unified-diff line.
pub fn diff_line_kind(line: &str) -> DiffLineKind {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") || line.starts_with("index ") {
        DiffLineKind::Meta
    } else if line.starts_with("@@") {
        DiffLineKind::Hunk
    } else if line.starts_with('+') {
        DiffLineKind::Added
    } else if line.starts_with('-') {
        DiffLineKind::Removed
    } else {
        DiffLineKind::Context
    }
}

/// Consume only the unified diff prefix. The rest is source indentation.
fn split_marker(line: &str, kind: DiffLineKind) -> (&'static str, &str) {
    match kind {
        DiffLineKind::Added => ("+", line.strip_prefix('+').unwrap_or(line)),
        DiffLineKind::Removed => ("−", line.strip_prefix('-').unwrap_or(line)),
        DiffLineKind::Context => ("", line.strip_prefix(' ').unwrap_or(line)),
        _ => ("", line),
    }
}

/// A header label's file name and directory: `src/a.rs` → (`a.rs`, `Some("src")`).
fn split_title(label: &str) -> (&str, Option<&str>) {
    match label.rsplit_once(['/', '\\']) {
        Some((dir, name)) if !name.is_empty() => (name, Some(dir)),
        _ => (label, None),
    }
}

/// Byte ranges of `code`'s lines, as `str::lines` yields them (no `\n`, no `\r` of a `\r\n`).
fn line_ranges(code: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    code.split_inclusive('\n').map(move |raw| {
        let s = start;
        start += raw.len();
        let line = raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(raw);
        s..s + line.len()
    })
}

/// The parts of `spans` (sorted, disjoint, on char boundaries) inside `line`, relative to `line.start`.
/// Multi-line spans (block comments, strings) are cut at the line ends.
pub(crate) fn clip_spans(spans: &[SyntaxSpan], line: Range<usize>) -> Vec<(Range<usize>, SyntaxToken)> {
    let first = spans.partition_point(|(r, _)| r.end <= line.start);
    spans[first..]
        .iter()
        .take_while(|(r, _)| r.start < line.end)
        .filter_map(|(r, tok)| {
            let (s, e) = (r.start.max(line.start), r.end.min(line.end));
            (s < e).then(|| (s - line.start..e - line.start, *tok))
        })
        .collect()
}

/// The highlighted rows of line-number mode: each line of `code` with its part of `spans`.
pub(crate) fn highlighted_lines<'a>(code: &'a str, spans: Option<&'a [SyntaxSpan]>) -> impl Iterator<Item = (&'a str, Vec<(Range<usize>, SyntaxToken)>)> + 'a {
    line_ranges(code).map(move |r| {
        let line = &code[r.clone()];
        let hl = spans
            .map(|s| clip_spans(s, r))
            .unwrap_or_default()
            .into_iter()
            // Spans handed in from outside may not fit this text; never slice inside a char.
            .filter(|(r, _)| line.is_char_boundary(r.start) && line.is_char_boundary(r.end))
            .collect();
        (line, hl)
    })
}

/// `CodeBlock::new("blk-1", code).lang("rust")`.
#[derive(IntoElement)]
pub struct CodeBlock {
    id: ElementId,
    code: SharedString,
    lang: Option<SharedString>,
    header: bool,
    embedded: bool,
    copy: bool,
    diff: bool,
    line_numbers: bool,
    wrap: bool,
    max_height: Option<Pixels>,
    text_color: Option<Hsla>,
    syntax: Syntax,
    copy_text: Option<SharedString>,
    header_end: Option<AnyElement>,
}

enum Syntax {
    None,
    /// Highlight while rendering.
    Lang(SharedString),
    /// Spans computed ahead (for big blocks rendered every frame).
    Spans(Arc<[SyntaxSpan]>),
}

impl CodeBlock {
    pub fn new(id: impl Into<ElementId>, code: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            code: code.into(),
            lang: None,
            header: true,
            embedded: false,
            copy: true,
            diff: false,
            line_numbers: false,
            wrap: true,
            max_height: None,
            text_color: None,
            syntax: Syntax::None,
            copy_text: None,
            header_end: None,
        }
    }
    /// Highlight the code as `language` ([`highlight::highlight`]; unknown
    /// languages stay plain). Applies to the plain body and to line-number
    /// mode (spans cut per line), not to diff mode.
    pub fn syntax(mut self, language: impl Into<SharedString>) -> Self {
        self.syntax = Syntax::Lang(language.into());
        self
    }
    /// Highlight with spans computed ahead over exactly this code (which must
    /// not contain tabs: they are expanded before rendering, which would shift
    /// the spans; blocks with tabs then render plain).
    pub fn spans(mut self, spans: Arc<[SyntaxSpan]>) -> Self {
        self.syntax = Syntax::Spans(spans);
        self
    }
    /// What the copy button (and the right-click menu) copies (default: the code as given).
    pub fn copy_text(mut self, text: impl Into<SharedString>) -> Self {
        self.copy_text = Some(text.into());
        self
    }
    /// Extra controls at the end of the header row, before the copy button.
    pub fn header_end(mut self, el: impl IntoElement) -> Self {
        self.header_end = Some(el.into_any_element());
        self
    }
    /// Language label shown in the header.
    pub fn lang(mut self, lang: impl Into<SharedString>) -> Self {
        let l: SharedString = lang.into();
        self.lang = (!l.is_empty()).then_some(l);
        self
    }
    pub fn maybe_lang(mut self, lang: Option<impl Into<SharedString>>) -> Self {
        self.lang = lang.map(Into::into).filter(|l: &SharedString| !l.is_empty());
        self
    }
    /// Show/hide the header row (language + copy button). Default: shown.
    pub fn header(mut self, header: bool) -> Self {
        self.header = header;
        self
    }
    /// A labeled section of an existing code surface, with one separator.
    pub fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }
    pub fn copy_button(mut self, copy: bool) -> Self {
        self.copy = copy;
        self
    }
    /// Color `+`/`-`/`@@` lines like a unified diff.
    pub fn diff(mut self, diff: bool) -> Self {
        self.diff = diff;
        self
    }
    pub fn line_numbers(mut self, on: bool) -> Self {
        self.line_numbers = on;
        self
    }
    /// Disable soft wrapping (horizontal scroll instead).
    pub fn nowrap(mut self) -> Self {
        self.wrap = false;
        self
    }
    /// Cap the height; content scrolls vertically.
    pub fn max_height(mut self, h: Pixels) -> Self {
        self.max_height = Some(h);
        self
    }
    /// Override text color (e.g. muted tool output, danger stderr).
    pub fn text_color(mut self, color: Hsla) -> Self {
        self.text_color = Some(color);
        self
    }
}

/// One drawn row of line-number / diff mode.
struct Row {
    bg: Option<Hsla>,
    fg: Hsla,
    marker: &'static str,
    text: SharedString,
    hl: Vec<(Range<usize>, SyntaxToken)>,
}

impl RenderOnce for CodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let code_text = self.text_color.unwrap_or(c.code_text);
        // Tabs are expanded once; spans always index this text.
        let code: SharedString = if self.code.contains('\t') { self.code.replace('\t', "    ").into() } else { self.code.clone() };
        let code_for_copy = self.copy_text.clone().unwrap_or_else(|| self.code.clone());
        // The menu copies what the copy button copies.
        let menu = mlc_ui_theme::Control::Code(code_for_copy.clone(), self.diff);
        let show_header = self.header && (self.lang.is_some() || self.copy || self.diff || self.header_end.is_some());
        let spans: Option<Arc<[SyntaxSpan]>> = if self.diff {
            None
        } else {
            match &self.syntax {
                Syntax::None => None,
                Syntax::Lang(l) => Some(highlight::highlight(&code, l).into()),
                Syntax::Spans(s) if !self.code.contains('\t') => Some(s.clone()),
                Syntax::Spans(_) => None,
            }
        }
        .filter(|s| !s.is_empty());
        let styled = |text: SharedString, hl: Vec<(Range<usize>, SyntaxToken)>| -> AnyElement {
            if hl.is_empty() {
                text.into_any_element()
            } else {
                StyledText::new(text).with_highlights(hl.into_iter().map(|(r, tok)| (r, highlight::token_style(tok, t)))).into_any_element()
            }
        };
        let mut added = 0usize;
        let mut removed = 0usize;

        let body = if self.diff || self.line_numbers {
            let number_width = if self.line_numbers {
                let digits = self.code.lines().count().max(1).ilog10() + 1;
                (t.metrics.text_xs * (digits.max(2) as f32 * 0.64)).round() + px(16.)
            } else {
                px(0.)
            };
            let rows: Vec<Row> = if self.diff {
                self.code
                    .lines()
                    .map(|line| {
                        let kind = diff_line_kind(line);
                        let (marker, source) = split_marker(line, kind);
                        let (bg, fg) = match kind {
                            DiffLineKind::Added => {
                                added += 1;
                                (Some(c.diff_added_bg), c.diff_added_text)
                            }
                            DiffLineKind::Removed => {
                                removed += 1;
                                (Some(c.diff_removed_bg), c.diff_removed_text)
                            }
                            DiffLineKind::Hunk => (Some(c.info.opacity(0.09)), c.info),
                            DiffLineKind::Meta => (None, c.text_muted),
                            DiffLineKind::Context => (None, code_text),
                        };
                        let text: SharedString = if source.is_empty() { " ".into() } else { source.replace('\t', "    ").into() };
                        Row { bg, fg, marker, text, hl: Vec::new() }
                    })
                    .collect()
            } else {
                highlighted_lines(&code, spans.as_deref())
                    .map(|(line, hl)| {
                        let text: SharedString = if line.is_empty() { " ".into() } else { line.to_owned().into() };
                        Row { bg: None, fg: code_text, marker: "", text, hl }
                    })
                    .collect()
            };
            let lines = rows.into_iter().enumerate().map(|(ix, Row { bg, fg, marker, text, hl })| {
                div()
                    .flex()
                    .flex_none()
                    .when(self.wrap, |d| d.w_full().min_w_0())
                    .when_some(bg, |d, bg| d.bg(bg))
                    .when(self.line_numbers, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .flex()
                                .justify_end()
                                .w(number_width)
                                .pr(px(8.))
                                .border_r_1()
                                .border_color(c.border_strong)
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .child((ix + 1).to_string()),
                        )
                    })
                    .when(self.diff, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .flex()
                                .justify_center()
                                .w(t.metrics.text_sm + px(9.))
                                .text_color(fg)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(marker),
                        )
                    })
                    .child(
                        div()
                            .pr(px(12.))
                            .when(!self.diff, |d| d.pl(px(10.)))
                            .text_color(if t.appearance == mlc_ui_theme::Appearance::Light && !marker.is_empty() {
                                code_text
                            } else {
                                fg
                            })
                            .when(self.wrap, |d| d.flex_1().min_w_0())
                            .when(!self.wrap, |d| d.flex_none().whitespace_nowrap())
                            .child(styled(text, hl)),
                    )
            });
            div().flex().flex_col().py(px(8.)).children(lines).into_any_element()
        } else {
            div()
                .px(px(12.))
                .when(self.embedded && show_header, |d| d.pb(px(12.)))
                .when(!self.embedded || !show_header, |d| d.py(px(8.)))
                .text_color(code_text)
                .when(!self.wrap, |d| d.whitespace_nowrap())
                .child(match spans {
                    Some(spans) => {
                        let styles = spans
                            .iter()
                            .filter(|(r, _)| r.end <= code.len() && code.is_char_boundary(r.start) && code.is_char_boundary(r.end))
                            .map(|(r, tok)| (r.clone(), highlight::token_style(*tok, t)));
                        StyledText::new(code.clone()).with_highlights(styles).into_any_element()
                    }
                    None => code.into_any_element(),
                })
                .into_any_element()
        };

        let label = self.lang.unwrap_or_else(|| if self.diff { "Diff".into() } else { "Code".into() });
        let copy_tooltip: SharedString = if self.embedded {
            format!("Copy {}", label.to_lowercase()).into()
        } else if self.diff {
            "Copy diff".into()
        } else {
            "Copy code".into()
        };
        let (filename, dir) = split_title(&label);
        let (filename, dir) = (SharedString::from(filename.to_owned()), dir.map(str::to_owned));
        let id = self.id.clone();
        let scroll_id = ElementId::NamedChild(Arc::new(id.clone()), "scroll".into());
        let copy_id = ElementId::NamedChild(Arc::new(id.clone()), "copy".into());
        div()
            .id(id)
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| mlc_ui_theme::control_menu(menu.clone(), ev.position, w, cx))
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .when(self.embedded, |d| d.border_t_1().border_color(c.border))
            .when(!self.embedded, |d| d.rounded(t.metrics.radius).border_1().border_color(c.border).bg(c.code_bg))
            .overflow_hidden()
            .font_family(t.fonts.mono.clone())
            .font_weight(FontWeight::NORMAL)
            .text_size(t.metrics.text_sm)
            .line_height(t.metrics.text_sm + px(8.))
            .when(show_header, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_none()
                        .h(px(36.))
                        .when(!self.embedded, |d| d.bg(c.surface).border_b_1().border_color(c.border))
                        .pl(px(12.))
                        .pr(px(6.))
                        .text_size(t.metrics.text_xs)
                        .font_family(t.fonts.ui.clone())
                        .gap(px(8.))
                        .when(!self.embedded, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .font_family(icons::FONT)
                                    .text_color(if self.diff { c.accent } else { c.text_muted })
                                    .text_size(px(16.))
                                    .child(if self.diff { icons::DIFF } else { icons::SYMBOL }),
                            )
                        })
                        .child(
                            div()
                                .id("code-title")
                                .tooltip(Tooltip::text(label.clone()))
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).text_color(c.text).child(filename))
                                .when_some(dir, |d, dir| d.child(div().flex_1().min_w_0().truncate().text_color(c.text_muted).child(dir))),
                        )
                        .when(self.diff, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap(px(7.))
                                    .font_family(t.fonts.mono.clone())
                                    .child(div().text_color(c.diff_added_text).child(format!("+{added}")))
                                    .child(div().text_color(c.diff_removed_text).child(format!("−{removed}"))),
                            )
                        })
                        .children(self.header_end)
                        .when(self.copy, |d| {
                            d.child(CopyButton::new(copy_id, code_for_copy).tooltip(copy_tooltip).debug_name(CODE_COPY_SELECTOR))
                        }),
                )
            })
            .child(
                // The body scrolls sideways with `.nowrap()` and vertically with `.max_height(..)`. It is arbitrated
                // (docs/specs/scroll.md): a block inside a page, a transcript or a card moves alone, and passes the
                // wheel on at its end, and a vertical wheel over a nowrap block that has no height cap scrolls the
                // page (`scroll_axes` restricts a one-axis box to its own axis).
                div()
                    .w_full()
                    .min_w_0()
                    .when(!self.wrap, |d| d.flex())
                    .when_some(self.max_height, |d, h| d.max_h(h))
                    .scroll_axes(scroll_id, !self.wrap, self.max_height.is_some())
                    .child(div().when(!self.wrap, |d| d.flex_none().min_w(gpui::relative(1.))).child(body)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SyntaxToken::*;

    #[test]
    fn diff_gutter_leaves_source_and_metadata_intact() {
        for (raw, marker, source) in [
            ("+  x", "+", "  x"),
            ("--flag", "−", "-flag"),
            ("  same", "", " same"),
            ("+", "+", ""),
            ("+++ b/file", "", "+++ b/file"),
            ("@@ -8 +8 @@", "", "@@ -8 +8 @@"),
        ] {
            assert_eq!(split_marker(raw, diff_line_kind(raw)), (marker, source));
        }
    }

    #[test]
    fn classify_diff_lines() {
        assert_eq!(diff_line_kind("+++ b/x"), DiffLineKind::Meta);
        assert_eq!(diff_line_kind("--- a/x"), DiffLineKind::Meta);
        assert_eq!(diff_line_kind("@@ -1 +1 @@"), DiffLineKind::Hunk);
        assert_eq!(diff_line_kind("+added"), DiffLineKind::Added);
        assert_eq!(diff_line_kind("-gone"), DiffLineKind::Removed);
        assert_eq!(diff_line_kind(" same"), DiffLineKind::Context);
    }

    #[test]
    fn header_titles_split_paths() {
        assert_eq!(split_title("src/a.rs"), ("a.rs", Some("src")));
        assert_eq!(split_title("crates\\x\\lib.rs"), ("lib.rs", Some("crates\\x")));
        assert_eq!(split_title("rust"), ("rust", None));
        assert_eq!(split_title("dir/"), ("dir/", None));
    }

    /// `line_ranges` cuts exactly the lines `str::lines` yields.
    #[test]
    fn line_ranges_match_str_lines() {
        for code in ["", "a", "a\n", "a\r\nb", "\n\n", "x\r\n\r\ny\n", "日本\n語\r", "a\rb\n"] {
            let ours: Vec<&str> = line_ranges(code).map(|r| &code[r]).collect();
            let std: Vec<&str> = code.lines().collect();
            assert_eq!(ours, std, "{code:?}");
        }
    }

    #[test]
    fn clip_spans_cuts_at_line_ends() {
        // "/* a\nb */ x\r\n\r\n'é' z"
        //  0123 4567890 1 2 3 4...
        let code = "/* a\nb */ x\r\n\r\n'é' z";
        let lines: Vec<Range<usize>> = line_ranges(code).collect();
        assert_eq!(lines.len(), 4);
        let comment = 0..9; // "/* a\nb */"
        let x = 10..11;
        let tail = 15..code.len(); // "'é' z", ends with the code
        let spans: Vec<SyntaxSpan> = vec![(comment, Comment), (x, Keyword), (15..19, String), (tail.end - 1..tail.end, Number)];
        // The block comment spans lines 1 and 2.
        assert_eq!(clip_spans(&spans, lines[0].clone()), [(0..4, Comment)]);
        assert_eq!(clip_spans(&spans, lines[1].clone()), [(0..4, Comment), (5..6, Keyword)]);
        // An empty line (between `\r\n`s) gets nothing.
        assert!(clip_spans(&spans, lines[2].clone()).is_empty());
        // Multi-byte chars: the char literal `'é'` is 4 bytes.
        let last = clip_spans(&spans, lines[3].clone());
        assert_eq!(last, [(0..4, String), (5..6, Number)]);
        assert_eq!(&code[lines[3].clone()][last[0].0.clone()], "'é'");
        // A span list that starts mid-code (nothing on the first lines).
        let later: Vec<SyntaxSpan> = vec![(15..19, String)];
        assert!(clip_spans(&later, lines[0].clone()).is_empty());
        assert!(clip_spans(&later, lines[1].clone()).is_empty());
        assert_eq!(clip_spans(&later, lines[3].clone()), [(0..4, String)]);
        // A span that ends at a line's `\r\n` stops before the `\r`.
        let crlf: Vec<SyntaxSpan> = vec![(5..12, Comment)];
        assert_eq!(clip_spans(&crlf, lines[1].clone()), [(0..6, Comment)]);
    }

    /// Line-number mode keeps the highlighting: every line gets its own part of the spans.
    #[test]
    fn numbered_lines_are_highlighted_per_line() {
        let code = "fn a() {\n    /* two\n    lines */\n    let x = 1;\n}";
        let spans = highlight::highlight(code, "rust");
        let rows: Vec<(&str, Vec<(&str, SyntaxToken)>)> = highlighted_lines(code, Some(&spans))
            .map(|(line, hl)| (line, hl.into_iter().map(|(r, t)| (&line[r], t)).collect()))
            .collect();
        assert_eq!(
            rows,
            [
                ("fn a() {", vec![("fn", Keyword)]),
                ("    /* two", vec![("/* two", Comment)]),
                ("    lines */", vec![("    lines */", Comment)]),
                ("    let x = 1;", vec![("let", Keyword), ("1", Number)]),
                ("}", vec![]),
            ]
        );
        // Without spans, plain rows.
        assert!(highlighted_lines(code, None).all(|(_, hl)| hl.is_empty()));
        // Spans that do not fit the text never cut a char.
        let foreign: Vec<SyntaxSpan> = vec![(1..2, Keyword)];
        assert!(highlighted_lines("é", Some(&foreign)).all(|(_, hl)| hl.is_empty()));
    }
}
