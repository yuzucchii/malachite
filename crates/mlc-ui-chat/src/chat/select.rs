//! What the kit's selection (`mlc_ui_kit::select`) has to know about the transcript: which row is which, whatever is
//! loaded above it or dropped from it, and the texts of rows that are not on screen.

use super::*;
use gpui::Point;
use mlc_ui_kit::select::{Piece, Rows, SelectArea, UnitKey, area, scroll_list};

const HEADER: u64 = 0;
const STATUS: u64 = 1;
const TEXT: u64 = 2;
const REASONING: u64 = 3;
const OTHER: u64 = 4;

fn is_empty_text(part: &Part) -> bool {
    matches!(part, Part::Text { text } if text.is_empty())
}

fn kind(part: &Part) -> u64 {
    match part {
        Part::Text { .. } => TEXT,
        Part::Reasoning { .. } => REASONING,
        _ => OTHER,
    }
}

/// The parts of `m` that are counted with part `ix`, before it. Not its index: at the end of a turn the reasoning and the
/// empty texts of a message are gone, and what is selected in the rest of it stays selected.
fn rank(m: &Message, kind_of: u64, ix: usize) -> usize {
    m.parts.iter().take(ix).filter(|part| kind(part) == kind_of && !is_empty_text(part)).count()
}

fn pack(kind: u64, piece: u32, rank: usize) -> u64 {
    kind << 60 | u64::from(piece) << 32 | rank as u64
}

/// The identity of a row.
pub(super) fn unit_key(row: &Row, messages: &[Message]) -> UnitKey {
    match (row.key, &row.kind) {
        (model::RowKey::Header(m, n), _) => UnitKey(m.0.0, pack(HEADER, n, 0)),
        (model::RowKey::Status(m), _) => UnitKey(m.0.0, pack(STATUS, 0, 0)),
        (model::RowKey::Part(m, ix, piece), RowKind::Part { msg_ix, .. }) => {
            let message = messages.get(*msg_ix);
            let of = message.and_then(|m| m.parts.get(ix)).map_or(OTHER, kind);
            UnitKey(m.0.0, pack(of, piece, message.map_or(ix, |m| rank(m, of, ix))))
        }
        _ => UnitKey::default(),
    }
}

impl ChatWidget {
    /// The transcript as one selectable area.
    pub(super) fn selectable_transcript(&self, transcript: impl IntoElement, cx: &Context<Self>) -> SelectArea {
        let weak = cx.entity().downgrade();
        area("chat-select", transcript).rows(ChatRows(weak.clone())).on_edge(move |by: Point<Pixels>, _, cx| {
            weak.update(cx, |this, cx| this.scroll_transcript(by.y, cx)).unwrap_or(false)
        })
    }

    /// Scrolls for a drag past the edge, as the wheel would. Returns whether it moved.
    pub(super) fn scroll_transcript(&mut self, by: Pixels, cx: &mut Context<Self>) -> bool {
        let moved = scroll_list(&self.list, by);
        if by < px(0.) && self.list.logical_scroll_top().item_ix == 0 {
            self.load_older(cx);
        }
        moved
    }

    /// The message row `ix` belongs to.
    fn message_of(&self, ix: usize) -> Option<MessageId> {
        match self.rows.get(ix)?.key {
            model::RowKey::Header(m, _) | model::RowKey::Part(m, ..) | model::RowKey::Status(m) => Some(m),
            model::RowKey::Top(_) | model::RowKey::Empty => None,
        }
    }
}

struct ChatRows(gpui::WeakEntity<ChatWidget>);

impl Rows for ChatRows {
    fn key(&self, ix: usize, cx: &App) -> Option<UnitKey> {
        let chat = self.0.upgrade()?;
        let chat = chat.read(cx);
        Some(unit_key(chat.rows.get(ix)?, chat.store.read(cx).messages(chat.room?)))
    }

    fn position(&self, key: UnitKey, cx: &App) -> Option<usize> {
        let chat = self.0.upgrade()?;
        let chat = chat.read(cx);
        let messages = chat.store.read(cx).messages(chat.room?);
        // Only the rows of its message are compared in full.
        (0..chat.rows.len()).find(|&ix| match chat.message_of(ix) {
            Some(m) => m.0.0 == key.0 && unit_key(&chat.rows[ix], messages) == key,
            None => key == UnitKey::default(),
        })
    }

    /// The message, as far as nobody else's stands in between.
    fn whole(&self, ix: usize, cx: &App) -> std::ops::Range<usize> {
        let Some(chat) = self.0.upgrade() else { return ix..ix + 1 };
        let chat = chat.read(cx);
        let mine = chat.message_of(ix);
        let first = (0..ix).rev().take_while(|&i| chat.message_of(i) == mine).last().unwrap_or(ix);
        let last = (ix..chat.rows.len()).take_while(|&i| chat.message_of(i) == mine).last().unwrap_or(ix);
        first..last + 1
    }

    fn gap(&self) -> &'static str {
        "\n\n"
    }

    fn texts(&self, ix: usize, cx: &App) -> Option<Vec<Piece>> {
        let chat = self.0.upgrade()?;
        let row = chat.read(cx).rows.get(ix)?;
        // Nothing in them can be selected: no need to build them.
        matches!(row.kind, RowKind::Top { .. } | RowKind::Header { .. } | RowKind::Empty).then(Vec::new)
    }

    fn build(&self, ix: usize, window: &mut Window, cx: &mut App) -> AnyElement {
        match self.0.upgrade() {
            Some(chat) => chat.update(cx, |chat, cx| chat.render_row(ix, window, cx)),
            None => gpui::Empty.into_any_element(),
        }
    }
}
