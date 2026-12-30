//! [`SelectArea`]: what one selection can run across. It remembers what was drawn in it and hears the mouse.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
    time::Duration,
};

use gpui::{
    AnyElement, App, Bounds, ClipboardItem, CursorStyle, DispatchPhase, Element, ElementId, EntityId, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, IntoElement, LayoutId, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent, ScrollHandle,
    Task, TextAlign, TextLayout, Window, point, px,
};

use super::{
    END, Grain, Piece, Rows, Selection, Span, Spot, Store, UnitKey, pick, shape, store,
    text::LinkHandler,
};
use crate::scroll::ScrollArea;

/// A hand is not still when it clicks: a press selects once the pointer went this far.
const SLOP: f64 = 3.;
/// A drag scrolls from this close to an edge on, faster the further out it is.
const EDGE: Pixels = px(10.);
const TICK: Duration = Duration::from_millis(16);

/// A place as a number: the row, the text in it, the byte.
type Order = (usize, usize, usize);
type ScrollBy = Rc<dyn Fn(Point<Pixels>, &mut Window, &mut App) -> bool>;

/// What a frame drew of a text.
pub(super) struct Laid {
    pub piece: Piece,
    pub layout: TextLayout,
    pub align: TextAlign,
    pub hitbox: Hitbox,
    pub links: Vec<Range<usize>>,
    pub on_link: Option<LinkHandler>,
}

struct Seen {
    laid: Laid,
    row: usize,
    nth: usize,
    /// The innermost scroll container around it, in the area.
    scroller: Option<ScrollHandle>,
}

struct Row {
    key: UnitKey,
    ix: usize,
    texts: Range<usize>,
}

struct Ground {
    hitbox: Hitbox,
    texts: Range<usize>,
}

/// What the area drew last.
#[derive(Default)]
struct Frame {
    hitbox: Option<Hitbox>,
    texts: Vec<Seen>,
    rows: Vec<Row>,
    /// The row being drawn.
    row: Option<usize>,
    grounds: Vec<Ground>,
    solids: Vec<Hitbox>,
    /// The scroll containers around what is being drawn, innermost last.
    scrollers: Vec<ScrollHandle>,
    /// What is selected.
    marks: Option<(Order, Order)>,
}

impl Frame {
    fn row_of(&self, key: UnitKey) -> Option<&Row> {
        self.rows.iter().find(|row| row.key == key)
    }

    fn texts_of(&self, key: UnitKey) -> Option<&[Seen]> {
        self.row_of(key).map(|row| &self.texts[row.texts.clone()])
    }
}

/// The left button is down on text.
struct Press {
    at: Point<Pixels>,
    /// It is more than a click.
    moved: bool,
    link: Option<(UnitKey, usize, usize)>,
    scroller: Option<ScrollHandle>,
}

struct Hit {
    text: usize,
    /// The place between two characters nearest to the pointer.
    near: usize,
    /// The character meant, and whether the pointer is really on it.
    under: usize,
    exact: bool,
}

#[doc(hidden)]
#[derive(Default)]
pub struct Area {
    view: Cell<Option<EntityId>>,
    rows: RefCell<Option<Rc<dyn Rows>>>,
    scroll: RefCell<Option<ScrollBy>>,
    frame: RefCell<Frame>,
    press: RefCell<Option<Press>>,
    /// The content moved under a drag: the selection's end is looked for again once the next frame is laid out.
    follow: Cell<bool>,
    /// A copy waits for the next frame, which can build rows that are not on screen.
    copying: Cell<bool>,
    edge: RefCell<Option<Task<()>>>,
}

fn visible(hitbox: &Hitbox) -> Bounds<Pixels> {
    hitbox.bounds.intersect(&hitbox.content_mask.bounds)
}

fn shown(hitbox: &Hitbox) -> bool {
    let v = visible(hitbox);
    v.size.width > px(0.) && v.size.height > px(0.)
}

/// `p`, or the nearest point inside of `bounds`.
fn inside(p: Point<Pixels>, bounds: &Bounds<Pixels>) -> Point<Pixels> {
    let last = bounds.bottom_right() - point(px(0.5), px(0.5));
    point(p.x.min(last.x).max(bounds.left()), p.y.min(last.y).max(bounds.top()))
}

