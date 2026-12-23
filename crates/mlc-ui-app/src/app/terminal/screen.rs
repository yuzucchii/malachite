//! Draws a live shell: the visible rows of its grid, the selection, the cursor and a scrollbar, in cells of one size.
//! How many cells there are follows from the space, so the element tells the terminal ([`Terminal::fit`]) before it
//! reads the grid, and lines wrap at the edge of the panel in the same frame.
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::point_to_viewport;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use gpui::{
    BorderStyle, Bounds, ContentMask, CursorStyle, DispatchPhase, Element, ElementId, ElementInputHandler, Font, FontFeatures, FontStyle,
    FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, ScrollEvent, ShapedLine, StrikethroughStyle, Style, TextAlign, TextRun, UnderlineStyle, fill, outline, point,
    relative, size,
};
use mlc_ui_theme::Theme;

use super::*;

/// Room at the right for the scrollbar.
pub(super) const BAR: Pixels = px(12.);

pub(super) struct ScreenElement(pub Entity<Terminal>);

/// Where the screen is, for the pointer.
#[derive(Clone, Copy)]
pub(super) struct View {
    pub bounds: Bounds<Pixels>,
    pub cell: gpui::Size<Pixels>,
}

impl View {
    /// Where the scrollbar's thumb moves.
    pub fn track(&self) -> Bounds<Pixels> { self.bounds }

    /// The column and line under `position` (the nearest one outside), and whether it is in the cell's right half.
    pub fn cell_at(&self, position: Point<Pixels>, columns: usize, lines: usize) -> (usize, usize, bool) {
        let x = ((position.x - self.bounds.left()) / self.cell.width).max(0.);
        let y = ((position.y - self.bounds.top()) / self.cell.height).max(0.);
        let column = x as usize;
        if column >= columns { (columns - 1, (y as usize).min(lines - 1), true) } else { (column, (y as usize).min(lines - 1), x.fract() > 0.5) }
    }
}

/// The scrollbar's thumb for `history` lines above a screen of `lines`, `offset` of them scrolled back.
pub(super) fn thumb(bounds: Bounds<Pixels>, lines: usize, history: usize, offset: usize) -> Option<Bounds<Pixels>> {
    if history == 0 {
        return None;
    }
    let track = bounds.size.height;
    let height = (track * (lines as f32 / (lines + history) as f32)).max(px(24.)).min(track);
    let top = (track - height) * (1. - offset as f32 / history as f32);
    Some(Bounds::new(point(bounds.right() - px(7.), bounds.top() + top), size(px(5.), height)))
}

/// A stretch of text that starts at a column.
struct Piece {
    column: usize,
    row: usize,
    line: ShapedLine,
}

pub(super) struct Prepared {
    hitbox: Hitbox,
    view: View,
    fills: Vec<(Bounds<Pixels>, Hsla)>,
    pieces: Vec<Piece>,
    cursor: Option<Cursor>,
    thumb: Option<Bounds<Pixels>>,
}

struct Cursor {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    /// The character under a block, or what an input method is composing.
    text: Option<ShapedLine>,
    composing: bool,
}

/// A piece while its cells are read.
struct Text {
    column: usize,
    row: usize,
    wide: bool,
    text: String,
    runs: Vec<TextRun>,
}

impl Text {
    fn push(&mut self, chars: impl Iterator<Item = char>, run: &TextRun) {
        let from = self.text.len();
        self.text.extend(chars);
        let len = self.text.len() - from;
        match self.runs.last_mut() {
            Some(last)
                if last.color == run.color && last.font == run.font && last.underline == run.underline && last.strikethrough == run.strikethrough =>
            {
                last.len += len
            }
            _ if len > 0 => self.runs.push(TextRun { len, ..run.clone() }),
            _ => {}
        }
    }
}

