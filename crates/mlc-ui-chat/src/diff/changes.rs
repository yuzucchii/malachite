//! The review view keeps file indices stable while hiding context or folding.
use super::*;
use mlc_ui_kit::select::{Piece, SelectText, ground, unit};

pub(super) fn visible(rows: &[DiffRow], folded: &std::collections::HashSet<usize>, changes_only: bool) -> Vec<usize> {
    let mut hidden = false;
    let mut in_hunk = false;
    let mut indices = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        match row {
            DiffRow::File { .. } => {
                hidden = folded.contains(&i);
                in_hunk = false;
            }
            _ if hidden => continue,
            DiffRow::Line { kind: DiffLineKind::Hunk, .. } => in_hunk = true,
            // The file row already identifies the path. Retain rename and mode metadata.
            DiffRow::Line { kind: DiffLineKind::Meta, text, .. }
                if !in_hunk
                    && (text.starts_with("--- a/")
                        || text.starts_with("+++ b/")
                        || matches!(text.as_str(), "--- /dev/null" | "+++ /dev/null")) =>
            {
                continue;
            }
            DiffRow::Line { kind: DiffLineKind::Context | DiffLineKind::Meta, .. } if changes_only => continue,
            _ => {}
        }
        indices.push(i);
    }
    indices
}

/// The `+`/`-`/` ` marker shown in the gutter and the source after it.
pub(super) fn split_marker(kind: DiffLineKind, raw: &str) -> (&'static str, &str) {
    match kind {
        DiffLineKind::Added => ("+", raw.strip_prefix('+').unwrap_or(raw)),
        DiffLineKind::Removed => ("−", raw.strip_prefix('-').unwrap_or(raw)),
        DiffLineKind::Context => ("", raw.strip_prefix(' ').unwrap_or(raw)),
        DiffLineKind::Hunk | DiffLineKind::Meta => ("", raw),
    }
}

/// A source line as it is drawn.
pub(super) fn shown(source: &str) -> SharedString {
    if source.is_empty() { " ".into() } else { source.replace('\t', "    ").into() }
}

/// What a diff row draws (see [`DrawnLine`]). Source lines are highlighted as
/// `language` (a file extension, `fence_language` of the path); hunk headers,
/// metadata and notes stay plain.
pub(super) fn drawn_line(row: &DiffRow, language: &str) -> DrawnLine {
    let DiffRow::Line { text, kind, .. } = row else { return DrawnLine::default() };
    let (_, source) = split_marker(*kind, text);
    let text = shown(source);
    let spans = match kind {
        DiffLineKind::Added | DiffLineKind::Removed | DiffLineKind::Context if !language.is_empty() => {
            mlc_ui_kit::highlight(&text, language)
        }
        _ => Vec::new(),
    };
    DrawnLine { text, spans }
}

fn counts(added: usize, removed: usize, cx: &App) -> gpui::Div {
    let t = cx.theme();
    row()
        .flex_none()
        .gap(px(7.))
        .text_size(t.metrics.text_xs)
        .font_family(t.fonts.mono.clone())
        .child(div().text_color(t.colors.diff_added_text).child(format!("+{added}")))
        .child(div().text_color(t.colors.diff_removed_text).child(format!("−{removed}")))
}

impl DiffWidget {
    /// The raw patch of the file `row` belongs to (empty for binary files).
    fn patch_of(&self, row: usize) -> Option<SharedString> {
        self.summary.file_of(row).and_then(|file| self.patches.get(file)).filter(|p| !p.is_empty()).cloned()
    }

    /// The drawn form of row `ix`, highlighted by its file's extension once.
    fn drawn(&self, ix: usize) -> Option<&DrawnLine> {
        let cell = self.drawn.get(ix)?;
        Some(cell.get_or_init(|| {
            let language = match self.summary.file_of(ix).map(|f| &self.rows[self.summary.starts[f]]) {
                Some(DiffRow::File { path, .. }) => mlc_ui_kit::fence_language(path),
                _ => "",
            };
            drawn_line(&self.rows[ix], language)
        }))
    }