/// How far a drag at `p` scrolls `view` in one tick.
fn push(view: Bounds<Pixels>, p: Point<Pixels>) -> Point<Pixels> {
    let along = |p: Pixels, from: Pixels, to: Pixels| {
        let zone = EDGE.min((to - from) / 4.);
        let out = if p < from + zone { p - (from + zone) } else { (p - (to - zone)).max(px(0.)) };
        (out / 3.).clamp(px(-40.), px(40.))
    };
    point(along(p.x, view.left(), view.right()), along(p.y, view.top(), view.bottom()))
}

/// Scrolls `handle` by `by`, down and right positive. Returns whether it moved. For [`SelectArea::on_edge`].
pub fn scroll_handle(handle: &ScrollHandle, by: Point<Pixels>) -> bool {
    let (from, max) = (handle.offset(), handle.max_offset());
    let to = point((from.x - by.x).clamp(-max.x, px(0.)), (from.y - by.y).clamp(-max.y, px(0.)));
    if to != from {
        handle.set_offset(to);
    }
    to != from
}

/// Scrolls `list` by `by`, down positive. Returns whether it moved. For [`SelectArea::on_edge`].
pub fn scroll_list(list: &ListState, by: Pixels) -> bool {
    if by == px(0.) || (by > px(0.) && list.is_scrolled_to_end() == Some(true)) {
        return false;
    }
    let before = list.logical_scroll_top();
    // A list that follows its end has its top "after the last row": what is in view is a viewport above that, and less than
    // two pixels up from there counts as the end again.
    let at_end = by < px(0.) && before.item_ix >= list.item_count();
    list.scroll_by(if at_end { by.min(px(-2.)) - list.viewport_bounds().size.height } else { by });
    let now = list.logical_scroll_top();
    (now.item_ix, now.offset_in_item) != (before.item_ix, before.offset_in_item)
}

impl Area {
    pub(super) fn redraw(&self, cx: &mut App) {
        if let Some(view) = self.view.get() {
            cx.notify(view);
        }
    }

    // ── what is drawn ────────────────────────────────────────────────────

    /// A text was laid out. Returns its number in this frame; `None` when it is in no row.
    pub(super) fn saw(&self, laid: Laid) -> Option<usize> {
        let frame = &mut *self.frame.borrow_mut();
        let row = frame.row?;
        let ix = frame.texts.len();
        let nth = ix - frame.rows[row].texts.start;
        frame.texts.push(Seen { laid, row, nth, scroller: frame.scrollers.last().cloned() });
        Some(ix)
    }

    fn open_row(&self, key: UnitKey, ix: usize) {
        let frame = &mut *self.frame.borrow_mut();
        // A list may lay its rows out a second time in one frame (when something in it asks to be scrolled to); only the
        // last time counts.
        if let Some(again) = frame.rows.iter().position(|row| row.key == key) {
            let texts = frame.rows[again].texts.start;
            frame.rows.truncate(again);
            frame.texts.truncate(texts);
            frame.grounds.retain(|ground| ground.texts.start < texts);
        }
        let start = frame.texts.len();
        frame.row = Some(frame.rows.len());
        frame.rows.push(Row { key, ix, texts: start..start });
    }

    fn close_row(&self) {
        let frame = &mut *self.frame.borrow_mut();
        if let Some(row) = frame.row.take() {
            frame.rows[row].texts.end = frame.texts.len();
        }
    }

