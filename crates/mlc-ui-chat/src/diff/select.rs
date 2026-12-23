//! What the kit's selection (`mlc_ui_kit::select`) has to know about the lines of a change.

use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

use super::*;
use mlc_ui_kit::select::{Piece, Rows, SelectArea, UnitKey, area};

/// A line of code as it is copied: without its number and its mark.
pub(super) fn line_piece(drawn: SharedString, source: &str) -> Piece {
    Piece::code(drawn).source(source.to_owned())
}

impl DiffWidget {
    /// The lines as one selectable area.
    pub(super) fn selectable_lines(&self, lines: impl IntoElement, cx: &Context<Self>) -> SelectArea {
        let list = self.diff_list.clone();
        area("diff-select", lines).rows(DiffRows(cx.entity().downgrade())).on_edge(move |by, _, _| mlc_ui_kit::select::scroll_list(&list, by.y))
    }

    /// Row `ix` of the change on screen. Folding a file or hiding the context does not renumber them.
    pub(super) fn unit_key(&self, ix: usize) -> UnitKey {
        UnitKey(BuildHasherDefault::<DefaultHasher>::default().hash_one(self.selected).into(), ix as u64)
    }

    fn piece(&self, ix: usize) -> Option<Piece> {
        match self.rows.get(ix)? {
            DiffRow::File { .. } => None,
            DiffRow::Note(text) => Some(Piece::code(text.clone())),
            DiffRow::Line { text, kind, .. } => {
                let (_, source) = changes::split_marker(*kind, text);
                Some(line_piece(changes::shown(source), source))
            }
        }
    }
}

struct DiffRows(gpui::WeakEntity<DiffWidget>);

impl Rows for DiffRows {
    fn key(&self, position: usize, cx: &App) -> Option<UnitKey> {
        let diff = self.0.upgrade()?;
        let diff = diff.read(cx);
        diff.visible_rows.get(position).map(|&ix| diff.unit_key(ix))
    }

    fn position(&self, key: UnitKey, cx: &App) -> Option<usize> {
        let diff = self.0.upgrade()?;
        let diff = diff.read(cx);
        let ix = key.1 as usize;
        diff.visible_rows.binary_search(&ix).ok().filter(|_| diff.unit_key(ix) == key)
    }

    /// The file.
    fn whole(&self, position: usize, cx: &App) -> std::ops::Range<usize> {
        let Some(diff) = self.0.upgrade() else { return position..position + 1 };
        let diff = diff.read(cx);
        let is_file = |&p: &usize| matches!(diff.rows[diff.visible_rows[p]], DiffRow::File { .. });
        let end = diff.visible_rows.len();
        let first = (0..=position).rev().find(is_file).unwrap_or(0);
        first..(position + 1..end).find(is_file).unwrap_or(end)
    }

    fn gap(&self) -> &'static str {
        "\n"
    }

    fn texts(&self, position: usize, cx: &App) -> Option<Vec<Piece>> {
        let diff = self.0.upgrade()?;
        let diff = diff.read(cx);
        Some(diff.piece(*diff.visible_rows.get(position)?).into_iter().collect())
    }
}
