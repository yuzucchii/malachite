//! Text inputs: single-line [`TextInput`] and multi-line composer
//! ([`TextArea`] = `TextInput::multi_line`). Adapted from GPUI's
//! `examples/input.rs`, extended with wrapping, vertical movement, scrolling,
//! word ops, undo/redo, masking and submit events.
//!
//! ```ignore
//! let composer = cx.new(|cx| TextInput::multi_line(cx).placeholder("Message #general"));
//! cx.subscribe(&composer, |this, input, ev: &InputEvent, cx| match ev {
//!     InputEvent::Submit(text) => { /* send */ input.update(cx, |i, cx| i.clear(cx)); }
//!     InputEvent::Changed => {}
//! }).detach();
//! ```

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler, Entity, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, OngoingScroll, PaintQuad, Pixels, Point, ScrollEvent, SharedString, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, actions, div, fill, point, prelude::*, px, relative, size,
};
use mlc_ui_theme::ActiveTheme;

use crate::buffer::TextBuffer;
use crate::scroll::{ScrollGuard, ScrollProbe};

actions!(
    mlc_input,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Submit,
        ForceSubmit,
        Newline,
        ShowCharacterPalette,
    ]
);

/// Key context of a single-line [`TextInput`].
pub const TEXT_INPUT_CONTEXT: &str = "MlcTextInput";
/// Key context of a multi-line [`TextInput`] (TextArea).
pub const TEXT_AREA_CONTEXT: &str = "MlcTextArea";

/// Alias so call sites can read `TextArea::multi_line(cx)`.
pub type TextArea = TextInput;

/// Events emitted by [`TextInput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    /// The text changed (typing, paste, IME, programmatic `set_text`).
    Changed,
    /// Enter (or cmd-enter) pressed. Carries the current text.
    Submit(String),
}

/// Registers key bindings for both input contexts. Called by [`crate::init`].
pub fn bind_keys(cx: &mut App) {
    let mut bindings = Vec::new();
    for ctx in [TEXT_INPUT_CONTEXT, TEXT_AREA_CONTEXT] {
        let c = Some(ctx);
        bindings.extend([
            KeyBinding::new("backspace", Backspace, c),
            KeyBinding::new("shift-backspace", Backspace, c),
            KeyBinding::new("delete", Delete, c),
            KeyBinding::new("left", Left, c),
            KeyBinding::new("right", Right, c),
            KeyBinding::new("shift-left", SelectLeft, c),
            KeyBinding::new("shift-right", SelectRight, c),
            KeyBinding::new("home", Home, c),
            KeyBinding::new("end", End, c),
            KeyBinding::new("shift-home", SelectHome, c),
            KeyBinding::new("shift-end", SelectEnd, c),
            KeyBinding::new("enter", Submit, c),
            KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, c),
        ]);
        // Modifier-dependent bindings (KeyBinding::new needs &'static str).
        macro_rules! b {
            ($mac:literal, $other:literal, $action:expr) => {
                if cfg!(target_os = "macos") {
                    bindings.push(KeyBinding::new($mac, $action, c));
                } else {
                    bindings.push(KeyBinding::new($other, $action, c));
                }
            };
        }
        b!("cmd-a", "ctrl-a", SelectAll);
        b!("cmd-c", "ctrl-c", Copy);
        b!("cmd-x", "ctrl-x", Cut);
        b!("cmd-v", "ctrl-v", Paste);
        b!("cmd-z", "ctrl-z", Undo);
        b!("cmd-shift-z", "ctrl-shift-z", Redo);
        b!("cmd-enter", "ctrl-enter", ForceSubmit);
        b!("cmd-up", "ctrl-home", DocStart);
        b!("cmd-down", "ctrl-end", DocEnd);
        b!("cmd-shift-up", "ctrl-shift-home", SelectDocStart);
        b!("cmd-shift-down", "ctrl-shift-end", SelectDocEnd);
        b!("alt-left", "ctrl-left", WordLeft);
        b!("alt-right", "ctrl-right", WordRight);
        b!("alt-shift-left", "ctrl-shift-left", SelectWordLeft);
        b!("alt-shift-right", "ctrl-shift-right", SelectWordRight);
        b!("alt-backspace", "ctrl-backspace", DeleteWordLeft);
        b!("alt-delete", "ctrl-delete", DeleteWordRight);
        b!("cmd-backspace", "ctrl-shift-backspace", DeleteToLineStart);
        b!("cmd-left", "alt-home", Home);
        b!("cmd-right", "alt-end", End);
        b!("cmd-shift-left", "alt-shift-home", SelectHome);
        b!("cmd-shift-right", "alt-shift-end", SelectEnd);
        if cfg!(target_os = "macos") {
            bindings.extend([
                KeyBinding::new("ctrl-a", Home, c),
                KeyBinding::new("ctrl-e", End, c),
                KeyBinding::new("ctrl-b", Left, c),
                KeyBinding::new("ctrl-f", Right, c),
                KeyBinding::new("ctrl-h", Backspace, c),
                KeyBinding::new("ctrl-d", Delete, c),
            ]);
        } else {
            bindings.extend([
                KeyBinding::new("ctrl-y", Redo, c),
                KeyBinding::new("ctrl-insert", Copy, c),
                KeyBinding::new("shift-insert", Paste, c),
                KeyBinding::new("shift-delete", Cut, c),
            ]);
        }
    }
    // Single-line: modified Enter also submits (never inserts a newline).
    let c = Some(TEXT_INPUT_CONTEXT);
    bindings.extend([
        KeyBinding::new("shift-enter", Submit, c),
        KeyBinding::new("alt-enter", Submit, c),
    ]);
    // Multi-line only: vertical movement and newline insertion. Single-line
    // inputs leave up/down unbound so parents (pickers) can use them.
    let c = Some(TEXT_AREA_CONTEXT);
    bindings.extend([
        KeyBinding::new("up", Up, c),
        KeyBinding::new("down", Down, c),
        KeyBinding::new("shift-up", SelectUp, c),
        KeyBinding::new("shift-down", SelectDown, c),
        KeyBinding::new("shift-enter", Newline, c),
        KeyBinding::new("alt-enter", Newline, c),
    ]);
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("ctrl-enter", Submit, Some(TEXT_INPUT_CONTEXT)),
            KeyBinding::new("ctrl-enter", Newline, c),
            KeyBinding::new("ctrl-p", Up, c),
            KeyBinding::new("ctrl-n", Down, c),
        ]);
    }
    cx.bind_keys(bindings);
}