    /// The selected part of text `ix` of this frame, and whether the selection goes on behind it.
    pub(super) fn marked(&self, ix: usize) -> Option<(Range<usize>, bool)> {
        let frame = self.frame.borrow();
        let (from, to) = frame.marks?;
        let seen = &frame.texts[ix];
        let (this, len) = ((frame.rows[seen.row].ix, seen.nth), seen.laid.piece.text.len());
        if this < (from.0, from.1) || this > (to.0, to.1) {
            return None;
        }
        let goes_on = this < (to.0, to.1);
        let start = if this == (from.0, from.1) { from.2.min(len) } else { 0 };
        let end = if goes_on { len } else { to.2.min(len) };
        Some((start..end, goes_on))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn enlist(self: &Rc<Self>, store: &Store) {
        let mut areas = store.areas.borrow_mut();
        areas.retain(|area| area.upgrade().is_some_and(|area| !Rc::ptr_eq(&area, self)));
        areas.push(Rc::downgrade(self));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn each<R>(&self, f: &mut impl FnMut(&Laid, Option<Range<usize>>) -> Option<R>) -> Vec<R> {
        let count = self.frame.borrow().texts.len();
        (0..count).filter_map(|ix| f(&self.frame.borrow().texts[ix].laid, self.marked(ix).map(|(range, _)| range))).collect()
    }

    // ── places ───────────────────────────────────────────────────────────

    /// The text nearest to `p`, and the place in it. A pointer outside of the area means what is at its edge.
    fn hit(&self, p: Point<Pixels>) -> Option<Hit> {
        let frame = self.frame.borrow();
        let p = inside(p, &visible(frame.hitbox.as_ref()?));
        let on_screen = |range: Range<usize>| range.filter(|&ix| shown(&frame.texts[ix].laid.hitbox));
        // The innermost ground first: in a short table cell beside a tall one, its own text is meant.
        let ground = frame.grounds.iter().rev().filter(|g| visible(&g.hitbox).contains(&p)).map(|g| g.texts.clone());
        let among = ground.into_iter().find(|texts| on_screen(texts.clone()).next().is_some()).unwrap_or(0..frame.texts.len());
        let away = |ix: &usize| {
            let v = visible(&frame.texts[*ix].laid.hitbox);
            let off = |p: Pixels, from: Pixels, to: Pixels| f32::from((from - p).max(p - to).max(px(0.)));
            (off(p.y, v.top(), v.bottom()), off(p.x, v.left(), v.right()))
        };
        let ix = on_screen(among).min_by(|a, b| away(a).partial_cmp(&away(b)).unwrap_or(std::cmp::Ordering::Equal))?;
        let laid = &frame.texts[ix].laid;
        let seen = visible(&laid.hitbox);
        // Of a text that is partly scrolled out of sight only what shows is meant.
        let p = if seen == laid.hitbox.bounds { p } else { inside(p, &seen) };
        let (under, exact) = shape::under(&laid.layout, &laid.piece.text, p);
        Some(Hit { text: ix, near: pick::floor(&laid.piece.text, shape::nearest(&laid.layout, laid.align, p)), under, exact })
    }

    /// What `hit` selects.
    fn span(&self, hit: &Hit, grain: Grain) -> Span {
        let frame = self.frame.borrow();
        let seen = &frame.texts[hit.text];
        let piece = &seen.laid.piece;
        let range = match grain {
            Grain::Character => hit.near..hit.near,
            Grain::Word => piece.word(hit.under),
            Grain::Paragraph => piece.paragraph(hit.under),
        };
        let spot = |at| Spot { unit: frame.rows[seen.row].key, nth: seen.nth, at, text: piece.text.clone() };
        Span { from: spot(range.start), to: spot(range.end) }
    }

    fn order(&self, spot: &Spot, cx: &App) -> Option<Order> {
        let rows = self.rows.borrow().clone();
        let ix = match rows {
            Some(rows) => rows.position(spot.unit, cx)?,
            None => 0,
        };
        Some((ix, spot.nth, spot.at))
    }

    /// The two ends of a selection, in the order of the text. `None` when a row they stand in is gone.
    pub(super) fn range(&self, selection: &Selection, cx: &App) -> Option<(Order, Order)> {
        let (a, h) = (&selection.anchor, &selection.head);
        let from = self.order(&a.from, cx)?.min(self.order(&h.from, cx)?);
        let to = self.order(&a.to, cx)?.max(self.order(&h.to, cx)?);
        Some((from, to))
    }

    /// All of the thing `spot` is in.
    pub(super) fn all_around(&self, spot: &Spot, cx: &App) -> Option<Span> {
        {
            let frame = self.frame.borrow();
            let texts = frame.texts_of(spot.unit).unwrap_or_default();
            let block = |ix: usize| texts.get(ix).map_or(0, |seen| seen.laid.piece.block);
            let mine = block(spot.nth);
            if mine != 0 {
                let first = (0..=spot.nth).rev().take_while(|&ix| block(ix) == mine).last()?;
                let last = (spot.nth..texts.len()).take_while(|&ix| block(ix) == mine).last()?;
                let at = |nth: usize, end: bool| {
                    let text = texts[nth].laid.piece.text.clone();
                    Spot { unit: spot.unit, nth, at: if end { text.len() } else { 0 }, text }
                };
                return Some(Span { from: at(first, false), to: at(last, true) });
            }
        }
        let rows = self.rows.borrow().clone();
        let (first, last) = match rows {
            Some(rows) => {
                let whole = rows.whole(rows.position(spot.unit, cx)?, cx);
                (rows.key(whole.start, cx)?, rows.key(whole.end.checked_sub(1)?, cx)?)
            }
            None => (spot.unit, spot.unit),
        };
        let at = |unit, end| Spot { unit, nth: end, at: end, text: Default::default() };
        Some(Span { from: at(first, 0), to: at(last, END) })
    }

    /// Finds `spot` again in what was just drawn.
    fn refresh(&self, spot: &mut Spot) {
        let frame = self.frame.borrow();
        let Some(texts) = frame.texts_of(spot.unit).filter(|texts| !texts.is_empty()) else { return };
        if spot.nth == END {
            spot.nth = texts.len() - 1;
            spot.text = texts[spot.nth].laid.piece.text.clone();
            spot.at = spot.text.len();
        } else if let Some(now) = texts.get(spot.nth).map(|seen| &seen.laid.piece.text)
            && *now != spot.text
        {
            spot.at = pick::carried(&spot.text, now, spot.at);
            spot.text = now.clone();
        }
    }

    /// Everything is laid out: what is selected in this frame?
    fn settle(self: &Rc<Self>, store: &Store, window: &mut Window, cx: &mut App) {
        let id = window.window_handle().window_id();
        let follow = self.follow.take() && self.press.borrow().as_ref().is_some_and(|press| press.moved);
        let copying = self.copying.take();
        let Some(mut selection) = store.within(self, id) else { return };
        for span in [&mut selection.anchor, &mut selection.head] {
            self.refresh(&mut span.from);
            self.refresh(&mut span.to);
        }
        if follow && let Some(hit) = self.hit(window.mouse_position()) {
            selection.head = self.span(&hit, selection.grain);
        }
        let range = self.range(&selection, cx);
        if range.is_some() {
            store.selections.borrow_mut().insert(id, selection);
        } else {
            store.selections.borrow_mut().remove(&id);
        }
        let marks = range.filter(|(from, to)| from < to);
        self.frame.borrow_mut().marks = marks;
        if let Some(marks) = marks.filter(|_| copying)
            && let Some(text) = self.collect(marks, Some(window), cx)
        {
            write(text, cx);
        }
    }

    // ── copy ─────────────────────────────────────────────────────────────

    pub(super) fn copy(&self, range: (Order, Order), cx: &mut App) {
        match self.collect(range, None, cx) {
            Some(text) => write(text, cx),
            None => {
                self.copying.set(true);
                self.redraw(cx);
            }
        }
    }

    /// The text between two places. `None`: a row in between has to be built for it, and `window` is only given while a
    /// frame is being laid out, when that is possible.
    fn collect(&self, (from, to): (Order, Order), mut window: Option<&mut Window>, cx: &mut App) -> Option<String> {
        let rows = self.rows.borrow().clone();
        let gap = rows.as_ref().map_or("\n", |rows| rows.gap());
        let mut out = String::new();
        let mut any = false;
        for row in from.0..=to.0 {
            let key = match &rows {
                Some(rows) => rows.key(row, cx)?,
                None => UnitKey::default(),
            };
            let drawn = self.frame.borrow().texts_of(key).map(|texts| texts.iter().map(|seen| seen.laid.piece.clone()).collect::<Vec<_>>());
            let pieces = match (drawn, &rows) {
                (Some(pieces), _) => pieces,
                (None, None) => return None,
                (None, Some(rows)) => match rows.texts(row, cx) {
                    Some(pieces) => pieces,
                    None => build(&**rows, row, window.as_deref_mut()?, cx),
                },
            };
            for (nth, piece) in pieces.iter().enumerate() {
                let (this, len) = ((row, nth), piece.text.len());
                let (first, last) = (this == (from.0, from.1), this == (to.0, to.1));
                if this < (from.0, from.1) || this > (to.0, to.1) {
                    continue;
                }
                let part = if first { from.2.min(len) } else { 0 }..if last { to.2.min(len) } else { len };
                // An end that only touches a text takes nothing of it, not even the line break.
                if (first || last) && part.is_empty() {
                    continue;
                }
                if any {
                    out.push_str(if nth == 0 { gap } else { piece.gap });
                }
                if part.start == 0 && (any || !last) {
                    out.push_str(&piece.lead);
                }
                out.push_str(piece.copied(part));
                any = true;
            }
        }
        Some(out)
    }

    // ── the mouse ────────────────────────────────────────────────────────

    fn link_at(&self, p: Point<Pixels>, window: &Window) -> Option<(UnitKey, usize, usize)> {
        let hit = self.hit(p).filter(|hit| hit.exact)?;
        let frame = self.frame.borrow();
        let seen = &frame.texts[hit.text];
        let link = seen.laid.links.iter().position(|range| range.contains(&hit.under))?;
        seen.laid.hitbox.is_hovered(window).then_some((frame.rows[seen.row].key, seen.nth, link))
    }

    /// Whether a press here is one on text: on it or its ground, and on no control in front of it.
    fn takes_press(&self, window: &Window) -> Option<bool> {
        let frame = self.frame.borrow();
        if frame.solids.iter().any(|solid| solid.is_hovered(window)) {
            return None;
        }
        Some(frame.grounds.iter().any(|g| g.hitbox.is_hovered(window)) || frame.texts.iter().any(|t| t.laid.hitbox.is_hovered(window)))
    }

    fn pressed(self: &Rc<Self>, ev: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        let store = store(cx);
        let id = window.window_handle().window_id();
        let before = store.within(self, id);
        let Some(on_text) = self.takes_press(window) else { return };
        let Some(hit) = self.hit(ev.position).filter(|_| on_text) else {
            if before.is_some() {
                store.put(id, None, cx);
            }
            return;
        };
        // The focus stays where it is (the message box), whatever focusable is around the text.
        window.prevent_default();
        let extends = before.filter(|_| ev.modifiers.shift);
        *self.press.borrow_mut() = Some(Press {
            at: ev.position,
            moved: extends.is_some(),
            link: self.link_at(ev.position, window).filter(|_| ev.click_count == 1),
            scroller: self.frame.borrow().texts[hit.text].scroller.clone(),
        });
        let selection = match extends {
            Some(selection) => Selection { head: self.span(&hit, selection.grain), ..selection },
            None => {
                let grain = match ev.click_count {
                    0 | 1 => Grain::Character,
                    2 => Grain::Word,
                    _ => Grain::Paragraph,
                };
                let span = self.span(&hit, grain);
                Selection { area: Rc::downgrade(self), anchor: span.clone(), head: span, grain }
            }
        };
        store.put(id, Some(selection), cx);
    }

    /// A right click on a word that is not selected selects it, so that there is something to copy.
    fn asked(self: &Rc<Self>, ev: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        if self.takes_press(window) != Some(true) {
            return;
        }
        window.prevent_default();
        let Some(hit) = self.hit(ev.position).filter(|hit| hit.exact) else { return };
        let store = store(cx);
        let id = window.window_handle().window_id();
        let at = {
            let frame = self.frame.borrow();
            let seen = &frame.texts[hit.text];
            (frame.rows[seen.row].ix, seen.nth, hit.under)
        };
        let selected = store.within(self, id).and_then(|s| self.range(&s, cx)).is_some_and(|(from, to)| from <= at && at < to);
        let span = self.span(&hit, Grain::Word);
        if !selected && !span.from.text[span.from.at..span.to.at].trim().is_empty() {
            store.put(id, Some(Selection { area: Rc::downgrade(self), anchor: span.clone(), head: span, grain: Grain::Word }), cx);
        }
    }

    fn dragged(self: &Rc<Self>, ev: &MouseMoveEvent, window: &mut Window, cx: &mut App) {
        {
            let mut press = self.press.borrow_mut();
            let Some(down) = press.as_mut() else { return };
            if ev.pressed_button != Some(MouseButton::Left) {
                // The button went up where this window did not hear it.
                *press = None;
                self.edge.take();
                return;
            }
            if !down.moved && (ev.position - down.at).magnitude() < SLOP {
                return;
            }
            down.moved = true;
        }
        let store = store(cx);
        let id = window.window_handle().window_id();
        let Some(selection) = store.within(self, id) else { return };
        if let Some(hit) = self.hit(ev.position) {
            let head = self.span(&hit, selection.grain);
            let same = |a: &Spot, b: &Spot| (a.unit, a.nth, a.at) == (b.unit, b.nth, b.at);
            if !same(&head.from, &selection.head.from) || !same(&head.to, &selection.head.to) {
                store.put(id, Some(Selection { head, ..selection }), cx);
            }
        }
        if self.edge.borrow().is_none() && self.scroll_at_edge(window, cx) {
            let area = Rc::downgrade(self);
            *self.edge.borrow_mut() = Some(window.spawn(cx, async move |cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    let on = cx.update(|window, cx| area.upgrade().is_some_and(|area| area.scroll_at_edge(window, cx))).unwrap_or(false);
                    if !on {
                        break;
                    }
                }
                if let Some(area) = area.upgrade() {
                    // From inside of the task itself: it ends here, the next move may start another.
                    let task = area.edge.take();
                    if let Some(task) = task {
                        task.detach();
                    }
                }
            }));
        }
    }

