//! Pure (GPUI-free) text editing model used by [`crate::TextInput`].
//!
//! All offsets are UTF-8 byte offsets into [`TextBuffer::text`] and are always
//! kept on `char` boundaries. Cursor movement is grapheme-aware. UTF-16
//! conversion helpers exist for the platform IME bridge.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

const MAX_UNDO: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    text: String,
    selection: Range<usize>,
    reversed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    None,
    Typing,
    Deleting,
}

/// An editable string with a selection, IME marked range and undo history.
#[derive(Clone, Debug)]
pub struct TextBuffer {
    text: String,
    selection: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
    multiline: bool,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    last_edit: EditKind,
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl TextBuffer {
    /// New empty buffer. When `multiline` is false, inserted newlines are
    /// replaced with spaces.
    pub fn new(multiline: bool) -> Self {
        Self {
            text: String::new(),
            selection: 0..0,
            reversed: false,
            marked: None,
            multiline,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit: EditKind::None,
        }
    }

    pub fn with_text(multiline: bool, text: &str) -> Self {
        let mut b = Self::new(multiline);
        b.text = b.sanitize(text);
        let end = b.text.len();
        b.selection = end..end;
        b
    }

    // ── accessors ────────────────────────────────────────────────────────

    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn len(&self) -> usize {
        self.text.len()
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn is_multiline(&self) -> bool {
        self.multiline
    }
    /// Selected byte range (start <= end).
    pub fn selection(&self) -> Range<usize> {
        self.selection.clone()
    }
    /// True when the cursor sits at the start of the selection.
    pub fn is_reversed(&self) -> bool {
        self.reversed
    }
    /// The caret position (the moving end of the selection).
    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }
    /// The fixed end of the selection.
    pub fn anchor(&self) -> usize {
        if self.reversed {
            self.selection.end
        } else {
            self.selection.start
        }
    }
    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }
    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.clone()]
    }
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    // ── whole-buffer ops ─────────────────────────────────────────────────

    /// Replace the whole content (undoable). Cursor goes to the end.
    pub fn set_text(&mut self, text: &str) {
        let text = self.sanitize(text);
        if text == self.text {
            return;
        }
        self.push_undo(EditKind::None);
        self.text = text;
        let end = self.text.len();
        self.selection = end..end;
        self.reversed = false;
        self.marked = None;
    }

    /// Clear the content and the undo history.
    pub fn reset(&mut self) {
        self.text.clear();
        self.selection = 0..0;
        self.reversed = false;
        self.marked = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_edit = EditKind::None;
    }

    // ── selection / movement ─────────────────────────────────────────────

    /// Collapse the selection to `offset`.
    pub fn move_to(&mut self, offset: usize) {
        let o = self.clamp(offset);
        self.selection = o..o;
        self.reversed = false;
        self.last_edit = EditKind::None;
    }

    /// Move the caret to `offset`, keeping the anchor (extends selection).
    pub fn select_to(&mut self, offset: usize) {
        let o = self.clamp(offset);
        let anchor = self.anchor();
        if o < anchor {
            self.selection = o..anchor;
            self.reversed = true;
        } else {
            self.selection = anchor..o;
            self.reversed = false;
        }
        self.last_edit = EditKind::None;
    }

    /// Set an explicit selection.
    pub fn select_range(&mut self, range: Range<usize>, reversed: bool) {
        let (a, b) = (self.clamp(range.start), self.clamp(range.end));
        self.selection = a.min(b)..a.max(b);
        self.reversed = reversed && a != b;
        self.last_edit = EditKind::None;
    }

    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.reversed = false;
        self.last_edit = EditKind::None;
    }

    fn move_or_select(&mut self, offset: usize, extend: bool) {
        if extend {
            self.select_to(offset)
        } else {
            self.move_to(offset)
        }
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && !self.selection.is_empty() {
            self.move_to(self.selection.start);
        } else {
            self.move_or_select(self.prev_boundary(self.cursor()), extend);
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        if !extend && !self.selection.is_empty() {
            self.move_to(self.selection.end);
        } else {
            self.move_or_select(self.next_boundary(self.cursor()), extend);
        }
    }

    pub fn move_word_left(&mut self, extend: bool) {
        self.move_or_select(self.prev_word_boundary(self.cursor()), extend);
    }

    pub fn move_word_right(&mut self, extend: bool) {
        self.move_or_select(self.next_word_boundary(self.cursor()), extend);
    }

    pub fn move_line_start(&mut self, extend: bool) {
        self.move_or_select(self.line_start(self.cursor()), extend);
    }

    pub fn move_line_end(&mut self, extend: bool) {
        self.move_or_select(self.line_end(self.cursor()), extend);
    }

    pub fn move_doc_start(&mut self, extend: bool) {
        self.move_or_select(0, extend);
    }

    pub fn move_doc_end(&mut self, extend: bool) {
        self.move_or_select(self.text.len(), extend);
    }

    /// Logical (hard line) vertical movement keeping the char column.
    /// Used when no visual layout is available. Returns false at the edge.
    pub fn move_vertical_logical(&mut self, down: bool, extend: bool) -> bool {
        let cur = self.cursor();
        let start = self.line_start(cur);
        let col = self.text[start..cur].chars().count();
        let target_line_start = if down {
            let end = self.line_end(cur);
            if end >= self.text.len() {
                self.move_or_select(self.text.len(), extend);
                return false;
            }
            end + 1
        } else {
            if start == 0 {
                self.move_or_select(0, extend);
                return false;
            }
            self.line_start(start - 1)
        };
        let target_end = self.line_end(target_line_start);
        let mut off = target_line_start;
        for (i, (ix, _)) in self.text[target_line_start..target_end].char_indices().enumerate() {
            if i == col {
                off = target_line_start + ix;
                break;
            }
            off = target_end;
        }
        if col == 0 {
            off = target_line_start;
        }
        self.move_or_select(off, extend);
        true
    }

    // ── editing ──────────────────────────────────────────────────────────

    /// Insert (or replace the selection / marked text with) `text`.
    pub fn insert(&mut self, text: &str) {
        let range = self.marked.clone().unwrap_or(self.selection.clone());
        self.replace_range(range, text);
    }

    /// A cut or paste is one undo step, even for a single character.
    pub(crate) fn clipboard_edit(&mut self, text: &str) {
        self.last_edit = EditKind::None;
        self.insert(text);
        self.last_edit = EditKind::None;
    }

    /// Replace `range` with `text`; caret ends after the inserted text.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) {
        let text = self.sanitize(text);
        let (start, end) = (self.clamp(range.start), self.clamp(range.end));
        let (start, end) = (start.min(end), start.max(end));
        let composing = self.marked.is_some();
        let kind = if text.is_empty() {
            EditKind::Deleting
        } else if text.chars().count() == 1 && !text.contains(char::is_whitespace) {
            EditKind::Typing
        } else {
            EditKind::None
        };
        // Coalesce runs of single-char typing / deleting into one undo step.
        if !composing && !(kind != EditKind::None && kind == self.last_edit) {
            self.push_undo(kind);
        }
        self.text.replace_range(start..end, &text);
        let caret = start + text.len();
        self.selection = caret..caret;
        self.reversed = false;
        self.marked = None;
        self.last_edit = kind;
    }

    /// IME: replace `range` (or the marked range, or the selection) with
    /// `text`, mark it, and select `new_selection` *relative to the inserted
    /// text* (byte offsets), or put the caret after it.
    pub fn replace_and_mark(&mut self, range: Option<Range<usize>>, text: &str, new_selection: Option<Range<usize>>) {
        // IME offsets refer to the original text. Each CRLF shrinks by one byte.
        let normalized_offset = |offset: usize| {
            let prefix = &text.as_bytes()[..offset.min(text.len())];
            prefix.len() - prefix.windows(2).filter(|pair| *pair == b"\r\n").count()
        };
        let new_selection = new_selection.map(|r| normalized_offset(r.start)..normalized_offset(r.end));
        let text = self.sanitize(text);
        let range = range.or(self.marked.clone()).unwrap_or(self.selection.clone());
        let (start, end) = (self.clamp(range.start), self.clamp(range.end));
        let (start, end) = (start.min(end), start.max(end));
        if self.marked.is_none() {
            self.push_undo(EditKind::None);
        }
        self.text.replace_range(start..end, &text);
        self.marked = if text.is_empty() {
            None
        } else {
            Some(start..start + text.len())
        };
        self.selection = match new_selection {
            Some(sel) => {
                let a = self.clamp(start + sel.start.min(text.len()));
                let b = self.clamp(start + sel.end.min(text.len()));
                a.min(b)..a.max(b)
            }
            None => start + text.len()..start + text.len(),
        };
        self.reversed = false;
        self.last_edit = EditKind::None;
    }

    pub fn unmark(&mut self) {
        self.marked = None;
    }

    /// Delete the selection or the grapheme before the caret. False if nothing changed.
    pub fn backspace(&mut self) -> bool {
        if self.selection.is_empty() {
            let cur = self.cursor();
            let prev = self.prev_boundary(cur);
            if prev == cur {
                return false;
            }
            self.replace_range(prev..cur, "");
        } else {
            self.replace_range(self.selection.clone(), "");
        }
        true
    }

    /// Delete the selection or the grapheme after the caret. False if nothing changed.
    pub fn delete(&mut self) -> bool {
        if self.selection.is_empty() {
            let cur = self.cursor();
            let next = self.next_boundary(cur);
            if next == cur {
                return false;
            }
            self.replace_range(cur..next, "");
        } else {
            self.replace_range(self.selection.clone(), "");
        }
        true
    }

    pub fn delete_word_left(&mut self) -> bool {
        if !self.selection.is_empty() {
            return self.backspace();
        }
        let cur = self.cursor();
        let prev = self.prev_word_boundary(cur);
        if prev == cur {
            return false;
        }
        self.last_edit = EditKind::None;
        self.replace_range(prev..cur, "");
        true
    }

    pub fn delete_word_right(&mut self) -> bool {
        if !self.selection.is_empty() {
            return self.delete();
        }
        let cur = self.cursor();
        let next = self.next_word_boundary(cur);
        if next == cur {
            return false;
        }
        self.last_edit = EditKind::None;
        self.replace_range(cur..next, "");
        true
    }

    /// Delete from the start of the line to the caret (cmd-backspace).
    pub fn delete_to_line_start(&mut self) -> bool {
        if !self.selection.is_empty() {
            return self.backspace();
        }
        let cur = self.cursor();
        let mut start = self.line_start(cur);
        if start == cur && cur > 0 {
            start = self.prev_boundary(cur); // join with previous line
        }
        if start == cur {
            return false;
        }
        self.last_edit = EditKind::None;
        self.replace_range(start..cur, "");
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo_stack.pop() else { return false };
        self.redo_stack.push(self.snapshot());
        self.restore(snap);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(snap) = self.redo_stack.pop() else { return false };
        self.undo_stack.push(self.snapshot());
        self.restore(snap);
        true
    }

    // ── boundaries ───────────────────────────────────────────────────────

    pub fn prev_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(ix, _)| (ix < offset).then_some(ix))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find_map(|(ix, _)| (ix > offset).then_some(ix))
            .unwrap_or(self.text.len())
    }

    /// Start of the word at/before `offset` (skips whitespace/punctuation first).
    pub fn prev_word_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        let before = &self.text[..offset];
        let mut iter = before.grapheme_indices(true).rev().peekable();
        // skip non-word chars
        let mut pos = offset;
        while let Some(&(ix, ch)) = iter.peek() {
            if is_word_grapheme(ch) {
                break;
            }
            pos = ix;
            iter.next();
        }
        while let Some(&(ix, ch)) = iter.peek() {
            if !is_word_grapheme(ch) {
                break;
            }
            pos = ix;
            iter.next();
        }
        pos
    }

    /// End of the word at/after `offset`.
    pub fn next_word_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        let mut pos = offset;
        let mut iter = self.text[offset..].grapheme_indices(true).peekable();
        while let Some(&(ix, ch)) = iter.peek() {
            if is_word_grapheme(ch) {
                break;
            }
            pos = offset + ix + ch.len();
            iter.next();
        }
        while let Some(&(ix, ch)) = iter.peek() {
            if !is_word_grapheme(ch) {
                break;
            }
            pos = offset + ix + ch.len();
            iter.next();
        }
        pos
    }

    /// Byte range of the word (or run of non-word chars) containing `offset`.
    pub fn word_range_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clamp(offset);
        let probe = self.text[offset..]
            .graphemes(true)
            .next()
            .or_else(|| self.text[..offset].graphemes(true).next_back());
        let Some(probe) = probe else { return offset..offset };
        let word = is_word_grapheme(probe);
        let same = |g: &str| is_word_grapheme(g) == word && g != "\n";
        let mut start = offset;
        for (ix, ch) in self.text[..offset].grapheme_indices(true).rev() {
            if !same(ch) {
                break;
            }
            start = ix;
        }
        let mut end = offset;
        for (ix, ch) in self.text[offset..].grapheme_indices(true) {
            if !same(ch) {
                break;
            }
            end = offset + ix + ch.len();
        }
        start..end
    }

    /// Start of the hard line containing `offset`.
    pub fn line_start(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    /// End (before `\n`) of the hard line containing `offset`.
    pub fn line_end(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[offset..].find('\n').map(|i| offset + i).unwrap_or(self.text.len())
    }

    /// Byte range of the hard line containing `offset` (without `\n`).
    pub fn line_range_at(&self, offset: usize) -> Range<usize> {
        self.line_start(offset)..self.line_end(offset)
    }

    // ── UTF-16 bridge ────────────────────────────────────────────────────

    pub fn len_utf16(&self) -> usize {
        self.text.encode_utf16().count()
    }

    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.text.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.text.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    // ── internals ────────────────────────────────────────────────────────

    /// Clamp to `[0, len]` and floor to a char boundary.
    pub fn clamp(&self, offset: usize) -> usize {
        let mut o = offset.min(self.text.len());
        while o > 0 && !self.text.is_char_boundary(o) {
            o -= 1;
        }
        o
    }

    fn sanitize(&self, text: &str) -> String {
        if self.multiline {
            if text.contains('\r') {
                text.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                text.to_string()
            }
        } else if text.contains(['\n', '\r']) {
            text.replace("\r\n", " ").replace(['\n', '\r'], " ")
        } else {
            text.to_string()
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            selection: self.selection.clone(),
            reversed: self.reversed,
        }
    }

    fn restore(&mut self, snap: Snapshot) {
        self.text = snap.text;
        self.selection = self.clamp(snap.selection.start)..self.clamp(snap.selection.end);
        self.reversed = snap.reversed;
        self.marked = None;
        self.last_edit = EditKind::None;
    }

    fn push_undo(&mut self, kind: EditKind) {
        self.undo_stack.push(self.snapshot());
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.last_edit = kind;
    }
}

