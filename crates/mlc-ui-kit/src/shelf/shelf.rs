//! The Shelf view: layout of skills into ledge rows, animation state, keyboard navigation, hit areas and
//! accessibility nodes. Books are in `book`, the card and the install popover in `detail`, colours in `palette`.

use super::book::{BookView, book, glyph_of};
use super::detail;
use super::look::BookLook;
use super::model::{Risk, SkillView};
use super::palette::{self, black, mix, white};
use crate::scroll::{ScrollExt, UniformListScrollExt};
use crate::tooltip::Tooltip;
use gpui::prelude::*;
use gpui::*;
use mlc_ui_theme::{ActiveTheme as _, Appearance, Theme, icons};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const ROW_H: f32 = 172.0;
pub const LEDGE_H: f32 = 12.0;
/// Room under the ledge for its soft contact shadow.
pub const FOOT: f32 = 16.0;
/// Where the books stand: the top edge of the ledge, from the top of a row.
pub const BASELINE: f32 = ROW_H - FOOT - LEDGE_H;
/// Hit area above a resting book, so lifting it never makes the pointer lose it.
const HEAD: f32 = 14.0;
/// Ledge ends are inset from the case so it reads as a bar, not as a divider line.
const LEDGE_INSET: f32 = 8.0;
pub const SLOT_W: f32 = 36.0;
pub const SLOT_H: f32 = 62.0;
pub const PAD: f32 = 16.0;
/// Pixels a hovered book rises per unit of `pull` (1.0 hover or focus, 1.6 selected).
const LIFT: f32 = 5.0;
/// Below this width the case shows a single row that scrolls sideways.
pub const NARROW: f32 = 380.0;

#[derive(Clone, Debug)]
pub enum ShelfEvent {
    Approve(SharedString),
    Deny(SharedString),
    Load(SharedString),
    Override(SharedString),
    Install { kind: usize, source: SharedString },
}

#[derive(Clone, Copy)]
pub struct Placed {
    pub idx: usize,
    pub x: f32,
}

pub struct Layout {
    pub rows: Vec<Vec<Placed>>,
    /// (row, x) of the "+" tile.
    pub slot: (usize, f32),
    pub content_w: f32,
}

/// Put books (each `foot` px wide) on rows of `inner_w`; the "+" tile follows the last book. `narrow`: one row.
pub fn layout(foot: &[f32], inner_w: f32, narrow: bool) -> Layout {
    let mut rows: Vec<Vec<Placed>> = vec![Vec::new()];
    let mut x = PAD;
    let limit = if narrow { f32::INFINITY } else { inner_w };
    for (i, f) in foot.iter().enumerate() {
        if x + f + PAD > limit && !rows.last().unwrap().is_empty() {
            rows.push(Vec::new());
            x = PAD;
        }
        rows.last_mut().unwrap().push(Placed { idx: i, x });
        x += f;
    }
    if x + SLOT_W + PAD > limit && !rows.last().unwrap().is_empty() {
        rows.push(Vec::new());
        x = PAD;
    }
    let slot = (rows.len() - 1, x + 4.0);
    let content_w = if narrow { x + 4.0 + SLOT_W + PAD } else { inner_w };
    Layout { rows, slot, content_w }
}

#[derive(Default)]
pub struct Anim {
    pub pull: Vec<f32>,
    pub enter: Vec<f32>,
    pub born: Vec<Option<Instant>>,
    pub drawer: f32,
}

pub struct Shelf {
    pub skills: Rc<Vec<SkillView>>,
    pub looks: Rc<Vec<BookLook>>,
    /// display position -> skill index (blocked and harmful last)
    pub order: Rc<Vec<usize>>,
    layout_cache: Option<(f32, Rc<Layout>)>,
    pub width: f32,
    pub height: f32,
    pub hovered: Option<usize>,
    /// Keyboard focus in display order; `order.len()` is the "+" tile.
    pub focus: usize,
    pub selected: Option<usize>,
    pub drawer_open: bool,
    pub install_kind: usize,
    pub install_text: SharedString,
    pub install_progress: Option<f32>,
    /// A real text input drawn in the popover (the app gives its `TextInput`); `None` draws a static field.
    pub install_field: Option<AnyView>,
    pub reduced_motion: bool,
    pub anim: Rc<RefCell<Anim>>,
    pub focus_handle: FocusHandle,
    /// The rows of the wide layout.
    pub scroll: UniformListScrollHandle,
    /// The single row of the narrow layout.
    strip: ScrollHandle,
    /// Size of the area the shelf is given, written every frame by a canvas (the next frame lays out to it).
    measured: Rc<Cell<(f32, f32)>>,
    last_tick: Instant,
}