/// The parts of a cell that a block character fills (halves and quarters), else `None`.
/// Bits: upper left 1, upper right 2, lower left 4, lower right 8.
fn quarters(c: char) -> Option<u8> {
    Some(match c {
        '█' => 15,
        '▀' => 3,
        '▄' => 12,
        '▌' => 5,
        '▐' => 10,
        '▘' => 1,
        '▝' => 2,
        '▖' => 4,
        '▗' => 8,
        '▚' => 9,
        '▞' => 6,
        '▛' => 7,
        '▜' => 11,
        '▙' => 13,
        '▟' => 14,
        _ => return None,
    })
}

/// The arms of a thin box line from the middle of its cell: left 1, right 2, up 4, down 8.
fn arms(c: char) -> Option<u8> {
    Some(match c {
        '─' => 3,
        '│' => 12,
        '┌' | '╭' => 10,
        '┐' | '╮' => 9,
        '└' | '╰' => 6,
        '┘' | '╯' => 5,
        '├' => 14,
        '┤' => 13,
        '┬' => 11,
        '┴' => 7,
        '┼' => 15,
        _ => return None,
    })
}

/// Boxes and blocks fill their cells, so the lines of a table join whatever the font and the height of a line.
fn drawn(c: char, at: Bounds<Pixels>, out: &mut Vec<Bounds<Pixels>>) -> bool {
    if let Some(parts) = quarters(c) {
        let (w, h) = ((at.size.width / 2.).round(), (at.size.height / 2.).round());
        let mut add = |x0: Pixels, y0: Pixels, x1: Pixels, y1: Pixels| out.push(Bounds::from_corners(point(at.left() + x0, at.top() + y0), point(at.left() + x1, at.top() + y1)));
        let (r, b) = (at.size.width, at.size.height);
        match parts {
            15 => add(px(0.), px(0.), r, b),
            3 => add(px(0.), px(0.), r, h),
            12 => add(px(0.), h, r, b),
            5 => add(px(0.), px(0.), w, b),
            10 => add(w, px(0.), r, b),
            _ => {
                for (bit, x, y) in [(1, false, false), (2, true, false), (4, false, true), (8, true, true)] {
                    if parts & bit != 0 {
                        add(if x { w } else { px(0.) }, if y { h } else { px(0.) }, if x { r } else { w }, if y { b } else { h });
                    }
                }
            }
        }
        return true;
    }
    let Some(parts) = arms(c) else { return false };
    let (x, y) = ((at.left() + at.size.width / 2.).floor(), (at.top() + at.size.height / 2.).floor());
    let one = px(1.);
    let left = if parts & 1 != 0 { at.left() } else { x };
    let right = if parts & 2 != 0 { at.right() } else { x + one };
    let up = if parts & 4 != 0 { at.top() } else { y };
    let down = if parts & 8 != 0 { at.bottom() } else { y + one };
    if parts & 3 != 0 {
        out.push(Bounds::from_corners(point(left, y), point(right, y + one)));
    }
    if parts & 12 != 0 {
        out.push(Bounds::from_corners(point(x, up), point(x + one, down)));
    }
    true
}

fn font(theme: &Theme, flags: Flags) -> Font {
    let mut font = theme.mono_font();
    font.features = FontFeatures::disable_ligatures();
    if flags.contains(Flags::BOLD) {
        font.weight = FontWeight::BOLD;
    }
    if flags.contains(Flags::ITALIC) {
        font.style = FontStyle::Italic;
    }
    font
}

/// What is on the screen: fills under the text, the text, the cursor and the scrollbar's thumb.
type Content = (Vec<(Bounds<Pixels>, Hsla)>, Vec<Piece>, Option<Cursor>, Option<Bounds<Pixels>>);