    /// Scrolls what a drag at an edge scrolls: the container the drag began in, and the area. Returns whether anything moved.
    fn scroll_at_edge(self: &Rc<Self>, window: &mut Window, cx: &mut App) -> bool {
        let p = window.mouse_position();
        let inner = match self.press.borrow().as_ref() {
            Some(press) if press.moved => press.scroller.clone(),
            _ => return false,
        };
        let mut moved = inner.is_some_and(|handle| scroll_handle(&handle, push(handle.bounds(), p)));
        let view = self.frame.borrow().hitbox.as_ref().map(visible);
        let by = view.map_or_else(Point::default, |view| push(view, p));
        let area = self.scroll.borrow().clone();
        if by != Point::default() && let Some(area) = area {
            moved |= area(by, window, cx);
        }
        if moved {
            self.follow.set(true);
            self.redraw(cx);
        }
        moved
    }

    fn released(self: &Rc<Self>, press: Press, ev: &MouseUpEvent, window: &mut Window, cx: &mut App) {
        if press.moved {
            // A drag is no click on whatever is around the text.
            cx.stop_propagation();
            return;
        }
        let Some(link) = press.link.filter(|link| self.link_at(ev.position, window).as_ref() == Some(link)) else { return };
        let handler = self.frame.borrow().texts_of(link.0).and_then(|texts| texts.get(link.1)).and_then(|seen| seen.laid.on_link.clone());
        if let Some(handler) = handler {
            handler(link.2, window, cx);
        }
    }
}

