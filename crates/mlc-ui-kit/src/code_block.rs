//! Monospace code / tool-output block on `code_bg`, with optional header,
//! copy button, syntax highlighting, diff coloring and line numbers.

use std::sync::Arc;

use gpui::{ElementId, FontWeight, Hsla, Pixels, SharedString, StyledText, Window, div, prelude::*, px, App};
use mlc_ui_theme::ActiveTheme;

use crate::copy_button::CopyButton;
use crate::highlight::{self, SyntaxSpan};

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

/// `CodeBlock::new("blk-1", code).lang("rust")`.
#[derive(IntoElement)]
pub struct CodeBlock {
    id: ElementId,
    code: SharedString,
    lang: Option<SharedString>,
    header: bool,
    copy: bool,
    diff: bool,
    line_numbers: bool,
    wrap: bool,
    max_height: Option<Pixels>,
    text_color: Option<Hsla>,
    syntax: Syntax,
    copy_text: Option<SharedString>,
    header_end: Option<gpui::AnyElement>,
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
    /// languages stay plain). Applies to the plain body (not diff / line-number mode).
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
    /// What the copy button copies (default: the code as given).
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

impl RenderOnce for CodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let code_text = self.text_color.unwrap_or(c.code_text);
        let code: SharedString = if self.code.contains('\t') { self.code.replace('\t', "    ").into() } else { self.code.clone() };
        let code_for_copy = self.copy_text.clone().unwrap_or_else(|| self.code.clone());
        let show_header = self.header && (self.lang.is_some() || self.copy || self.header_end.is_some());
        let spans: Option<Arc<[SyntaxSpan]>> = match &self.syntax {
            Syntax::None => None,
            Syntax::Lang(l) => Some(highlight::highlight(&code, l).into()),
            Syntax::Spans(s) if !self.code.contains('\t') => Some(s.clone()),
            Syntax::Spans(_) => None,
        }
        .filter(|s| !s.is_empty());

        let body = if self.diff || self.line_numbers {
            let width = code.lines().count().max(1).to_string().len();
            let lines = code.lines().enumerate().map(|(ix, line)| {
                let (bg, fg) = if self.diff {
                    match diff_line_kind(line) {
                        DiffLineKind::Added => (Some(c.diff_added_bg), c.diff_added_text),
                        DiffLineKind::Removed => (Some(c.diff_removed_bg), c.diff_removed_text),
                        DiffLineKind::Hunk => (Some(c.accent_subtle), c.info),
                        DiffLineKind::Meta => (None, c.text_muted),
                        DiffLineKind::Context => (None, code_text),
                    }
                } else {
                    (None, code_text)
                };
                let text: SharedString = if line.is_empty() { " ".into() } else { line.to_string().into() };
                div()
                    .flex()
                    .w_full()
                    .px(px(10.))
                    .when_some(bg, |d, bg| d.bg(bg))
                    .when(self.line_numbers, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .pr(px(10.))
                                .text_color(c.text_faint)
                                .child(format!("{:>width$}", ix + 1)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(fg)
                            .when(!self.wrap, |d| d.whitespace_nowrap())
                            .child(text),
                    )
            });
            div().flex().flex_col().py(px(8.)).children(lines).into_any_element()
        } else {
            div()
                .px(px(10.))
                .py(px(8.))
                .text_color(code_text)
                .when(!self.wrap, |d| d.whitespace_nowrap())
                .child(match spans {
                    Some(spans) => {
                        let styles = spans.iter().filter(|(r, _)| r.end <= code.len()).map(|(r, tok)| (r.clone(), highlight::token_style(*tok, t)));
                        StyledText::new(code.clone()).with_highlights(styles).into_any_element()
                    }
                    None => code.into_any_element(),
                })
                .into_any_element()
        };

        let id = self.id.clone();
        let scroll_id = ElementId::NamedChild(std::sync::Arc::new(id.clone()), "scroll".into());
        let copy_id = ElementId::NamedChild(std::sync::Arc::new(id.clone()), "copy".into());
        div()
            .id(id)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.code_bg)
            .overflow_hidden()
            .font_family(t.fonts.mono.clone())
            .text_size(t.metrics.text_sm)
            .line_height(px(19.))
            .when(show_header, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .h(px(26.))
                        .pl(px(10.))
                        .pr(px(4.))
                        .border_b_1()
                        .border_color(c.border)
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_faint)
                        .font_family(t.fonts.ui.clone())
                        .font_weight(FontWeight::MEDIUM)
                        .child(div().flex_1().min_w_0().truncate().child(self.lang.clone().unwrap_or_default()))
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(4.))
                                .children(self.header_end)
                                .when(self.copy, |d| d.child(CopyButton::new(copy_id, code_for_copy).tooltip("Copy code").debug_name(CODE_COPY_SELECTOR))),
                        ),
                )
            })
            .child(
                div()
                    .id(scroll_id)
                    .w_full()
                    .when(!self.wrap, |d| d.overflow_x_scroll())
                    .when_some(self.max_height, |d, h| d.max_h(h).overflow_y_scroll())
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_diff_lines() {
        assert_eq!(diff_line_kind("+++ b/x"), DiffLineKind::Meta);
        assert_eq!(diff_line_kind("--- a/x"), DiffLineKind::Meta);
        assert_eq!(diff_line_kind("@@ -1 +1 @@"), DiffLineKind::Hunk);
        assert_eq!(diff_line_kind("+added"), DiffLineKind::Added);
        assert_eq!(diff_line_kind("-gone"), DiffLineKind::Removed);
        assert_eq!(diff_line_kind(" same"), DiffLineKind::Context);
    }
}