fn is_word_grapheme(g: &str) -> bool {
    g.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(s: &str) -> TextBuffer {
        TextBuffer::with_text(true, s)
    }

    #[test]
    fn insert_and_backspace_graphemes() {
        let mut b = TextBuffer::new(true);
        b.insert("he");
        b.insert("llo");
        assert_eq!(b.text(), "hello");
        assert_eq!(b.cursor(), 5);
        b.insert("👍🏽");
        assert!(b.backspace());
        assert_eq!(b.text(), "hello");
        b.move_to(0);
        assert!(!b.backspace());
        assert!(b.delete());
        assert_eq!(b.text(), "ello");
    }

    #[test]
    fn selection_extend_and_reverse() {
        let mut b = buf("abcdef");
        b.move_to(3);
        b.move_left(true);
        b.move_left(true);
        assert_eq!(b.selection(), 1..3);
        assert!(b.is_reversed());
        assert_eq!(b.cursor(), 1);
        b.move_right(true);
        b.move_right(true);
        b.move_right(true);
        assert_eq!(b.selection(), 3..4);
        assert!(!b.is_reversed());
        b.move_left(false);
        assert_eq!(b.selection(), 3..3);
        b.select_all();
        assert_eq!(b.selected_text(), "abcdef");
        b.insert("x");
        assert_eq!(b.text(), "x");
    }

    #[test]
    fn single_line_sanitizes_newlines() {
        let mut b = TextBuffer::new(false);
        b.insert("a\nb\r\nc");
        assert_eq!(b.text(), "a b c");
        let mut m = TextBuffer::new(true);
        m.insert("a\r\nb");
        assert_eq!(m.text(), "a\nb");
    }

    #[test]
    fn word_movement_and_deletion() {
        let mut b = buf("foo bar_baz  qux");
        b.move_word_left(false);
        assert_eq!(b.cursor(), 13);
        b.move_word_left(false);
        assert_eq!(b.cursor(), 4);
        b.move_word_right(false);
        assert_eq!(b.cursor(), 11);
        b.move_doc_end(false);
        assert!(b.delete_word_left());
        assert_eq!(b.text(), "foo bar_baz  ");
        assert!(b.delete_word_left());
        assert_eq!(b.text(), "foo ");
        assert_eq!(b.word_range_at(1), 0..3);

        let mut b = buf("cafe\u{301} noir");
        assert_eq!(b.word_range_at(2), 0..6);
        b.move_doc_start(false);
        assert!(b.delete_word_right());
        assert_eq!(b.text(), " noir");
    }

    #[test]
    fn lines_and_vertical_movement() {
        let mut b = buf("abc\nde\nfghij");
        assert_eq!(b.line_start(5), 4);
        assert_eq!(b.line_end(5), 6);
        b.move_to(2); // ab|c
        assert!(b.move_vertical_logical(true, false));
        assert_eq!(b.cursor(), 6); // de| (clamped)
        assert!(b.move_vertical_logical(true, false));
        assert_eq!(b.cursor(), 9); // fg|hij
        assert!(!b.move_vertical_logical(true, false));
        assert_eq!(b.cursor(), b.len());
        b.move_to(5);
        assert!(b.move_vertical_logical(false, true));
        assert_eq!(b.selection(), 1..5);
        b.move_to(8);
        b.move_line_start(false);
        assert_eq!(b.cursor(), 7);
        b.move_line_end(true);
        assert_eq!(b.selected_text(), "fghij");
    }

    #[test]
    fn delete_to_line_start_joins_lines() {
        let mut b = buf("ab\ncd");
        assert!(b.delete_to_line_start());
        assert_eq!(b.text(), "ab\n");
        assert!(b.delete_to_line_start());
        assert_eq!(b.text(), "ab");
    }

    #[test]
    fn undo_redo_coalesces_typing() {
        let mut b = TextBuffer::new(true);
        for c in ["h", "e", "y"] {
            b.insert(c);
        }
        b.insert(" ");
        for c in ["y", "o"] {
            b.insert(c);
        }
        assert_eq!(b.text(), "hey yo");
        assert!(b.undo());
        assert_eq!(b.text(), "hey ");
        assert!(b.undo());
        assert_eq!(b.text(), "hey");
        assert!(b.undo());
        assert_eq!(b.text(), "");
        assert!(!b.undo());
        assert!(b.redo());
        assert_eq!(b.text(), "hey");
        b.insert("!");
        assert!(!b.can_redo());

        b.clipboard_edit("é");
        b.insert("x");
        assert!(b.undo());
        assert_eq!(b.text(), "hey!é");
        assert!(b.undo());
        assert_eq!(b.text(), "hey!");
    }

    #[test]
    fn ime_marking_utf8_relative_selection() {
        let mut b = buf("A🙂Z");
        // replace the emoji (utf16 1..3 -> utf8 1..5)
        let r = b.range_from_utf16(&(1..3));
        assert_eq!(r, 1..5);
        b.replace_and_mark(Some(r), "é🙂", Some(2..6));
        assert_eq!(b.text(), "Aé🙂Z");
        assert_eq!(b.marked_range(), Some(1..7));
        assert_eq!(b.selection(), 3..7);
        b.replace_and_mark(None, "a\r\n漢z", Some(3..6));
        assert_eq!(b.selected_text(), "漢");
        b.replace_and_mark(None, "漢", None);
        assert_eq!(b.text(), "A漢Z");
        assert_eq!(b.marked_range(), Some(1..4));
        b.insert("字");
        assert_eq!(b.text(), "A字Z");
        assert_eq!(b.marked_range(), None);
        assert_eq!(b.cursor(), 4);
    }

    #[test]
    fn utf16_roundtrip() {
        let b = buf("e🙂漢");
        assert_eq!(b.len_utf16(), 4);
        assert_eq!(b.range_from_utf16(&(1..3)), 1..5);
        assert_eq!(b.range_to_utf16(&(1..8)), 1..4);
        assert_eq!(b.offset_from_utf16(99), 8);
    }

    #[test]
    fn clamp_never_splits_chars() {
        let mut b = buf("é");
        b.move_to(1);
        assert_eq!(b.cursor(), 0);
        b.replace_range(1..99, "x");
        assert_eq!(b.text(), "x");
    }
}