fn write(text: String, cx: &mut App) {
    if !text.is_empty() {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

/// The texts of a row that is not on screen. Its elements are only asked for their layout, never measured or drawn, so
/// this costs a fraction of drawing the row, and what a row shows is written down in one place.
fn build(rows: &dyn Rows, ix: usize, window: &mut Window, cx: &mut App) -> Vec<Piece> {
    let store = store(cx);
    let outer = store.building.replace(Some(Vec::new()));
    let mut row = rows.build(ix, window, cx);
    window.with_id("select-build", |window| row.request_layout(window, cx));
    store.building.replace(outer).unwrap_or_default()
}

// ── elements ─────────────────────────────────────────────────────────────────

/// See [`area`]. It adds no layout node: the child is laid out as if it stood alone.
pub struct SelectArea {
    id: ElementId,
    child: AnyElement,
    rows: Option<Rc<dyn Rows>>,
    scroll: Option<ScrollBy>,
    auto: bool,
}

/// `child` with everything selectable in it: one selection runs across all of its texts.
pub fn area(id: impl Into<ElementId>, child: impl IntoElement) -> SelectArea {
    SelectArea { id: id.into(), child: child.into_any_element(), rows: None, scroll: None, auto: false }
}

/// An [`area`] where no other one is around it.
pub fn auto_area(id: impl Into<ElementId>, child: impl IntoElement) -> SelectArea {
    SelectArea { auto: true, ..area(id, child) }
}

impl SelectArea {
    /// The child is a virtualized list of these rows, each drawn in a [`unit`].
    pub fn rows(mut self, rows: impl Rows + 'static) -> Self {
        self.rows = Some(Rc::new(rows));
        self
    }

    /// How a drag at its edge scrolls it: by so much, right and down positive. Returns whether anything moved.
    pub fn on_edge(mut self, scroll: impl Fn(Point<Pixels>, &mut Window, &mut App) -> bool + 'static) -> Self {
        self.scroll = Some(Rc::new(scroll));
        self
    }
}

fn within<R>(store: &Store, area: Option<&Rc<Area>>, f: impl FnOnce() -> R) -> R {
    let Some(area) = area else { return f() };
    store.drawing.borrow_mut().push(area.clone());
    let out = f();
    store.drawing.borrow_mut().pop();
    out
}

impl Element for SelectArea {
    type RequestLayoutState = Rc<Area>;
    /// Whether it is the one its texts belong to.
    type PrepaintState = bool;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, Rc<Area>) {
        let area = match id {
            Some(id) => window.with_element_state(id, |state: Option<Rc<Area>>, _| {
                let area = state.unwrap_or_default();
                (area.clone(), area)
            }),
            None => Default::default(),
        };
        // Before the texts are laid out again: they take over what they measured last time if nobody holds it.
        area.frame.take();
        (self.child.request_layout(window, cx), area)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        area: &mut Rc<Area>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let store = store(cx);
        if self.auto && !store.drawing.borrow().is_empty() {
            self.child.prepaint(window, cx);
            return false;
        }
        area.view.set(Some(window.current_view()));
        area.frame.borrow_mut().hitbox = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
        let listed = self.rows.is_some();
        *area.rows.borrow_mut() = self.rows.take();
        *area.scroll.borrow_mut() = self.scroll.take();
        if !listed {
            area.open_row(UnitKey::default(), 0);
        }
        within(&store, Some(area), || self.child.prepaint(window, cx));
        if !listed {
            area.close_row();
        }
        area.settle(&store, window, cx);
        #[cfg(any(test, feature = "test-support"))]
        area.enlist(&store);
        true
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        area: &mut Rc<Area>,
        active: &mut bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !*active {
            return self.child.paint(window, cx);
        }
        let store = store(cx);
        let hovered = {
            let hitbox = area.frame.borrow().hitbox.clone();
            move |window: &Window| hitbox.as_ref().is_some_and(|hitbox| hitbox.is_hovered(window))
        };
        // Listeners hear an event in the reverse order of their registration. This one comes after everything in the area:
        // what a child keeps to itself is no press on text.
        window.on_mouse_event({
            let (area, hovered) = (area.clone(), hovered.clone());
            move |ev: &MouseDownEvent, phase, window, cx| match (phase, ev.button, hovered(window)) {
                (DispatchPhase::Bubble, MouseButton::Left, true) => area.pressed(ev, window, cx),
                (DispatchPhase::Bubble, MouseButton::Right, true) if super::has_selection(window, cx) && area.takes_press(window) == Some(true) => {
                    mlc_ui_theme::control_menu(mlc_ui_theme::Control::Text, ev.position, window, cx);
                }
                // A click anywhere else puts the selection away as well, unless something in front (a menu) keeps it.
                (DispatchPhase::Bubble, MouseButton::Left, false) if super::store(cx).within(&area, window.window_handle().window_id()).is_some() => {
                    super::leave(window, cx);
                }
                _ => {}
            }
        });
        within(&store, Some(area), || self.child.paint(window, cx));
        // And these before everything in it.
        window.on_mouse_event({
            let area = area.clone();
            move |ev: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Right && hovered(window) {
                    area.asked(ev, window, cx);
                }
            }
        });
        window.on_mouse_event({
            let area = area.clone();
            move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    area.dragged(ev, window, cx);
                }
            }
        });
        window.on_mouse_event({
            let area = area.clone();
            move |_: &ScrollEvent, phase, _, _| {
                if phase == DispatchPhase::Capture && area.press.borrow().as_ref().is_some_and(|press| press.moved) {
                    area.follow.set(true);
                }
            }
        });
        window.on_mouse_event({
            let area = area.clone();
            let mut ended = None;
            move |ev: &MouseUpEvent, phase, window, cx| match phase {
                _ if ev.button != MouseButton::Left => {}
                // The press is over even if something keeps the event to itself.
                DispatchPhase::Capture => {
                    ended = area.press.take();
                    area.edge.take();
                }
                DispatchPhase::Bubble => {
                    if let Some(press) = ended.take() {
                        area.released(press, ev, window, cx);
                    }
                }
            }
        });
        if area.press.borrow().as_ref().is_some_and(|press| press.moved) {
            window.set_window_cursor_style(CursorStyle::IBeam);
        }
    }
}