struct LaidLine {
    /// Display byte offset of the line start.
    start: usize,
    /// Display byte length (without `\n`).
    len: usize,
    /// Top of the line relative to the content origin.
    y: Pixels,
    rows: usize,
    line: WrappedLine,
}

struct InputLayout {
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    lines: Vec<LaidLine>,
    /// Whether the laid-out text was the placeholder.
    placeholder: bool,
}

/// A themed, focusable text input entity. See the module docs.
pub struct TextInput {
    focus_handle: FocusHandle,
    buffer: TextBuffer,
    placeholder: SharedString,
    field_label: Option<SharedString>,
    multiline: bool,
    masked: bool,
    disabled: bool,
    bordered: bool,
    mono: bool,
    text_size: Option<Pixels>,
    min_rows: usize,
    max_rows: usize,
    submit_on_enter: bool,
    clear_on_submit: bool,
    layout: Option<InputLayout>,
    scroll: Point<Pixels>,
    /// A copy of `scroll` for the scroll guard of a multi-line input (see [`TextInput::set_scroll`]). The guard
    /// reads it while a wheel event is being dispatched, when this entity may be in the middle of an update.
    scroll_mirror: Rc<Cell<Point<Pixels>>>,
    /// Which way the wheel gesture under way goes, for a multi-line input (see [`TextInput::on_scroll`]).
    scroll_axis: OngoingScroll,
    scroll_to_cursor: bool,
    is_selecting: bool,
    goal_x: Option<Pixels>,
}

impl EventEmitter<InputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

const MASK_CHAR: char = '•';

