//! What the kit's selection (`mlc_ui_kit::select`) has to know about the lines of the previewed file.

use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

use gpui::UniformListScrollHandle;
use mlc_ui_kit::select::{Piece, Rows, SelectArea, UnitKey, area, scroll_handle};

use super::*;

impl Preview {
    /// Line `ix` of the file.
    pub(super) fn unit_key(&self, ix: usize) -> UnitKey {
        UnitKey(BuildHasherDefault::<DefaultHasher>::default().hash_one(&self.path).into(), ix as u64)
    }

    fn code(&self) -> Option<&Code> {
        match &self.body {
            Body::Text(code) => Some(code),
            _ => None,
        }
    }
}

impl Explorer {
    /// The lines of a file as one selectable area.
    pub(super) fn selectable_code(&self, scroll: &UniformListScrollHandle, lines: impl IntoElement, cx: &Context<Self>) -> SelectArea {
        let handle = scroll.0.borrow().base_handle.clone();
        area("file-code-select", lines).rows(Lines(cx.entity().downgrade())).on_edge(move |by, _, _| scroll_handle(&handle, by))
    }
}

struct Lines(gpui::WeakEntity<Explorer>);

impl Lines {
    fn read<R>(&self, cx: &App, f: impl FnOnce(&Preview, &Code) -> Option<R>) -> Option<R> {
        let explorer = self.0.upgrade()?;
        let preview = explorer.read(cx).preview.as_ref()?;
        f(preview, preview.code()?)
    }
}

impl Rows for Lines {
    fn key(&self, ix: usize, cx: &App) -> Option<UnitKey> {
        self.read(cx, |preview, code| (ix < code.lines.len()).then(|| preview.unit_key(ix)))
    }

    fn position(&self, key: UnitKey, cx: &App) -> Option<usize> {
        let ix = key.1 as usize;
        self.read(cx, |preview, code| (ix < code.lines.len() && preview.unit_key(ix) == key).then_some(ix))
    }

    /// The file.
    fn whole(&self, ix: usize, cx: &App) -> std::ops::Range<usize> {
        self.read(cx, |_, code| Some(0..code.lines.len())).unwrap_or(ix..ix + 1)
    }

    fn gap(&self) -> &'static str {
        "\n"
    }

    fn texts(&self, ix: usize, cx: &App) -> Option<Vec<Piece>> {
        self.read(cx, |_, code| code.line(ix).map(|(line, _)| vec![code.piece(ix, line)]))
    }
}