impl ScreenElement {
    fn read(&self, view: View, focused: bool, window: &mut Window, cx: &App) -> Content {
        let theme = cx.theme();
        let terminal = self.0.read(cx);
        let Some(shell) = terminal.active.and_then(|id| terminal.shells.get(&id)) else { return Default::default() };
        let Some(live) = &shell.live else { return Default::default() };
        let View { bounds, cell } = view;
        let place = |column: usize, row: usize, wide: bool| {
            Bounds::new(
                point(bounds.left() + cell.width * column as f32, bounds.top() + cell.height * row as f32),
                size(cell.width * if wide { 2. } else { 1. }, cell.height),
            )
        };
        let fonts = [Flags::empty(), Flags::BOLD, Flags::ITALIC, Flags::BOLD_ITALIC].map(|f| font(theme, f));
        let selection_color = theme.colors.accent.opacity(0.32);
        let mut fills: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        // Where the last fill ends: (row, column, colour).
        let mut end: Option<(usize, usize, Hsla)> = None;
        let mut boxes: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        let mut texts: Vec<Text> = Vec::new();
        let mut blanks = 0;
        let mut under_cursor = None;

        // The grid is locked while it is read, and the shell's output waits: the text is shaped after.
        let screen = live.screen();
        let content = screen.renderable_content();
        let offset = content.display_offset;
        let bar = thumb(view.track(), screen.screen_lines(), screen.history_size(), offset);
        let cursor_at = point_to_viewport(offset, content.cursor.point).filter(|p| p.line < screen.screen_lines()).map(|p| (p.line, p.column.0));
        let shape = if shell.ended.is_some() { CursorShape::Hidden } else { content.cursor.shape };
        for item in content.display_iter {
            let Some(at) = point_to_viewport(offset, item.point) else { continue };
            let (row, column, flags) = (at.line, at.column.0, item.cell.flags);
            let (mut fg, mut bg) = (item.cell.fg, item.cell.bg);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let filled = (bg != Color::Named(NamedColor::Background)).then(|| palette::resolve(bg, theme, content.colors));
            let marked = content.selection.is_some_and(|s| s.contains(item.point)).then_some(selection_color);
            for color in [filled, marked].into_iter().flatten() {
                // One rectangle for neighbours of one colour.
                if end == Some((row, column, color)) && let Some((fill, _)) = fills.last_mut() {
                    fill.size.width += cell.width;
                } else {
                    fills.push((place(column, row, false), color));
                }
                end = Some((row, column + 1, color));
            }
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let mut color = palette::resolve(fg, theme, content.colors);
            if flags.contains(Flags::DIM) {
                color = color.opacity(0.66);
            }
            let underline = flags.intersects(Flags::ALL_UNDERLINES).then(|| UnderlineStyle {
                thickness: px(1.),
                color: Some(item.cell.underline_color().map_or(color, |c| palette::resolve(c, theme, content.colors))),
                wavy: flags.contains(Flags::UNDERCURL),
            });
            let strikethrough = flags.contains(Flags::STRIKEOUT).then(|| StrikethroughStyle { thickness: px(1.), color: Some(color) });
            let style = usize::from(flags.contains(Flags::BOLD)) + 2 * usize::from(flags.contains(Flags::ITALIC));
            let run = TextRun { len: 0, font: fonts[style].clone(), color, background_color: None, underline, strikethrough };
            let wide = flags.contains(Flags::WIDE_CHAR);
            let mut c = if flags.contains(Flags::HIDDEN) || item.cell.c.is_control() { ' ' } else { item.cell.c };
            if cursor_at == Some((row, column)) {
                under_cursor = Some((c, wide, run.clone()));
            }
            if c != ' ' {
                let mut parts = Vec::new();
                if drawn(c, place(column, row, wide), &mut parts) {
                    boxes.extend(parts.into_iter().map(|part| (part, color)));
                    c = ' ';
                }
            }
            if texts.last().is_some_and(|t| t.row != row) {
                blanks = usize::MAX;
            }
            if c == ' ' && underline.is_none() && strikethrough.is_none() {
                blanks = blanks.saturating_add(1);
                continue;
            }
            // A new piece on a new row, after a wide gap, and around a character of two cells.
            match texts.last_mut() {
                Some(last) if blanks <= 6 && !wide && !last.wide => last.push(std::iter::repeat_n(' ', blanks), &run),
                _ => texts.push(Text { column, row, wide, text: String::new(), runs: Vec::new() }),
            }
            blanks = 0;
            let chars = std::iter::once(c).chain(item.cell.zerowidth().into_iter().flatten().copied());
            texts.last_mut().expect("a piece was just there").push(chars, &run);
        }
        drop(screen);
        // Blocks and box lines go over the fills of their cells.
        fills.extend(boxes);

        let text_size = theme.metrics.text_sm;
        let shape_text = |text: String, runs: &[TextRun], wide: bool| {
            window.text_system().shape_line(text.into(), text_size, runs, (!wide).then_some(cell.width))
        };
        let pieces = texts.into_iter().map(|t| Piece { column: t.column, row: t.row, line: shape_text(t.text, &t.runs, t.wide) }).collect();
        let cursor = cursor_at.filter(|_| shape != CursorShape::Hidden).map(|(row, column)| {
            let (c, wide, run) = under_cursor.unwrap_or_else(|| (' ', false, TextRun { len: 0, font: fonts[0].clone(), color: theme.colors.text, background_color: None, underline: None, strikethrough: None }));
            let shape = if focused { shape } else { CursorShape::HollowBlock };
            let text = if !shell.composing.is_empty() {
                let underline = Some(UnderlineStyle { thickness: px(1.), color: None, wavy: false });
                Some(shape_text(shell.composing.clone(), &[TextRun { len: shell.composing.len(), color: theme.colors.text, underline, ..run }], true))
            } else if shape == CursorShape::Block && c != ' ' {
                Some(shape_text(c.to_string(), &[TextRun { len: c.len_utf8(), color: theme.colors.background, ..run }], true))
            } else {
                None
            };
            Cursor { bounds: place(column, row, wide), shape, text, composing: !shell.composing.is_empty() }
        });
        (fills, pieces, cursor, bar)
    }
}