impl TextInput {
    fn new_inner(multiline: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            buffer: TextBuffer::new(multiline),
            placeholder: SharedString::default(),
            field_label: None,
            multiline,
            masked: false,
            disabled: false,
            bordered: !multiline,
            mono: false,
            text_size: None,
            min_rows: 1,
            max_rows: if multiline { 12 } else { 1 },
            submit_on_enter: true,
            clear_on_submit: false,
            layout: None,
            scroll: Point::default(),
            scroll_mirror: Rc::new(Cell::new(Point::default())),
            scroll_axis: OngoingScroll::default(),
            scroll_to_cursor: true,
            is_selecting: false,
            goal_x: None,
        }
    }

    /// The only place the scroll offset is written, so [`Self::scroll_mirror`] is always exact: the scroll guard
    /// of a multi-line input tells "the text moved for this wheel event" from it.
    fn set_scroll(&mut self, scroll: Point<Pixels>) {
        self.scroll = scroll;
        self.scroll_mirror.set(scroll);
    }

    /// How far the text is scrolled, for the tests of containers that hold a text area.
    #[cfg(test)]
    pub(crate) fn scroll_offset(&self) -> Point<Pixels> {
        self.scroll
    }

    /// Single-line input (bordered by default). Enter emits `Submit`.
    pub fn single_line(cx: &mut Context<Self>) -> Self {
        Self::new_inner(false, cx)
    }

    /// Multi-line composer (borderless by default, 1..=12 visible rows).
    /// Enter emits `Submit`, Shift/Alt-Enter inserts a newline.
    pub fn multi_line(cx: &mut Context<Self>) -> Self {
        Self::new_inner(true, cx)
    }

    // ── builders ─────────────────────────────────────────────────────────

    /// Form controls use the persistent label for accessibility, independent of the example text.
    pub fn field(mut self, label: impl Into<SharedString>) -> Self {
        self.focus_handle = self.focus_handle.tab_stop(true);
        self.field_label = Some(label.into());
        self.bordered = true;
        self
    }
    pub fn placeholder(mut self, text: impl Into<SharedString>) -> Self {
        self.placeholder = text.into();
        self
    }
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.buffer = TextBuffer::with_text(self.multiline, &text.into());
        self
    }
    /// Render every char as `•` (API keys / passwords). Copy/cut are disabled.
    pub fn masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }
    pub fn bordered(mut self, bordered: bool) -> Self {
        self.bordered = bordered;
        self
    }
    pub fn mono(mut self, mono: bool) -> Self {
        self.mono = mono;
        self
    }
    pub fn text_size(mut self, size: Pixels) -> Self {
        self.text_size = Some(size);
        self
    }
    /// Visible row range for multi-line inputs (grows with content, then scrolls).
    pub fn rows(mut self, min: usize, max: usize) -> Self {
        self.min_rows = min.max(1);
        self.max_rows = max.max(self.min_rows);
        self
    }
    /// Multi-line only: when false, Enter inserts a newline and cmd-Enter submits.
    pub fn submit_on_enter(mut self, submit: bool) -> Self {
        self.submit_on_enter = submit;
        self
    }
    /// Clear the content after emitting `Submit`.
    pub fn clear_on_submit(mut self, clear: bool) -> Self {
        self.clear_on_submit = clear;
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    // ── public API ───────────────────────────────────────────────────────

    pub fn text(&self) -> &str {
        self.buffer.text()
    }
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
    pub fn is_multiline(&self) -> bool {
        self.multiline
    }
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
    /// The underlying editing model (selection, cursor, …).
    pub fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }
    pub fn cursor_offset(&self) -> usize {
        self.buffer.cursor()
    }

    /// Replace the content (undoable); cursor moves to the end. Emits `Changed`.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        if text == self.buffer.text() {
            return;
        }
        self.buffer.set_text(&text);
        self.changed_silent(cx);
    }

    /// Clear content and undo history. Emits `Changed` if it was non-empty.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let was_empty = self.buffer.is_empty();
        self.buffer.reset();
        self.set_scroll(Point::default());
        if !was_empty {
            self.changed_silent(cx);
        } else {
            cx.notify();
        }
    }

    /// Insert at the cursor (replacing the selection). Emits `Changed`.
    pub fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer.insert(text);
        self.changed_silent(cx);
    }

    /// Replace a UTF-8 byte range as one undoable edit.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.buffer.replace_range(range, text);
        self.changed_silent(cx);
    }

    pub fn set_placeholder(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = text.into();
        cx.notify();
    }
    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }
    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        cx.notify();
    }
    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.buffer.select_all();
        self.goal_x = None;
        self.scroll_to_cursor = true;
        cx.notify();
    }
    /// Put the caret at byte `offset` (clamped to a char boundary), collapsing the selection.
    pub fn set_cursor(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.buffer.move_to(offset);
        self.goal_x = None;
        self.scroll_to_cursor = true;
        cx.notify();
    }
    pub fn move_cursor_to_end(&mut self, cx: &mut Context<Self>) {
        self.buffer.move_doc_end(false);
        self.goal_x = None;
        self.scroll_to_cursor = true;
        cx.notify();
    }

    /// Focus this input.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }
    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    // ── internals: notifications ────────────────────────────────────────

    fn changed_silent(&mut self, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.scroll_to_cursor = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn after_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus_handle);
        self.changed_silent(cx);
    }

    fn after_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.scroll_to_cursor = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    // ── internals: masking (content offset <-> display offset) ──────────

    fn display_text(&self) -> SharedString {
        if self.masked {
            MASK_CHAR.to_string().repeat(self.buffer.text().chars().count()).into()
        } else {
            SharedString::from(self.buffer.text().to_string())
        }
    }

    fn content_to_display(&self, offset: usize) -> usize {
        if self.masked {
            let o = self.buffer.clamp(offset);
            self.buffer.text()[..o].chars().count() * MASK_CHAR.len_utf8()
        } else {
            offset
        }
    }

    fn display_to_content(&self, offset: usize) -> usize {
        if self.masked {
            let n = offset / MASK_CHAR.len_utf8();
            self.buffer
                .text()
                .char_indices()
                .nth(n)
                .map(|(i, _)| i)
                .unwrap_or(self.buffer.len())
        } else {
            self.buffer.clamp(offset)
        }
    }

    // ── internals: layout queries (content-relative coordinates) ────────

    fn content_origin(&self, layout: &InputLayout) -> Point<Pixels> {
        layout.bounds.origin - self.scroll
    }

    fn line_for_display(layout: &InputLayout, d: usize) -> Option<&LaidLine> {
        let ix = layout.lines.partition_point(|l| l.start <= d);
        layout.lines.get(ix.saturating_sub(1))
    }

    /// Caret position (top-left of its row) relative to the content origin.
    fn rel_position_for_offset(&self, offset: usize) -> Option<Point<Pixels>> {
        let layout = self.layout.as_ref()?;
        if layout.placeholder {
            return Some(Point::default());
        }
        let d = self.content_to_display(offset);
        let line = Self::line_for_display(layout, d)?;
        let local = d.saturating_sub(line.start).min(line.len);
        let p = line.line.position_for_index(local, layout.line_height)?;
        Some(point(p.x, p.y + line.y))
    }

    /// Content offset closest to a content-relative point.
    fn offset_for_rel_point(&self, p: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else {
            return self.buffer.len();
        };
        if layout.placeholder || layout.lines.is_empty() {
            return 0;
        }
        let lh = layout.line_height;
        let line = if p.y < px(0.) {
            &layout.lines[0]
        } else {
            layout
                .lines
                .iter()
                .find(|l| p.y < l.y + lh * l.rows)
                .unwrap_or_else(|| layout.lines.last().unwrap())
        };
        let max_y = (lh * line.rows - px(1.)).max(px(0.));
        let local_y = (p.y - line.y).max(px(0.)).min(max_y);
        let ix = line
            .line
            .closest_index_for_position(point(p.x.max(px(0.)), local_y), lh)
            .unwrap_or_else(|i| i)
            .min(line.len);
        self.display_to_content(line.start + ix)
    }

    fn offset_for_window_point(&self, p: Point<Pixels>) -> usize {
        match self.layout.as_ref() {
            Some(layout) => {
                let origin = self.content_origin(layout);
                self.offset_for_rel_point(p - origin)
            }
            None => self.buffer.len(),
        }
    }

    /// Selection rectangles (content-relative) for a content byte range.
    fn rel_rects_for_range(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let Some(layout) = self.layout.as_ref() else {
            return Vec::new();
        };
        if layout.placeholder || range.is_empty() {
            return Vec::new();
        }
        let lh = layout.line_height;
        let full_w = layout.bounds.size.width.max(px(1.));
        let (ds, de) = (self.content_to_display(range.start), self.content_to_display(range.end));
        let newline_w = px(5.);
        let mut out = Vec::new();
        for l in &layout.lines {
            let (s, e) = (l.start, l.start + l.len);
            if de < s || ds > e {
                continue;
            }
            let a = ds.max(s) - s;
            let b = de.min(e) - s;
            let ext = de > e;
            if a == b && !ext {
                continue;
            }
            let (Some(pa), Some(pb)) = (l.line.position_for_index(a, lh), l.line.position_for_index(b, lh)) else {
                continue;
            };
            let ext_w = if ext { newline_w } else { px(0.) };
            if pa.y == pb.y {
                out.push(Bounds::from_corners(
                    point(pa.x, l.y + pa.y),
                    point(pb.x + ext_w, l.y + pa.y + lh),
                ));
            } else {
                out.push(Bounds::from_corners(
                    point(pa.x, l.y + pa.y),
                    point(full_w.max(pa.x), l.y + pa.y + lh),
                ));
                if pb.y - pa.y > lh {
                    out.push(Bounds::from_corners(
                        point(px(0.), l.y + pa.y + lh),
                        point(full_w, l.y + pb.y),
                    ));
                }
                out.push(Bounds::from_corners(
                    point(px(0.), l.y + pb.y),
                    point(pb.x + ext_w, l.y + pb.y + lh),
                ));
            }
        }
        out
    }

    // ── action handlers ─────────────────────────────────────────────────

    fn editable(&self) -> bool {
        !self.disabled
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.backspace() {
            self.after_edit(window, cx);
        }
    }
    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.delete() {
            self.after_edit(window, cx);
        }
    }
    fn delete_word_left(&mut self, _: &DeleteWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.delete_word_left() {
            self.after_edit(window, cx);
        }
    }
    fn delete_word_right(&mut self, _: &DeleteWordRight, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.delete_word_right() {
            self.after_edit(window, cx);
        }
    }
    fn delete_to_line_start(&mut self, _: &DeleteToLineStart, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.delete_to_line_start() {
            self.after_edit(window, cx);
        }
    }
    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_left(false);
        self.after_move(window, cx);
    }
    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_right(false);
        self.after_move(window, cx);
    }
    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_left(true);
        self.after_move(window, cx);
    }
    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_right(true);
        self.after_move(window, cx);
    }
    fn word_left(&mut self, _: &WordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_left(false);
        self.after_move(window, cx);
    }
    fn word_right(&mut self, _: &WordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_right(false);
        self.after_move(window, cx);
    }
    fn select_word_left(&mut self, _: &SelectWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_left(true);
        self.after_move(window, cx);
    }
    fn select_word_right(&mut self, _: &SelectWordRight, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_right(true);
        self.after_move(window, cx);
    }
    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_line_start(false);
        self.after_move(window, cx);
    }
    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_line_end(false);
        self.after_move(window, cx);
    }
    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_line_start(true);
        self.after_move(window, cx);
    }
    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_line_end(true);
        self.after_move(window, cx);
    }
    fn doc_start(&mut self, _: &DocStart, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_doc_start(false);
        self.after_move(window, cx);
    }
    fn doc_end(&mut self, _: &DocEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_doc_end(false);
        self.after_move(window, cx);
    }
    fn select_doc_start(&mut self, _: &SelectDocStart, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_doc_start(true);
        self.after_move(window, cx);
    }
    fn select_doc_end(&mut self, _: &SelectDocEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_doc_end(true);
        self.after_move(window, cx);
    }
    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(false, false, window, cx);
    }
    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(true, false, window, cx);
    }
    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(false, true, window, cx);
    }
    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertical(true, true, window, cx);
    }

    fn move_vertical(&mut self, down: bool, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        let lh = self.layout.as_ref().map(|l| l.line_height);
        let total_h = self
            .layout
            .as_ref()
            .map(|l| l.lines.last().map(|x| x.y + l.line_height * x.rows).unwrap_or_default());
        let pos = self.rel_position_for_offset(self.buffer.cursor());
        match (lh, total_h, pos) {
            (Some(lh), Some(total_h), Some(pos)) if !self.masked || !self.multiline => {
                let x = self.goal_x.unwrap_or(pos.x);
                let target_y = if down { pos.y + lh + lh / 2. } else { pos.y - lh / 2. };
                let target = if target_y < px(0.) {
                    0
                } else if target_y >= total_h {
                    self.buffer.len()
                } else {
                    self.offset_for_rel_point(point(x, target_y))
                };
                if extend {
                    self.buffer.select_to(target)
                } else {
                    self.buffer.move_to(target)
                }
                self.after_move(window, cx);
                self.goal_x = Some(x);
            }
            _ => {
                self.buffer.move_vertical_logical(down, extend);
                self.after_move(window, cx);
            }
        }
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        self.after_move(window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.buffer.selection().is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.buffer.selected_text().to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.masked || !self.editable() || self.buffer.selection().is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.buffer.selected_text().to_string()));
        self.buffer.clipboard_edit("");
        self.after_edit(window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() {
            return;
        }
        if let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|s| !s.is_empty())
        {
            self.buffer.clipboard_edit(&text);
            self.after_edit(window, cx);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.undo() {
            self.after_edit(window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if self.editable() && self.buffer.redo() {
            self.after_edit(window, cx);
        }
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline && !self.submit_on_enter {
            if self.editable() {
                self.buffer.insert("\n");
                self.after_edit(window, cx);
            }
            return;
        }
        self.do_submit(window, cx);
    }

    fn force_submit(&mut self, _: &ForceSubmit, window: &mut Window, cx: &mut Context<Self>) {
        self.do_submit(window, cx);
    }

    fn do_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.buffer.unmark();
        cx.emit(InputEvent::Submit(self.buffer.text().to_string()));
        if self.clear_on_submit {
            self.buffer.reset();
            self.set_scroll(Point::default());
            self.after_edit(window, cx);
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.multiline && self.editable() {
            self.buffer.insert("\n");
            self.after_edit(window, cx);
        }
    }

    fn show_character_palette(&mut self, _: &ShowCharacterPalette, window: &mut Window, _: &mut Context<Self>) {
        window.show_character_palette();
    }

    fn on_menu_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let m = key.modifiers;
        if m.alt
            || m.control
            || m.platform
            || !matches!((m.shift, key.key.as_str()), (true, "f10") | (false, "contextmenu" | "menu"))
        {
            return;
        }
        let Some(layout) = &self.layout else { return };
        let caret = self.content_origin(layout) + self.rel_position_for_offset(self.buffer.cursor()).unwrap_or_default();
        let pos = point(caret.x, caret.y + layout.line_height);
        mlc_ui_theme::control_menu(mlc_ui_theme::Control::Editor, pos, window, cx);
    }

    // ── mouse ───────────────────────────────────────────────────────────

    fn on_context_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus(window, cx);
        self.is_selecting = false;
        let offset = self.offset_for_window_point(event.position);
        let selection = self.buffer.selection();
        if offset < selection.start || offset > selection.end {
            self.buffer.move_to(offset);
            self.after_move(window, cx);
        }
        mlc_ui_theme::control_menu(mlc_ui_theme::Control::Editor, event.position, window, cx);
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = true;
        window.request_virtual_keyboard();
        let off = self.offset_for_window_point(event.position);
        if event.modifiers.shift {
            self.buffer.select_to(off);
        } else {
            match event.click_count {
                2 => {
                    let r = if self.masked {
                        0..self.buffer.len()
                    } else {
                        self.buffer.word_range_at(off)
                    };
                    self.buffer.select_range(r, false);
                }
                n if n >= 3 => {
                    let r = if self.multiline {
                        self.buffer.line_range_at(off)
                    } else {
                        0..self.buffer.len()
                    };
                    self.buffer.select_range(r, false);
                }
                _ => self.buffer.move_to(off),
            }
        }
        self.after_move(window, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting && event.dragging() {
            let off = self.offset_for_window_point(event.position);
            self.buffer.select_to(off);
            self.after_move(window, cx);
        }
    }

    /// Wheel over a multi-line input: scrolls the text when it is taller than the box.
    ///
    /// Passive on purpose: it never stops the event. The [`ScrollGuard`] that [`Render`] puts around a multi-line
    /// input does that, from whether the text really moved (see [`Self::scroll_probe`]), and it also decides when
    /// the text must *not* take the event (the page is being scrolled under a resting pointer). A handler that
    /// stopped the event itself would take that decision away from the guard.
    ///
    /// Up and down only, with the axis lock GPUI has for a `div` that scrolls one way (`scroll_y`): the vertical
    /// jitter of a sideways swipe must not move the text, or the text would take the swipe from what pans behind it.
    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.as_ref() else { return };
        let mut delta = event.delta.pixel_delta(layout.line_height);
        if event.delta.precise() {
            self.scroll_axis.filter(&mut delta, event.touch_phase);
        }
        let total_h = layout
            .lines
            .last()
            .map(|l| l.y + layout.line_height * l.rows)
            .unwrap_or_default();
        let max = (total_h - layout.bounds.size.height).max(px(0.));
        let new_y = (self.scroll.y - delta.y).max(px(0.)).min(max);
        if max <= px(0.) || new_y == self.scroll.y {
            return;
        }
        self.set_scroll(point(self.scroll.x, new_y));
        self.scroll_to_cursor = false;
        cx.notify();
    }

    /// How the scroll guard of a multi-line input reads where the text is scrolled to, and puts it back when the
    /// page slid under a resting pointer. Reads the mirror, never the entity (it may be mid-update then).
    fn scroll_probe(&self, cx: &Context<Self>) -> ScrollProbe {
        let mirror = self.scroll_mirror.clone();
        let this = cx.weak_entity();
        ScrollProbe::custom(move |_| mirror.get()).restoring(move |to, cx| {
            this.update(cx, |input, cx| {
                input.set_scroll(point(input.scroll.x, to.y));
                cx.notify();
            })
            .ok();
        })
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // A masked field (an API key) must not hand its plaintext to input methods, dictation or other
        // text services: they would see what the dots hide. Nothing is exposed and nothing is claimed.
        if self.masked {
            *actual_range = None;
            return None;
        }
        let range = self.buffer.range_from_utf16(&range_utf16);
        actual_range.replace(self.buffer.range_to_utf16(&range));
        Some(self.buffer.text()[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        // Only a caret (no span of the key is ever reported as selected) while masked.
        if self.masked {
            let end = self.buffer.len_utf16();
            return Some(UTF16Selection { range: end..end, reversed: false });
        }
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selection()),
            reversed: self.buffer.is_reversed(),
        })
    }

    fn set_selected_text_range(&mut self, range_utf16: Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let range = self.buffer.range_from_utf16(&range_utf16);
        self.buffer.select_range(range, false);
        self.after_move(window, cx);
    }

    fn text_length_utf16(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        Some(self.buffer.len_utf16())
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        // Composition in a masked field still edits the buffer, but the system is not told where.
        if self.masked {
            return None;
        }
        self.buffer.marked_range().map(|r| self.buffer.range_to_utf16(&r))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.unmark();
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable() || (!self.multiline && !new_text.is_empty() && new_text.trim_matches(['\n', '\r']).is_empty()) {
            return;
        }
        match range_utf16 {
            Some(r) => {
                let r = self.buffer.range_from_utf16(&r);
                self.buffer.replace_range(r, new_text);
            }
            None => self.buffer.insert(new_text),
        }
        self.after_edit(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable() {
            return;
        }
        let range = range_utf16.map(|r| self.buffer.range_from_utf16(&r));
        let rel = new_selected_range_utf16.map(|sel| utf16_to_utf8_in(new_text, sel.start)..utf16_to_utf8_in(new_text, sel.end));
        self.buffer.replace_and_mark(range, new_text, rel);
        self.after_edit(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let origin = self.content_origin(layout);
        let lh = layout.line_height;
        let range = self.buffer.range_from_utf16(&range_utf16);
        let start = self.rel_position_for_offset(range.start)?;
        let end = self.rel_position_for_offset(range.end).unwrap_or(start);
        let width = if end.y == start.y {
            (end.x - start.x).max(px(0.))
        } else {
            px(0.)
        };
        Some(Bounds::new(origin + start, size(width, lh)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = self.buffer.range_from_utf16(&range_utf16);
        let Some(layout) = self.layout.as_ref() else {
            return Vec::new();
        };
        let origin = self.content_origin(layout);
        let rects = self.rel_rects_for_range(range);
        if rects.is_empty() {
            return self
                .bounds_for_range(range_utf16, element_bounds, window, cx)
                .into_iter()
                .collect();
        }
        rects.into_iter().map(|b| Bounds::new(origin + b.origin, b.size)).collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.layout.as_ref()?;
        let off = self.offset_for_window_point(point);
        Some(self.buffer.offset_to_utf16(off))
    }
}

fn utf16_to_utf8_in(text: &str, utf16: usize) -> usize {
    let mut u16 = 0;
    let mut u8 = 0;
    for ch in text.chars() {
        if u16 >= utf16 {
            break;
        }
        u16 += ch.len_utf16();
        u8 += ch.len_utf8();
    }
    u8
}

// ── element ─────────────────────────────────────────────────────────────────

struct InputElement {
    input: Entity<TextInput>,
}

struct InputPrepaint {
    line_height: Pixels,
    origin: Point<Pixels>,
    selections: Vec<PaintQuad>,
    cursor: Option<PaintQuad>,
}

fn build_runs(input: &TextInput, display: &SharedString, is_placeholder: bool, window: &Window, cx: &App) -> Vec<TextRun> {
    let style = window.text_style();
    let theme = cx.theme();
    let color = if is_placeholder || input.disabled {
        theme.colors.text_faint
    } else {
        style.color
    };
    let run = TextRun {
        len: display.len(),
        font: style.font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    if is_placeholder {
        return vec![run];
    }
    match input.buffer.marked_range() {
        Some(m) => {
            let (ms, me) = (input.content_to_display(m.start), input.content_to_display(m.end));
            vec![
                TextRun { len: ms, ..run.clone() },
                TextRun {
                    len: me - ms,
                    underline: Some(UnderlineStyle {
                        color: Some(color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display.len() - me,
                    ..run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect()
        }
        None => vec![run],
    }
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = InputPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let input = self.input.read(cx);
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        if !input.multiline {
            style.size.height = line_height.into();
            return (window.request_layout(style, [], cx), ());
        }
        let is_placeholder = input.buffer.is_empty();
        let display = if is_placeholder {
            input.placeholder.clone()
        } else {
            input.display_text()
        };
        let runs = build_runs(input, &display, is_placeholder, window, cx);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let (min_rows, max_rows) = (input.min_rows, input.max_rows);
        let layout_id = window.request_measured_layout(style, move |known, available, window, _cx| {
            let width = known.width.or(match available.width {
                gpui::AvailableSpace::Definite(w) => Some(w),
                _ => None,
            });
            let rows: usize = window
                .text_system()
                .shape_text(display.clone(), font_size, &runs, width, None)
                .map(|lines| lines.iter().map(|l| l.row_count()).sum())
                .unwrap_or(1);
            let rows = rows.clamp(min_rows, max_rows);
            size(width.unwrap_or(px(200.)), line_height * rows)
        });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> InputPrepaint {
        let line_height = window.line_height();
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let (lines, is_placeholder, multiline) = {
            let input = self.input.read(cx);
            let is_placeholder = input.buffer.is_empty();
            let display = if is_placeholder {
                input.placeholder.clone()
            } else {
                input.display_text()
            };
            let runs = build_runs(input, &display, is_placeholder, window, cx);
            let wrap = input.multiline.then_some(bounds.size.width);
            let shaped = window
                .text_system()
                .shape_text(display.clone(), font_size, &runs, wrap, None)
                .unwrap_or_default();
            let mut lines = Vec::with_capacity(shaped.len());
            let mut start = 0;
            let mut y = px(0.);
            for line in shaped {
                let len = line.len();
                let rows = line.row_count().max(1);
                lines.push(LaidLine {
                    start,
                    len,
                    y,
                    rows,
                    line,
                });
                start += len + 1;
                y += line_height * rows;
            }
            (lines, is_placeholder, input.multiline)
        };

        // Store the fresh layout, then compute scroll + decorations.
        let theme_accent = cx.theme().colors.accent;
        let selection_color = cx.theme().colors.accent.opacity(0.32);
        self.input.update(cx, |input, _| {
            input.layout = Some(InputLayout {
                bounds,
                line_height,
                lines,
                placeholder: is_placeholder,
            });
        });
        let input = self.input.read(cx);
        let layout = input.layout.as_ref().unwrap();
        let total_h = layout.lines.last().map(|l| l.y + line_height * l.rows).unwrap_or(line_height);
        let content_w = layout.lines.iter().map(|l| l.line.content_width()).fold(px(0.), Pixels::max);
        let cursor_off = input.buffer.cursor();
        let caret = input.rel_position_for_offset(cursor_off).unwrap_or_default();
        let mut scroll = input.scroll;
        if multiline {
            scroll.x = px(0.);
            if input.scroll_to_cursor {
                if caret.y < scroll.y {
                    scroll.y = caret.y;
                } else if caret.y + line_height > scroll.y + bounds.size.height {
                    scroll.y = caret.y + line_height - bounds.size.height;
                }
            }
            scroll.y = scroll.y.min((total_h - bounds.size.height).max(px(0.))).max(px(0.));
        } else {
            scroll.y = px(0.);
            let w = bounds.size.width;
            if input.scroll_to_cursor {
                if caret.x < scroll.x {
                    scroll.x = caret.x;
                } else if caret.x + px(2.) > scroll.x + w {
                    scroll.x = caret.x + px(2.) - w;
                }
            }
            scroll.x = scroll.x.min((content_w + px(2.) - w).max(px(0.))).max(px(0.));
        }
        let origin = bounds.origin - scroll;
        let sel = input.buffer.selection();
        let selections: Vec<PaintQuad> = if sel.is_empty() {
            Vec::new()
        } else {
            input
                .rel_rects_for_range(sel.clone())
                .into_iter()
                .map(|r| fill(Bounds::new(origin + r.origin, r.size), selection_color))
                .collect()
        };
        let cursor = (sel.is_empty() && !input.disabled)
            .then(|| fill(Bounds::new(origin + caret, size(px(1.5), line_height)), theme_accent));
        self.input.update(cx, |input, _| {
            input.set_scroll(scroll);
            input.scroll_to_cursor = false;
        });
        InputPrepaint {
            line_height,
            origin,
            selections,
            cursor,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        prepaint: &mut InputPrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(&focus_handle, ElementInputHandler::new(bounds, self.input.clone()), cx);
        let focused = focus_handle.is_focused(window);
        // Temporarily take the laid lines out of the entity to paint them.
        let lines = self
            .input
            .update(cx, |input, _| input.layout.as_mut().map(|l| std::mem::take(&mut l.lines)))
            .unwrap_or_default();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.selections.drain(..) {
                window.paint_quad(quad);
            }
            for l in &lines {
                let origin = point(prepaint.origin.x, prepaint.origin.y + l.y);
                if origin.y > bounds.bottom() || origin.y + prepaint.line_height * l.rows < bounds.top() {
                    continue;
                }
                let _ = l.line.paint(origin, prepaint.line_height, TextAlign::Left, None, window, cx);
            }
            if focused && let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        });
        self.input.update(cx, |input, _| {
            if let Some(layout) = input.layout.as_mut() {
                layout.lines = lines;
            }
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let colors = &theme.colors;
        let m = &theme.metrics;
        let text_size = self.text_size.unwrap_or(m.text_base);
        let line_height = (text_size * 1.45).round();
        let focused = self.focus_handle.is_focused(window);
        let font = if self.mono {
            theme.fonts.mono.clone()
        } else {
            theme.fonts.ui.clone()
        };
        let ctx = if self.multiline {
            TEXT_AREA_CONTEXT
        } else {
            TEXT_INPUT_CONTEXT
        };
        let border = if focused { colors.accent } else { colors.border_strong };
        let (pad_x, pad_y) = if self.field_label.is_some() {
            (px(11.), px(9.))
        } else {
            (m.gap, px(5.))
        };
        let (bg, text_color, radius) = (colors.background, colors.text, m.radius);
        let hover_border = colors.text_faint.opacity(0.66);

        let input = div()
            .flex()
            .w_full()
            .min_w_0()
            .key_context(ctx)
            .track_focus(&self.focus_handle)
            .id("editable-text")
            .tab_stop(true)
            .role(gpui::Role::TextInput)
            .aria_label(self.field_label.clone().unwrap_or_else(|| self.placeholder.clone()))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_context_click))
            .on_key_down(cx.listener(Self::on_menu_key))
            .cursor(if self.disabled {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            })
            .when(!self.disabled, |d| {
                d.on_action(cx.listener(Self::backspace))
                    .on_action(cx.listener(Self::delete))
                    .on_action(cx.listener(Self::delete_word_left))
                    .on_action(cx.listener(Self::delete_word_right))
                    .on_action(cx.listener(Self::delete_to_line_start))
                    .on_action(cx.listener(Self::cut))
                    .on_action(cx.listener(Self::paste))
                    .on_action(cx.listener(Self::undo))
                    .on_action(cx.listener(Self::redo))
                    .on_action(cx.listener(Self::submit))
                    .on_action(cx.listener(Self::force_submit))
                    .on_action(cx.listener(Self::newline))
            })
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_doc_start))
            .on_action(cx.listener(Self::select_doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::show_character_palette))
            .when(self.multiline, |d| {
                d.on_action(cx.listener(Self::up))
                    .on_action(cx.listener(Self::down))
                    .on_action(cx.listener(Self::select_up))
                    .on_action(cx.listener(Self::select_down))
                    .on_scroll(cx.listener(Self::on_scroll))
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .font_family(font)
            .text_size(text_size)
            .line_height(line_height)
            .text_color(text_color)
            .when(self.bordered, |d| {
                d.px(pad_x)
                    .py(pad_y)
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .when(!focused && self.field_label.is_some(), |d| {
                        d.hover(move |s| s.border_color(hover_border))
                    })
            })
            .when(self.disabled, |d| d.opacity(0.6))
            .child(InputElement { input: cx.entity() });
        if self.multiline {
            // A multi-line input scrolls its own text from `on_scroll`, which GPUI knows nothing about: the guard
            // makes it a scroll container among the others (a form in a modal, a page of settings), so the wheel
            // moves the text or the page, never both (docs/specs/scroll.md).
            ScrollGuard::new(input, self.scroll_probe(cx)).into_any_element()
        } else {
            input.into_any_element()
        }
    }
}

/// A multi-line input scrolls its own text, and it usually sits inside something that scrolls too (a form in a modal,
/// a page of settings, the orchestration panel): one wheel event moves the text or the page, never both.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, Entity, ScrollHandle, TestAppContext, TouchPhase, VisualTestContext, Window, div, prelude::*, px};

    use super::TextInput;
    use crate::ScrollExt;
    use crate::test_scene::{event, open, pause, wheel, y};

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")
    }

    /// A 3-row text area of `n` lines of text, the caret at the start.
    fn text_area(cx: &mut TestAppContext, n: usize) -> Entity<TextInput> {
        let input = cx.new(|cx| TextInput::multi_line(cx).rows(1, 3).with_text(lines(n)));
        input.update(cx, |i, cx| i.set_cursor(0, cx));
        input
    }

    /// A 300 px page: `above` px of spacer, the text area (marked "ta"), a long spacer.
    fn page(handle: &ScrollHandle, input: &Entity<TextInput>, above: f32) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let (handle, input) = (handle.clone(), input.clone());
        move |_, _| {
            div()
                .size(px(300.))
                .scroll_y("page")
                .track_scroll(&handle)
                .child(div().h(px(above)))
                .child(div().debug_selector(|| "ta".into()).child(input.clone()))
                .child(div().h(px(800.)))
                .into_any_element()
        }
    }

    /// The middle of the text area, where a wheel event is aimed.
    fn over_text(cx: &mut VisualTestContext) -> (f32, f32) {
        let b = cx.debug_bounds("ta").expect("the text area is drawn");
        (f32::from(b.origin.x + b.size.width / 2.), f32::from(b.origin.y + b.size.height / 2.))
    }

    fn text_y(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> f32 {
        input.read_with(cx, |i, _| f32::from(i.scroll.y))
    }

    /// How far the text can scroll: all its rows minus the three that show.
    fn text_range(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> f32 {
        input.read_with(cx, |i, _| {
            let layout = i.layout.as_ref().expect("laid out");
            let total = layout.lines.last().map(|l| l.y + layout.line_height * l.rows).unwrap();
            f32::from(total - layout.bounds.size.height)
        })
    }

    #[gpui::test]
    fn a_text_area_in_a_page_scrolls_its_text_alone_and_hands_the_wheel_over_at_its_end(cx: &mut TestAppContext) {
        let (pg, input) = (ScrollHandle::new(), text_area(cx, 30));
        let (_, cx) = open(cx, page(&pg, &input, 50.));
        let (px_, py) = over_text(cx);
        let range = text_range(&input, cx);
        assert!(range > 300., "thirty rows in a three row box ({range})");

        cx.simulate_event(wheel(px_, py, -30.));
        assert_eq!((text_y(&input, cx), y(&pg)), (30., 0.), "the text moves and the page does not");
        cx.simulate_event(wheel(px_, py, -5000.));
        assert_eq!((text_y(&input, cx), y(&pg)), (range, 0.));
        cx.simulate_event(wheel(px_, py, -30.));
        assert_eq!((text_y(&input, cx), y(&pg)), (range, 0.), "the end of the text holds the rest of the gesture");
        pause(cx);
        cx.simulate_event(wheel(px_, py, -30.));
        assert_eq!((text_y(&input, cx), y(&pg)), (range, -30.), "a new flick at the end of the text scrolls the page");
        // The mirror the guard reads is the text's real position all along.
        input.read_with(cx, |i, _| assert_eq!(i.scroll_mirror.get(), i.scroll));
    }

    #[gpui::test]
    fn a_text_area_that_cannot_scroll_hands_everything_to_the_page(cx: &mut TestAppContext) {
        let (pg, input) = (ScrollHandle::new(), text_area(cx, 2));
        let (_, cx) = open(cx, page(&pg, &input, 50.));
        let (px_, py) = over_text(cx);
        cx.simulate_event(wheel(px_, py, -30.));
        assert_eq!((text_y(&input, cx), y(&pg)), (0., -30.), "two lines fit in the box: the page scrolls");
    }

    #[gpui::test]
    fn a_text_area_at_its_start_hands_an_upward_wheel_to_the_page(cx: &mut TestAppContext) {
        let (pg, input) = (ScrollHandle::new(), text_area(cx, 30));
        let (scene, cx) = open(cx, page(&pg, &input, 150.));
        pg.set_offset(gpui::point(px(0.), px(-100.)));
        crate::test_scene::redraw(cx, &scene);
        let (px_, py) = over_text(cx);
        cx.simulate_event(wheel(px_, py, 30.));
        assert_eq!((text_y(&input, cx), y(&pg)), (0., -70.));
    }

    /// A flick of the page with a resting pointer carries the text area under it. The text area's own wheel handler
    /// moves its text first; the guard puts it back and the page keeps its gesture.
    #[gpui::test]
    fn a_text_area_sliding_under_a_resting_pointer_does_not_steal_the_page_flick(cx: &mut TestAppContext) {
        let (pg, input) = (ScrollHandle::new(), text_area(cx, 30));
        let (_, cx) = open(cx, page(&pg, &input, 100.));
        // The pointer rests above the text area (y 100..160), which comes under it from the third event on.
        for step in 1..=6 {
            cx.simulate_event(wheel(100., 50., -30.));
            cx.executor().advance_clock(std::time::Duration::from_millis(16));
            assert_eq!(y(&pg), -30. * step as f32, "step {step}: the page keeps its gesture");
            assert_eq!(text_y(&input, cx), 0., "step {step}: the text under the pointer stays where it was");
        }
        input.read_with(cx, |i, _| assert_eq!(i.scroll_mirror.get(), i.scroll, "the restore keeps the mirror exact"));
    }

    /// A text area scrolls up and down only. A swipe to the side has the vertical jitter of a hand in it, and it belongs
    /// to what pans sideways behind the text (the dock in a window that is too small for it).
    #[gpui::test]
    fn a_sideways_swipe_over_a_text_area_pans_what_is_behind_it(cx: &mut TestAppContext) {
        let (canvas, input) = (ScrollHandle::new(), text_area(cx, 30));
        let (cv, ta) = (canvas.clone(), input.clone());
        let (_, cx) = open(cx, move |_, _| {
            div()
                .size(px(300.))
                .scroll_xy("canvas")
                .track_scroll(&cv)
                .child(div().w(px(600.)).h(px(900.)).child(div().w(px(300.)).debug_selector(|| "ta".into()).child(ta.clone())))
                .into_any_element()
        });
        let (px_, py) = over_text(cx);
        for (dx, dy) in [(-20., -3.), (-30., 0.), (-25., -2.), (-25., 1.)] {
            cx.simulate_event(event(px_, py, dx, dy, TouchPhase::Moved));
        }
        assert_eq!((f32::from(canvas.offset().x), y(&canvas)), (-100., 0.), "the swipe pans the canvas");
        assert_eq!(text_y(&input, cx), 0., "and the text stays where it is");
        // A vertical gesture is still the text's, sideways jitter and all.
        pause(cx);
        let (px_, py) = (px_ - 100., py);
        for (dx, dy) in [(-1., -20.), (-2., -30.)] {
            cx.simulate_event(event(px_, py, dx, dy, TouchPhase::Moved));
        }
        assert_eq!((text_y(&input, cx), f32::from(canvas.offset().x), y(&canvas)), (50., -100., 0.));
    }

    #[gpui::test]
    fn clearing_and_submitting_keep_the_scroll_mirror_exact(cx: &mut TestAppContext) {
        let (pg, input) = (ScrollHandle::new(), text_area(cx, 30));
        let (_, cx) = open(cx, page(&pg, &input, 50.));
        let (px_, py) = over_text(cx);
        cx.simulate_event(wheel(px_, py, -90.));
        assert_eq!(text_y(&input, cx), 90.);
        input.read_with(cx, |i, _| assert_eq!(i.scroll_mirror.get(), i.scroll));
        input.update(cx, |i, cx| i.clear(cx));
        input.read_with(cx, |i, _| assert_eq!((i.scroll, i.scroll_mirror.get()), (Default::default(), Default::default())));
        cx.run_until_parked();
        input.read_with(cx, |i, _| assert_eq!(i.scroll_mirror.get(), i.scroll, "and after the next frame"));
    }
}