enum Role {
    Unit(UnitKey, usize),
    Ground,
    Solid,
}

/// Tells the area around it about its child, and changes nothing else.
pub struct Around {
    child: AnyElement,
    role: Role,
}

/// Row `ix` of a virtualized list, known as `key`.
pub fn unit(key: UnitKey, ix: usize, child: impl IntoElement) -> Around {
    Around { child: child.into_any_element(), role: Role::Unit(key, ix) }
}

/// Room around texts that belongs to them: a press beside or between them selects from the nearest one.
pub fn ground(child: impl IntoElement) -> Around {
    Around { child: child.into_any_element(), role: Role::Ground }
}

/// A control in front of text or on its [`ground`]: a press on it never selects, and leaves the selection alone.
pub fn solid(child: impl IntoElement) -> Around {
    Around { child: child.into_any_element(), role: Role::Solid }
}

impl Element for Around {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) {
        let Some(area) = store(cx).drawing.borrow().last().cloned() else {
            self.child.prepaint(window, cx);
            return;
        };
        match self.role {
            Role::Unit(key, ix) => {
                area.open_row(key, ix);
                self.child.prepaint(window, cx);
                area.close_row();
            }
            Role::Ground => {
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let ix = {
                    let frame = &mut *area.frame.borrow_mut();
                    let start = frame.texts.len();
                    frame.grounds.push(Ground { hitbox, texts: start..start });
                    frame.grounds.len() - 1
                };
                self.child.prepaint(window, cx);
                let frame = &mut *area.frame.borrow_mut();
                frame.grounds[ix].texts.end = frame.texts.len();
            }
            Role::Solid => {
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                area.frame.borrow_mut().solids.push(hitbox);
                self.child.prepaint(window, cx);
            }
        }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.paint(window, cx);
    }
}

