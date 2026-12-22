//! What the kit's selection (`mlc_ui_kit::select`) has to know about the lines of a terminal.

use mlc_ui_kit::select::{Piece, Rows, SelectArea, SelectText, UnitKey, area, ground, scroll_handle, unit};

use super::*;

fn piece(line: &session::Line) -> Piece {
    let drawn = if line.text.is_empty() { " ".into() } else { line.text.clone() };
    Piece::code(drawn).source(line.text.clone())
}

impl Terminal {
    /// The session on screen.
    fn shown(&self) -> Option<(CategoryId, &Session)> {
        let id = self.active?;
        Some((id, &self.shells.get(&id)?.session))
    }

    /// The output as one selectable area.
    pub(super) fn selectable_output(&self, lines: impl IntoElement, cx: &Context<Self>) -> SelectArea {
        let handle = self.list.0.borrow().base_handle.clone();
        area("terminal-select", lines).rows(Lines(cx.entity().downgrade())).on_edge(move |by, _, _| scroll_handle(&handle, by))
    }

    /// `row`, which draws line `ix` of the session on screen with [`Self::line_text`] in it.
    pub(super) fn selectable_line(&self, ix: usize, row: impl IntoElement) -> AnyElement {
        match self.shown() {
            Some((id, session)) => unit(key(id, session, ix), ix, ground(row)).into_any_element(),
            None => row.into_any_element(),
        }
    }

    pub(super) fn line_text(line: &session::Line) -> SelectText {
        SelectText::new(piece(line))
    }
}

/// Lines go at the front when there are too many: they are counted from the first there ever was.
fn key(id: CategoryId, session: &Session, ix: usize) -> UnitKey {
    UnitKey(id.0.0, (session.first() + ix) as u64)
}

struct Lines(gpui::WeakEntity<Terminal>);

impl Lines {
    fn read<R>(&self, cx: &App, f: impl FnOnce(CategoryId, &Session) -> Option<R>) -> Option<R> {
        let terminal = self.0.upgrade()?;
        let (id, session) = terminal.read(cx).shown()?;
        f(id, session)
    }
}

impl Rows for Lines {
    fn key(&self, ix: usize, cx: &App) -> Option<UnitKey> {
        self.read(cx, |id, session| (ix < session.rows()).then(|| key(id, session, ix)))
    }

    fn position(&self, of: UnitKey, cx: &App) -> Option<usize> {
        self.read(cx, |id, session| {
            let ix = (of.1 as usize).checked_sub(session.first())?;
            (ix < session.rows() && key(id, session, ix) == of).then_some(ix)
        })
    }

    /// Everything there is.
    fn whole(&self, ix: usize, cx: &App) -> std::ops::Range<usize> {
        self.read(cx, |_, session| Some(0..session.rows())).unwrap_or(ix..ix + 1)
    }

    fn gap(&self) -> &'static str {
        "\n"
    }

    fn texts(&self, ix: usize, cx: &App) -> Option<Vec<Piece>> {
        self.read(cx, |_, session| session.row(ix).map(|line| vec![piece(&line)]))
    }
}