impl Element for ScreenElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepared;

    fn id(&self) -> Option<ElementId> { None }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> { None }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size = size(relative(1.).into(), relative(1.).into());
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) -> Prepared {
        let theme = cx.theme();
        let text_size = theme.metrics.text_sm;
        let plain = window.text_system().resolve_font(&font(theme, Flags::empty()));
        let advance = window.text_system().em_advance(plain, text_size).unwrap_or(text_size * 0.6);
        // Whole pixels, so the fills of neighbours meet.
        let scale = window.scale_factor();
        let snap = |v: Pixels| (v * scale).round().max(px(1.)) / scale;
        let cell = size(snap(advance), snap(text_size * 1.42));
        let view = View { bounds, cell };
        self.0.update(cx, |terminal, cx| terminal.fit(view, cx));
        let focused = self.0.read(cx).focus.is_focused(window) && window.is_window_active();
        let (fills, pieces, cursor, thumb) = self.read(view, focused, window, cx);
        Prepared { hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal), view, fills, pieces, cursor, thumb }
    }

    fn paint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), at: &mut Prepared, window: &mut Window,
        cx: &mut App,
    ) {
        let (text, back, bar) = {
            let c = &cx.theme().colors;
            (c.text, c.background, c.scrollbar)
        };
        let View { cell, .. } = at.view;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (area, color) in at.fills.drain(..) {
                window.paint_quad(fill(area, color));
            }
            for piece in &at.pieces {
                let origin = point(bounds.left() + cell.width * piece.column as f32, bounds.top() + cell.height * piece.row as f32);
                let _ = piece.line.paint(origin, cell.height, TextAlign::Left, None, window, cx);
            }
            if let Some(cursor) = &at.cursor {
                let b = cursor.bounds;
                let quad = match cursor.shape {
                    _ if cursor.composing => fill(Bounds::new(b.origin, size(cursor.text.as_ref().map_or(b.size.width, |t| t.width), b.size.height)), back),
                    CursorShape::Block => fill(b, text),
                    CursorShape::Beam => fill(Bounds::new(b.origin, size(px(2.), b.size.height)), text),
                    CursorShape::Underline => fill(Bounds::new(point(b.left(), b.bottom() - px(2.)), size(b.size.width, px(2.))), text),
                    CursorShape::HollowBlock | CursorShape::Hidden => outline(b, text.opacity(0.6), BorderStyle::Solid),
                };
                window.paint_quad(quad);
                if let Some(line) = &cursor.text {
                    let _ = line.paint(b.origin, cell.height, TextAlign::Left, None, window, cx);
                }
            }
            if let Some(thumb) = at.thumb {
                window.paint_quad(fill(thumb, bar).corner_radii(px(2.5)));
            }
        });
        window.set_cursor_style(CursorStyle::IBeam, &at.hitbox);

        let terminal = &self.0;
        let focus = terminal.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, terminal.clone()), cx);
        window.on_mouse_event({
            let (terminal, hitbox) = (terminal.clone(), at.hitbox.clone());
            move |e: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    terminal.update(cx, |t, cx| t.mouse_down(e, window, cx));
                    cx.stop_propagation();
                }
            }
        });
        window.on_mouse_event({
            let (terminal, hitbox) = (terminal.clone(), at.hitbox.clone());
            move |e: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && (terminal.read(cx).dragging() || hitbox.is_hovered(window)) {
                    terminal.update(cx, |t, cx| t.mouse_move(e, cx));
                }
            }
        });
        window.on_mouse_event({
            let terminal = terminal.clone();
            move |e: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    terminal.update(cx, |t, cx| t.mouse_up(e, cx));
                }
            }
        });
        window.on_mouse_event({
            let (terminal, hitbox) = (terminal.clone(), at.hitbox.clone());
            move |e: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    terminal.update(cx, |t, cx| t.wheel(e, cx));
                    cx.stop_propagation();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> Bounds<Pixels> { Bounds::new(point(px(10.), px(20.)), size(px(8.), px(18.))) }

    #[test]
    fn boxes_reach_the_edges_of_their_cells() {
        let parts = |c| {
            let mut out = Vec::new();
            drawn(c, at(), &mut out).then_some(out)
        };
        assert_eq!(parts('a'), None);
        assert_eq!(parts('█').unwrap(), [at()]);
        let line = parts('─').unwrap();
        assert!(line.len() == 1 && line[0].left() == px(10.) && line[0].right() == px(18.) && line[0].size.height == px(1.));
        let corner = parts('╭').unwrap();
        assert!(corner[0].right() == px(18.) && corner[1].bottom() == px(38.) && corner[0].top() == corner[1].top(), "{corner:?}");
        assert_eq!(parts('▞').unwrap().len(), 2);
    }

    #[test]
    fn the_pointer_finds_its_cell_and_the_thumb_its_place() {
        let view = View { bounds: Bounds::new(point(px(10.), px(20.)), size(px(200.), px(180.))), cell: size(px(8.), px(18.)) };
        assert_eq!(view.cell_at(point(px(27.), px(39.)), 20, 10), (2, 1, false));
        assert_eq!(view.cell_at(point(px(33.), px(39.)), 20, 10), (2, 1, true));
        assert_eq!(view.cell_at(point(px(0.), px(0.)), 20, 10), (0, 0, false));
        assert_eq!(view.cell_at(point(px(900.), px(900.)), 20, 10), (19, 9, true));
        let track = view.track();
        assert_eq!(thumb(track, 10, 0, 0), None);
        assert_eq!(thumb(track, 10, 30, 0).unwrap().bottom(), track.bottom());
        assert_eq!(thumb(track, 10, 30, 30).unwrap().top(), track.top());
    }
}