impl EventEmitter<ShelfEvent> for Shelf {}

impl Shelf {
    /// `_dark` is kept for source compatibility; the shelf reads the active theme every frame.
    pub fn new(cx: &mut Context<Self>, skills: Vec<SkillView>, _dark: bool) -> Self {
        let mut s = Shelf {
            skills: Rc::new(Vec::new()),
            looks: Rc::new(Vec::new()),
            order: Rc::new(Vec::new()),
            layout_cache: None,
            width: 720.0,
            height: 560.0,
            hovered: None,
            focus: 0,
            selected: None,
            drawer_open: false,
            install_kind: 0,
            install_text: "".into(),
            install_progress: None,
            install_field: None,
            reduced_motion: false,
            anim: Rc::new(RefCell::new(Anim::default())),
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            strip: ScrollHandle::new(),
            measured: Rc::new(Cell::new((0.0, 0.0))),
            last_tick: Instant::now(),
        };
        s.set_skills(skills, false);
        s
    }

    /// Replace the skills. `animate_new`: books that were not there before slide in with a small bounce.
    pub fn set_skills(&mut self, skills: Vec<SkillView>, animate_new: bool) {
        let old: Vec<_> = self.skills.iter().map(|s| s.id.clone()).collect();
        self.looks = Rc::new(skills.iter().map(BookLook::new).collect());
        self.layout_cache = None;
        let n = skills.len();
        let mut a = self.anim.borrow_mut();
        a.pull = vec![0.0; n];
        a.enter = vec![1.0; n];
        a.born = vec![None; n];
        if animate_new {
            for (i, s) in skills.iter().enumerate() {
                if !old.contains(&s.id) {
                    a.enter[i] = 0.0;
                    a.born[i] = Some(Instant::now());
                }
            }
        }
        drop(a);
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| skills[i].sorts_last());
        self.skills = Rc::new(skills);
        self.order = Rc::new(order);
        self.focus = self.focus.min(n);
    }

    pub fn narrow(&self) -> bool {
        self.width < NARROW
    }

    /// Cached per (width, skills): recomputed only when one of them changes, not per frame.
    pub fn layout(&mut self) -> Rc<Layout> {
        if let Some((w, l)) = &self.layout_cache
            && *w == self.width
        {
            return l.clone();
        }
        let foot: Vec<f32> = self.order.iter().map(|&i| self.looks[i].footprint()).collect();
        let l = Rc::new(layout(&foot, self.width, self.narrow()));
        self.layout_cache = Some((self.width, l.clone()));
        l
    }

    pub fn select(&mut self, idx: Option<usize>, cx: &mut Context<Self>) {
        self.selected = idx;
        if let Some(i) = idx {
            self.focus = self.order.iter().position(|&o| o == i).unwrap_or(0);
        }
        cx.notify();
    }

    /// Advance animations to `now` (called at the start of every render). Requests another frame only while
    /// something is still moving; nothing runs when the shelf is at rest.
    pub fn tick(&mut self, window: &mut Window) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).min(Duration::from_millis(50)).as_secs_f32();
        self.last_tick = now;
        let mut moving = false;
        let mut a = self.anim.borrow_mut();
        for pos in 0..self.order.len() {
            let i = self.order[pos];
            let target = if self.selected == Some(i) {
                1.6
            } else if self.hovered == Some(i) || (self.focus == pos && self.focus_handle.is_focused(window)) {
                1.0
            } else {
                0.0
            };
            if self.reduced_motion {
                a.pull[i] = target;
            } else {
                let d = target - a.pull[i];
                if d.abs() > 0.004 {
                    a.pull[i] += d * (1.0 - (-dt * 16.0).exp());
                    moving = true;
                } else {
                    a.pull[i] = target;
                }
            }
            if let Some(born) = a.born[i] {
                let t = now.duration_since(born).as_secs_f32() / 0.7;
                if self.reduced_motion || t >= 1.0 {
                    a.enter[i] = 1.0;
                    a.born[i] = None;
                } else {
                    // damped spring: a small overshoot, then rest
                    a.enter[i] = 1.0 - (-7.0 * t).exp() * (9.0 * t).cos();
                    moving = true;
                }
            }
        }
        let target = if self.drawer_open { 1.0 } else { 0.0 };
        let d = target - a.drawer;
        if self.reduced_motion {
            a.drawer = target;
        } else if d.abs() > 0.004 {
            a.drawer += d * (1.0 - (-dt * 14.0).exp());
            moving = true;
        } else {
            a.drawer = target;
        }
        drop(a);
        if moving {
            window.request_animation_frame();
        }
    }

    /// Jump every animation to its end (tests, reduced motion, screenshots).
    pub fn settle(&mut self) {
        let mut a = self.anim.borrow_mut();
        for pos in 0..self.order.len() {
            let i = self.order[pos];
            a.pull[i] = if self.selected == Some(i) { 1.6 } else if self.hovered == Some(i) { 1.0 } else { 0.0 };
            a.enter[i] = 1.0;
            a.born[i] = None;
        }
        a.drawer = if self.drawer_open { 1.0 } else { 0.0 };
    }

    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        // While the popover's real input is up, its keys (space, enter, arrows) are the input's.
        if self.drawer_open && self.install_field.is_some() && ev.keystroke.key != "escape" {
            return;
        }
        let n = self.order.len();
        let lay = self.layout();
        // display position -> (row, column)
        let pos_of = |p: usize| -> (usize, usize) {
            if p == n {
                return (lay.slot.0, lay.rows[lay.slot.0].len());
            }
            for (r, row) in lay.rows.iter().enumerate() {
                if let Some(c) = row.iter().position(|pl| pl.idx == p) {
                    return (r, c);
                }
            }
            (0, 0)
        };
        let at = |r: usize, c: usize| -> usize {
            let row = &lay.rows[r];
            if c < row.len() { row[c].idx } else if r == lay.slot.0 { n } else { row.last().map(|p| p.idx).unwrap_or(0) }
        };
        match ev.keystroke.key.as_str() {
            "right" => self.focus = (self.focus + 1).min(n),
            "left" => self.focus = self.focus.saturating_sub(1),
            "home" => self.focus = 0,
            "end" => self.focus = n,
            "down" | "up" => {
                let (r, c) = pos_of(self.focus);
                let nr = if ev.keystroke.key == "down" { (r + 1).min(lay.rows.len() - 1) } else { r.saturating_sub(1) };
                self.focus = at(nr, c);
            }
            "enter" | "space" => {
                if self.focus == n {
                    self.drawer_open = !self.drawer_open;
                } else {
                    self.selected = Some(self.order[self.focus]);
                }
            }
            "escape" => {
                if self.selected.is_some() {
                    self.selected = None;
                } else {
                    self.drawer_open = false;
                }
            }
            _ => return,
        }
        // keep the focused row (or, in the narrow strip, the focused book) in view
        if self.narrow() {
            self.reveal_in_strip(&lay);
        } else {
            self.scroll.scroll_to_item(pos_of(self.focus).0, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Moves the narrow strip as little as it takes to show the focused book, or the "+" tile, with some shelf around it.
    fn reveal_in_strip(&self, lay: &Layout) {
        let (x, w) = match lay.rows[0].iter().find(|p| p.idx == self.focus) {
            Some(p) => (p.x, self.looks[self.order[p.idx]].w),
            None => (lay.slot.1, SLOT_W),
        };
        let from = -f32::from(self.strip.offset().x);
        let to = from.max(x + w + PAD - self.width).min(x - PAD).max(0.);
        self.strip.set_offset(point(px(-to), px(0.)));
    }
}

/// The ledge: a slim raised bar with a light top edge and a soft contact shadow underneath.
fn ledge(t: &Theme, w: f32) -> Div {
    let c = &t.colors;
    let dark = t.appearance == Appearance::Dark;
    div()
        .absolute()
        .left(px(LEDGE_INSET))
        .top(px(BASELINE))
        .w(px((w - 2.0 * LEDGE_INSET).max(0.0)))
        .h(px(LEDGE_H))
        .rounded(t.radius(px(5.)))
        .border_1()
        .border_color(c.border_strong)
        .bg(if dark {
            linear_gradient(180., linear_color_stop(mix(c.elevated, white(1.), 0.10), 0.), linear_color_stop(mix(c.elevated, c.surface, 0.5), 1.))
        } else {
            linear_gradient(180., linear_color_stop(c.surface, 0.), linear_color_stop(mix(c.surface, c.border_strong, 0.7), 1.))
        })
        .shadow(vec![
            BoxShadow::new(px(0.), px(1.), black(if dark { 0.45 } else { 0.10 })),
            BoxShadow::new(px(0.), px(7.), black(if dark { 0.40 } else { 0.20 })).blur_radius(px(9.)).spread_radius(px(-2.)),
        ])
        // the light catching the top edge
        .child(div().absolute().top_0().left(px(5.)).right(px(5.)).h(px(1.)).bg(white(if dark { 0.14 } else { 0.9 })))
}

impl Render for Shelf {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reduced_motion = self.reduced_motion || cx.try_global::<mlc_ui_theme::ReduceEffects>().is_some_and(|r| r.0);
        self.tick(window);
        let t = cx.theme().clone();
        // Fill the area we are given (measured by the canvas below on the previous frame).
        let (mw, mh) = self.measured.get();
        if mw > 1.0 && mh > 1.0 && ((mw - self.width).abs() > 0.5 || (mh - self.height).abs() > 0.5) {
            self.width = mw;
            self.height = mh;
            self.layout_cache = None;
        }
        let lay = self.layout();
        let content_w = lay.content_w;
        let narrow = self.narrow();
        let w = self.width;
        let n = self.order.len();
        let avail_rows = (((self.height - 2.0) / ROW_H).floor() as usize).max(1);
        // A case shows at least two ledges (when the area allows) so an almost empty shelf still reads as a shelf.
        let rows_total = if narrow { 1 } else { lay.rows.len().max(avail_rows.min(2)) };
        let case_h = (rows_total as f32 * ROW_H + 2.0).min(self.height);
        let focused = self.focus_handle.is_focused(window);
        let c = t.colors.clone();
        let t2 = t.clone();
        let make_row = move |this: &Self, r: usize, cx: &mut Context<Self>| -> AnyElement {
            let t = &t2;
            let placed: &[Placed] = lay.rows.get(r).map(|v| v.as_slice()).unwrap_or(&[]);
            let slot_x = (lay.slot.0 == r).then_some(lay.slot.1);
            let row_w = if narrow { lay.content_w } else { w };
            let anim = this.anim.borrow();
            let mut el = div().relative().w(px(row_w)).h(px(ROW_H)).flex_none().child(ledge(t, row_w));
            for pl in placed.iter().copied() {
                let i = this.order[pl.idx];
                let look = &this.looks[i];
                let sk = &this.skills[i];
                let lift = anim.pull[i] * LIFT;
                let dx = (1.0 - anim.enter[i]) * -60.0;
                let is_focus = focused && this.focus == pl.idx;
                let view = BookView {
                    look,
                    colors: palette::colors(t, palette::tone_of(sk, super::look::hash_str(&sk.name))),
                    glyph: glyph_of(sk),
                    ribbon: (sk.risk == Risk::Caution).then_some(t.colors.warning),
                    lift,
                    focus_ring: is_focus.then_some(t.colors.accent),
                    top_radius: t.radius(px(7.)),
                };
                let tip = format!("{} · {}", sk.name, sk.state.label());
                el = el.child(
                    div()
                        .id(("skill", i))
                        .absolute()
                        .left(px(pl.x + dx))
                        .top(px(BASELINE - look.h - HEAD))
                        .w(px(look.w))
                        .h(px(look.h + HEAD))
                        .cursor_pointer()
                        .role(Role::ListItem)
                        .aria_label(SharedString::from(sk.aria()))
                        .aria_position_in_set(pl.idx + 1)
                        .aria_size_of_set(n)
                        .tooltip(Tooltip::text(tip))
                        .on_hover(cx.listener(move |s, h: &bool, _, cx| {
                            s.hovered = h.then_some(i);
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |s, _, _, cx| s.select(Some(i), cx)))
                        .child(book(view).left_0().top(px(HEAD - lift))),
                );
            }
            if let Some(sx) = slot_x {
                let hot = this.hovered == Some(usize::MAX);
                let open = this.drawer_open;
                let ring = focused && this.focus == n;
                let c = &t.colors;
                el = el.child(
                    div()
                        .id("install-slot")
                        .absolute()
                        .left(px(sx))
                        .top(px(BASELINE - SLOT_H - HEAD))
                        .w(px(SLOT_W))
                        .h(px(SLOT_H + HEAD))
                        .cursor_pointer()
                        .role(Role::Button)
                        .aria_label("Add a skill")
                        .tooltip(Tooltip::text("Add a skill"))
                        .on_hover(cx.listener(|s, h: &bool, _, cx| {
                            s.hovered = h.then_some(usize::MAX);
                            cx.notify();
                        }))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.drawer_open = !s.drawer_open;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(HEAD - if hot { 2.0 } else { 0.0 }))
                                .w(px(SLOT_W))
                                .h(px(SLOT_H))
                                .rounded_tl(t.radius(px(7.)))
                                .rounded_tr(t.radius(px(7.)))
                                .rounded_bl(px(2.))
                                .rounded_br(px(2.))
                                .border_1()
                                .border_color(if hot || open || ring { c.accent } else { c.border_strong })
                                .bg(if hot || open { c.accent_subtle } else { c.background.opacity(0.0) })
                                .when(ring, |d| d.shadow(vec![BoxShadow::new(px(0.), px(0.), c.accent).spread_radius(px(2.))]))
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_family(icons::FONT)
                                .text_size(px(18.))
                                .text_color(if hot || open { c.accent } else { c.text_muted })
                                .child(icons::PLUS),
                        ),
                );
                if n == 0 && r == 0 {
                    el = el.child(
                        div()
                            .absolute()
                            .left(px(sx + SLOT_W + 16.))
                            .top(px(BASELINE - 46.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).text_color(c.text_muted).child("No skills on this shelf yet"))
                            .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child("Add one with the + tile")),
                    );
                }
            }
            el.into_any_element()
        };

        let body: AnyElement = if narrow {
            // The row is as wide as its books. (A flex row left at `auto` width would stretch to the strip and the
            // books would overflow it unseen by the scroller, which then has nothing to scroll.)
            let rows = div().flex().flex_row().flex_none().w(px(content_w)).child(make_row(self, 0, cx));
            // A single row that scrolls sideways: a strip, so a vertical wheel pans it too and passes on at its ends.
            div().w(px(w)).h(px(ROW_H)).scroll_x("shelf-scroll").wheel_pans().track_scroll(&self.strip).child(rows).into_any_element()
        } else {
            uniform_list(
                "shelf-rows",
                rows_total,
                cx.processor(move |this, range: std::ops::Range<usize>, _w, cx| range.map(|r| make_row(this, r, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.scroll)
            .w(px(w))
            .h(px(case_h - 2.0))
            .into_any_element()
        };

        let dark = t.appearance == Appearance::Dark;
        let root = div()
            .id("skills-shelf")
            .key_context("SkillShelf")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|s, ev: &KeyDownEvent, _, cx| s.on_key(ev, cx)))
            .role(Role::List)
            .aria_label("Skills shelf")
            .relative()
            .w(px(w))
            .h(px(case_h))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(c.border)
            // the faint inset back panel
            .bg(mix(c.background, black(1.0), if dark { 0.06 } else { 0.0 }))
            .shadow(vec![BoxShadow::new(px(0.), px(2.), black(if dark { 0.35 } else { 0.06 })).blur_radius(px(14.)).inset()])
            .child(body);
        let card = self.selected.map(|sel| detail::card_overlay(self, sel, &t, cx).into_any_element());
        let popover = (self.anim.borrow().drawer > 0.01).then(|| detail::install_popover(self, &t, cx).into_any_element());
        let cell = self.measured.clone();
        let view_id = cx.entity_id();
        div()
            .relative()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(
                canvas(
                    move |b, _, cx| {
                        let now = (f32::from(b.size.width), f32::from(b.size.height));
                        if (cell.get().0 - now.0).abs() > 0.5 || (cell.get().1 - now.1).abs() > 0.5 {
                            cell.set(now);
                            // `Window::refresh` is a no-op while drawing: notify the view, the next frame lays out to it.
                            cx.notify(view_id);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(root)
            .children(card)
            .children(popover)
    }
}

#[cfg(test)]
mod tests {
    // explicit imports: `gpui::*` would bring gpui's `test` attribute and shadow the standard one
    use super::{PAD, SLOT_W, layout};
    use crate::shelf::look::GAP;

    #[test]
    fn rows_wrap_and_the_slot_comes_last() {
        let foot = vec![40.0; 30];
        let l = layout(&foot, 400.0, false);
        assert!(l.rows.len() > 1);
        for row in &l.rows {
            for p in row {
                assert!(p.x + 40.0 <= 400.0 - PAD + 0.01, "no book leaves the row: {}", p.x);
            }
        }
        let last = l.rows.last().unwrap();
        assert_eq!(l.slot.0, l.rows.len() - 1);
        assert!(l.slot.1 > last.last().map_or(0.0, |p| p.x), "the + tile follows the last book");
        assert!(l.slot.1 + SLOT_W + PAD <= 400.0 + 0.01);
        let placed: usize = l.rows.iter().map(Vec::len).sum();
        assert_eq!(placed, 30);
    }

    #[test]
    fn narrow_never_wraps_and_is_as_wide_as_its_books() {
        let foot = vec![40.0; 200];
        let l = layout(&foot, 300.0, true);
        assert_eq!(l.rows.len(), 1);
        assert!((l.content_w - (PAD + 200.0 * 40.0 + 4.0 + SLOT_W + PAD)).abs() < 0.01);
        assert_eq!(layout(&[], 300.0, false).slot, (0, PAD + 4.0), "an empty shelf has only the + tile");
    }

    #[test]
    fn two_hundred_books_make_stable_rows() {
        let foot = vec![GAP + 33.0; 200];
        let a = layout(&foot, 760.0, false);
        let b = layout(&foot, 760.0, false);
        assert_eq!(a.rows.len(), b.rows.len());
        assert!(a.rows[..a.rows.len() - 1].iter().all(|r| r.len() >= 15), "about 18 books fit in 760 px");
    }
}

/// The shelf lives in a panel that scrolls (the dock, a settings page): its rows, its sideways strip and its card are
/// scroll containers inside it. One wheel event moves one of them, and never what is behind the dimmed card.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, Entity, Modifiers, ScrollHandle, TestAppContext, VisualTestContext, Window, div, point, prelude::*, px, size};

    use super::Shelf;
    use crate::ScrollExt;
    use crate::shelf::detail::{CARD_BODY_SELECTOR, CARD_CONTENT_SELECTOR};
    use crate::shelf::model::{Finding, Risk, SkillState, SkillView};
    use crate::test_scene::{a11y_on, a11y_pos, a11y_rect, open, pause, scrolled, wheel, y};

    fn skill(i: usize, findings: usize) -> SkillView {
        SkillView {
            id: format!("skill-{i}").into(),
            name: format!("skill-{i}").into(),
            description: "does a thing".into(),
            state: SkillState::Scanned,
            risk: Risk::Harmless,
            source: "acme/x".into(),
            commands: vec![format!("/skill-{i}:run").into()],
            findings: (0..findings)
                .map(|n| Finding { severity: Risk::Harmless, text: format!("finding {n}: a sentence long enough to wrap inside the card").into() })
                .collect(),
        }
    }

    fn new_shelf(cx: &mut TestAppContext, books: usize, findings: usize) -> Entity<Shelf> {
        cx.new(|cx| {
            let mut shelf = Shelf::new(cx, (0..books).map(|i| skill(i, findings)).collect(), true);
            shelf.reduced_motion = true;
            shelf
        })
    }

    /// A 700 px page: 50 px of spacer, the shelf in a `w` x `h` box (y 50..), a long spacer.
    fn page(shelf: &Entity<Shelf>, page: &ScrollHandle, w: f32, h: f32) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<> {
        let (shelf, page) = (shelf.clone(), page.clone());
        move |_, _| {
            div()
                .size(px(700.))
                .scroll_y("page")
                .track_scroll(&page)
                .child(div().h(px(50.)))
                .child(div().w(px(w)).h(px(h)).child(shelf.clone()))
                .child(div().h(px(900.)))
                .into_any_element()
        }
    }

    /// The shelf lays out to the area it measured on the previous frame: draw a few.
    fn settle(cx: &mut VisualTestContext) {
        cx.simulate_resize(size(px(700.), px(700.)));
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
        }
        cx.run_until_parked();
    }

    fn rows_y(shelf: &Entity<Shelf>, cx: &mut VisualTestContext) -> f32 {
        shelf.read_with(cx, |s, _| f32::from(s.scroll.0.borrow().base_handle.offset().y))
    }

    #[gpui::test]
    fn the_rows_of_a_wide_shelf_scroll_alone_and_hand_the_wheel_over_at_their_end(cx: &mut TestAppContext) {
        let (shelf, pg) = (new_shelf(cx, 21, 0), ScrollHandle::new());
        let (_, cx) = open(cx, page(&shelf, &pg, 560., 220.));
        settle(cx);
        assert!(!shelf.read_with(cx, |s, _| s.narrow()));

        cx.simulate_event(wheel(280., 200., -40.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (-40., 0.), "the rows scroll and the page does not");
        cx.simulate_event(wheel(280., 200., -9000.));
        let end = rows_y(&shelf, cx);
        assert!(end < -100., "the rows are at their end ({end})");
        cx.simulate_event(wheel(280., 200., -30.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (end, 0.), "the end holds the rest of the gesture");
        pause(cx);
        cx.simulate_event(wheel(280., 200., -30.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (end, -30.), "a new flick at the end scrolls the page");
    }

    #[gpui::test]
    fn a_narrow_shelf_is_a_strip_a_vertical_wheel_pans_and_the_page_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
        let (shelf, pg) = (new_shelf(cx, 21, 0), ScrollHandle::new());
        let first = skill(0, 0).aria();
        let (_, cx) = open(cx, page(&shelf, &pg, 320., 174.));
        settle(cx);
        assert!(shelf.read_with(cx, |s, _| s.narrow()), "320 px is a narrow shelf");
        let (x0, _) = a11y_pos(cx, &first).expect("the first book is drawn");

        // A strip: the vertical wheel pans it (and not the page).
        cx.simulate_event(wheel(150., 120., -30.));
        assert_eq!((a11y_pos(cx, &first).map(|p| p.0), y(&pg)), (Some(x0 - 30.), 0.), "the strip pans, the page does not");
        pause(cx);
        cx.simulate_event(wheel(150., 120., -90000.));
        let end = a11y_pos(cx, &first).map(|p| p.0);
        assert!(end.is_some_and(|x| x < x0 - 500.), "the strip is panned to its end ({end:?})");
        cx.simulate_event(wheel(150., 120., -30.));
        assert_eq!((a11y_pos(cx, &first).map(|p| p.0), y(&pg)), (end, 0.), "the end holds the rest of the gesture");
        pause(cx);
        cx.simulate_event(wheel(150., 120., -30.));
        assert_eq!((a11y_pos(cx, &first).map(|p| p.0), y(&pg)), (end, -30.), "at its end the strip passes the wheel to the page");
    }

    /// The arrow keys walk along the strip, and what they focus is on screen: the book or the "+" tile at the end.
    #[gpui::test]
    fn the_keyboard_brings_the_focused_book_of_a_narrow_shelf_into_view(cx: &mut TestAppContext) {
        let (shelf, pg) = (new_shelf(cx, 21, 0), ScrollHandle::new());
        let books: Vec<String> = (0..21).map(|i| skill(i, 0).aria()).collect();
        let (_, cx) = open(cx, page(&shelf, &pg, 320., 174.));
        settle(cx);
        cx.update(|window, cx| {
            let focus = shelf.read(cx).focus_handle.clone();
            window.focus(&focus, cx);
        });
        let shown = |cx: &mut VisualTestContext, label: &str| {
            let (left, _, right, _) = a11y_rect(cx, None, label).unwrap_or_else(|| panic!("{label} is not drawn"));
            assert!(left >= 0. && right <= 320., "{label} is focused but not in view: x {left}..{right}");
        };
        a11y_on(cx);
        for (step, book) in books.iter().enumerate() {
            shown(cx, book);
            assert_eq!(shelf.read_with(cx, |s, _| s.focus), step);
            cx.simulate_keystrokes("right");
        }
        shown(cx, "Add a skill");
        cx.simulate_keystrokes("home");
        shown(cx, &books[0]);
        cx.simulate_keystrokes("end");
        shown(cx, "Add a skill");
        assert_eq!(y(&pg), 0., "the page around the shelf stays");
    }

    /// Opens the card of book 0 and lets the shelf draw it.
    fn open_card(shelf: &Entity<Shelf>, cx: &mut VisualTestContext) {
        shelf.update(cx, |s, cx| s.select(Some(0), cx));
        settle(cx);
    }

    #[gpui::test]
    fn the_dimmed_shelf_behind_a_card_does_not_scroll_and_a_click_on_it_still_closes_the_card(cx: &mut TestAppContext) {
        let (shelf, pg) = (new_shelf(cx, 21, 0), ScrollHandle::new());
        let (_, cx) = open(cx, page(&shelf, &pg, 560., 300.));
        settle(cx);
        open_card(&shelf, cx);
        assert_eq!(shelf.read_with(cx, |s, _| s.selected), Some(0), "the card is open");
        // (20, 200) is on the scrim, left of the 440 px card.
        cx.simulate_event(wheel(20., 200., -40.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (0., 0.), "the scrim blocks the rows and the page behind it");
        cx.simulate_event(wheel(20., 200., -9000.));
        pause(cx);
        cx.simulate_event(wheel(20., 200., -40.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (0., 0.), "and so it does with every event of a flick");
        // Hover and click on the scrim itself still work.
        cx.simulate_mouse_move(point(px(20.), px(200.)), None, Modifiers::none());
        cx.simulate_click(point(px(20.), px(200.)), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(shelf.read_with(cx, |s, _| s.selected), None, "a click on the scrim closes the card");
        // With the card closed the rows behind take the wheel again.
        pause(cx);
        cx.simulate_event(wheel(20., 200., -40.));
        assert_eq!((rows_y(&shelf, cx), y(&pg)), (-40., 0.));
    }

    #[gpui::test]
    fn the_body_of_a_tall_card_scrolls_alone_and_nothing_behind_the_card_moves(cx: &mut TestAppContext) {
        let (shelf, pg) = (new_shelf(cx, 21, 40), ScrollHandle::new());
        let (_, cx) = open(cx, page(&shelf, &pg, 560., 300.));
        settle(cx);
        open_card(&shelf, cx);
        let offset = |cx: &mut VisualTestContext| scrolled(cx, CARD_BODY_SELECTOR, CARD_CONTENT_SELECTOR).1;
        let body = cx.debug_bounds(CARD_BODY_SELECTOR).expect("the card body is drawn");
        let over = (f32::from(body.origin.x + body.size.width / 2.), f32::from(body.origin.y + body.size.height / 2.));
        let range = f32::from(cx.debug_bounds(CARD_CONTENT_SELECTOR).unwrap().size.height - body.size.height);
        assert!(range > 200., "forty findings overflow the card ({range})");

        cx.simulate_event(wheel(over.0, over.1, -40.));
        assert_eq!((offset(cx), rows_y(&shelf, cx), y(&pg)), (-40., 0., 0.), "the card body scrolls alone");
        cx.simulate_event(wheel(over.0, over.1, -90000.));
        assert_eq!(offset(cx), -range);
        pause(cx);
        cx.simulate_event(wheel(over.0, over.1, -40.));
        assert_eq!((offset(cx), rows_y(&shelf, cx), y(&pg)), (-range, 0., 0.), "at its end nothing behind the card scrolls");
    }
}