    pub(super) fn review_controls(&self, cx: &Context<Self>) -> gpui::Div {
        let n = self.summary.starts.len();
        let folded = self.folded.len() == n;
        row()
            .flex_none()
            .h(px(40.))
            .pl(px(mlc_ui_kit::panel::INSET))
            .pr(px(mlc_ui_kit::panel::INSET))
            .gap(px(8.))
            .child(caption(if n == 1 { "1 file".to_owned() } else { format!("{n} files") }, cx))
            .child(counts(self.summary.added, self.summary.removed, cx))
            .child(div().min_w_0().flex_1())
            .child(
                row()
                    .when(n > 2, |d| {
                        d.child(
                            IconButton::new("diff-prev", icons::CARET_UP)
                                .tooltip(format!("Previous file · {}", keys::label("alt-up")))
                                .on_click(cx.listener(|this, _, _, cx| this.step_file(false, cx))),
                        )
                        .child(
                            IconButton::new("diff-next", icons::CARET_DOWN)
                                .tooltip(format!("Next file · {}", keys::label("alt-down")))
                                .on_click(cx.listener(|this, _, _, cx| this.step_file(true, cx))),
                        )
                    })
                    .child(
                        IconButton::new("diff-context", icons::DIFF)
                            .selected(self.changes_only)
                            .tooltip(if self.changes_only { "Show surrounding code" } else { "Show changes only" })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_context(cx))),
                    )
                    .when(n > 1, |d| {
                        d.child(
                            IconButton::new("diff-fold", if folded { icons::EXPAND_ALL } else { icons::COLLAPSE_ALL })
                                .tooltip(if folded { "Expand all files" } else { "Collapse all files" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.folded.clear();
                                    if !folded {
                                        this.folded.extend(this.summary.starts.iter().copied());
                                    }
                                    this.rebuild_rows();
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn file_header(&self, ix: usize, path: &str, kind: FileChangeKind, added: usize, removed: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let (color, status) = match kind {
            FileChangeKind::Added => (c.success, "Added"),
            FileChangeKind::Removed => (c.danger, "Deleted"),
            FileChangeKind::Modified => (c.info, "Modified"),
            FileChangeKind::Conflicted => (c.warning, "Conflicted"),
        };
        let folded = self.folded.contains(&ix);
        let hover = c.hover;
        let focus = c.accent;
        let copy = path.to_owned();
        let patch = self.patch_of(ix);
        row()
            .id(("diff-file", ix))
            .flex_none()
            .w_full()
            .h(px(44.))
            .gap(px(7.))
            .pl(px(16.))
            .pr(px(11.))
            .bg(if self.file_cursor == Some(ix) { c.accent_subtle } else { c.surface })
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .role(gpui::Role::Button)
            .aria_label(format!("{status} · {path}"))
            .aria_expanded(!folded)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.border_1().border_color(focus))
            .when_some(patch, |d, patch| {
                d.on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(Surface::Code(patch.clone(), true), ev.position, w, cx))
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.folded.remove(&ix) {
                    this.folded.insert(ix);
                }
                this.rebuild_rows();
                this.jump_to(ix);
                cx.notify();
            }))
            .child(glyph(if folded { icons::CARET_RIGHT } else { icons::CARET_DOWN }, c.text_muted).text_size(px(13.)))
            .child(
                div()
                    .id(("file-kind", ix))
                    .tooltip(Tooltip::text(status))
                    .text_size(t.metrics.text_xs)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(model::file_change_label(kind)),
            )
            .child(file_location(ElementId::named_usize("diff-location", ix), path, None, cx))
            .child(counts(added, removed, cx))
            .child(IconButton::new(("diff-copy", ix), icons::COPY).tooltip("Copy file path").on_click(move |_, _, cx| {
                cx.stop_propagation();
                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
            }))
            .into_any_element()
    }

    pub(super) fn render_diff_row(&self, position: usize, cx: &Context<Self>) -> AnyElement {
        let Some(&ix) = self.visible_rows.get(position) else {
            return div().into_any_element();
        };
        unit(self.unit_key(ix), position, self.diff_row(ix, cx)).into_any_element()
    }

    fn diff_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        // Right-click on a file's lines offers its whole patch (copy, added lines).
        let menu = |d: gpui::Div| match self.patch_of(ix) {
            Some(patch) => {
                d.on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(Surface::Code(patch.clone(), true), ev.position, w, cx))
            }
            None => d,
        };
        match &self.rows[ix] {
            DiffRow::File { path, kind, added, removed } => self.file_header(ix, path, *kind, *added, *removed, cx),
            DiffRow::Note(text) => menu(
                row()
                    .gap(px(9.))
                    .px(px(16.))
                    .py(px(12.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(glyph(icons::INFO, c.info))
                    .child(div().flex_1().min_w_0().child(SelectText::new(Piece::code(text.clone())))),
            )
            .into_any_element(),
            DiffRow::Line { text, kind, old, new } => {
                let (marker, source) = split_marker(*kind, text);
                let (bg, fg) = match kind {
                    DiffLineKind::Added => (Some(c.diff_added_bg), c.diff_added_text),
                    DiffLineKind::Removed => (Some(c.diff_removed_bg), c.diff_removed_text),
                    DiffLineKind::Hunk => (Some(c.info.opacity(0.09)), c.info),
                    DiffLineKind::Meta => (None, c.text_muted),
                    DiffLineKind::Context => (None, c.code_text),
                };
                let drawn = self.drawn(ix);
                let content = drawn.map(|d| d.text.clone()).unwrap_or_else(|| " ".into());
                let spans = drawn.map(|d| d.spans.as_slice()).unwrap_or_default();
                // Highlighted (and light-theme) changed lines keep the code color:
                // the tinted background and the gutter marker carry the change.
                let text_color = if !marker.is_empty() && (t.appearance == mlc_ui_theme::Appearance::Light || !spans.is_empty()) {
                    c.code_text
                } else {
                    fg
                };
                let content = SelectText::new(select::line_piece(content, source)).styled(|text| match spans {
                    [] => text,
                    _ => text.with_highlights(spans.iter().map(|(r, tok)| (r.clone(), mlc_ui_kit::highlight::token_style(*tok, t)))),
                });
                // Use the same width throughout the changeset, including after folding.
                let digits = self.summary.max_line.max(10).ilog10() + 1;
                let width = (t.metrics.text_xs * (digits as f32 * 0.64)).round() + px(13.);
                let number = |n: Option<u32>| {
                    div()
                        .flex_none()
                        .w(width)
                        .pr(px(6.))
                        .flex()
                        .justify_end()
                        .text_size(t.metrics.text_xs)
                        .text_color(if marker.is_empty() { c.text_muted } else { fg })
                        .when_some(n, |d, n| d.child(n.to_string()))
                };
                let line = menu(
                    div()
                        .flex()
                        .w_full()
                        .min_w_0()
                        .font_family(t.fonts.mono.clone())
                        .text_size(t.metrics.text_sm)
                        .line_height(t.metrics.text_sm + px(8.))
                        .when_some(bg, |d, bg| d.bg(bg))
                        .when(matches!(kind, DiffLineKind::Hunk | DiffLineKind::Meta), |d| d.px(px(16.)).py(px(6.)).text_size(t.metrics.text_xs))
                        .when(!matches!(kind, DiffLineKind::Hunk | DiffLineKind::Meta), |d| {
                            d.child(number(*old)).child(number(*new)).child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .justify_center()
                                    .w(t.metrics.text_sm + px(9.))
                                    .border_l_1()
                                    .border_color(c.border_strong)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(marker),
                            )
                        })
                        .child(div().flex_1().min_w_0().pr(px(8.)).text_color(text_color).child(content)),
                );
                ground(line).into_any_element()
            }
        }
    }
}