/// `area` (a scroll container), which scrolls along when a selection that began in it is dragged past its edge.
pub fn scroller(id: impl Into<ElementId>, area: ScrollArea) -> Scroller {
    Scroller { id: id.into(), area: Some(area), child: None }
}

/// See [`scroller`].
pub struct Scroller {
    id: ElementId,
    area: Option<ScrollArea>,
    child: Option<AnyElement>,
}

impl Element for Scroller {
    type RequestLayoutState = ScrollHandle;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ScrollHandle) {
        let handle = match id {
            Some(id) => window.with_element_state(id, |state: Option<ScrollHandle>, _| {
                let handle = state.unwrap_or_default();
                (handle.clone(), handle)
            }),
            None => ScrollHandle::new(),
        };
        let area = self.area.take().expect("laid out once");
        let child = self.child.insert(area.track_scroll(&handle).into_any_element());
        (child.request_layout(window, cx), handle)
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, handle: &mut ScrollHandle, window: &mut Window, cx: &mut App) {
        let area = store(cx).drawing.borrow().last().cloned();
        if let Some(area) = &area {
            area.frame.borrow_mut().scrollers.push(handle.clone());
        }
        if let Some(child) = &mut self.child {
            child.prepaint(window, cx);
        }
        if let Some(area) = &area {
            area.frame.borrow_mut().scrollers.pop();
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut ScrollHandle,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = &mut self.child {
            child.paint(window, cx);
        }
    }
}
