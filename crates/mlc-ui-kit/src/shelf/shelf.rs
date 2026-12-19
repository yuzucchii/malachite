//! The Shelf view: layout of skills into shelf rows, animation state, keyboard navigation, hit areas and
//! accessibility nodes. Drawing is delegated to `case` and `book`; the cards are in `detail`.

use super::book::{BookAnim, Lighting, paint_book};
use super::case::{self, BASELINE, CORNICE_H, PLINTH_H, POST, ROW_H};
use super::detail;
use super::look::{BookLook, HAND_FONT};
use super::model::SkillView;
use super::texture::Textures;
use gpui::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const GAP: f32 = 0.8;
pub const SLOT_W: f32 = 58.0;
pub const SLOT_H: f32 = 64.0;
pub const PAD: f32 = 9.0;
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
    /// (row, x) of the install box.
    pub slot: (usize, f32),
    pub content_w: f32,
}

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
        x += f + GAP;
    }
    if x + SLOT_W + PAD + 6.0 > limit && !rows.last().unwrap().is_empty() {
        rows.push(Vec::new());
        x = PAD;
    }
    let slot = (rows.len() - 1, x + 6.0);
    let content_w = if narrow { x + SLOT_W + PAD + 12.0 + 2.0 * POST } else { inner_w + 2.0 * POST };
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
    pub light: Lighting,
    pub width: f32,
    pub height: f32,
    pub hovered: Option<usize>,
    /// Keyboard focus in display order; `order.len()` is the install box.
    pub focus: usize,
    pub selected: Option<usize>,
    pub drawer_open: bool,
    pub install_kind: usize,
    pub install_text: SharedString,
    pub install_progress: Option<f32>,
    /// A real text input drawn in the drawer's field (the app gives its `TextInput`); `None` draws the static field.
    pub install_field: Option<AnyView>,
    pub reduced_motion: bool,
    pub anim: Rc<RefCell<Anim>>,
    pub focus_handle: FocusHandle,
    pub scroll: UniformListScrollHandle,
    pub tex: &'static Textures,
    /// Size of the area the shelf is given, written every frame by a canvas (the next frame lays out to it).
    measured: Rc<Cell<(f32, f32)>>,
    last_tick: Instant,
}

impl EventEmitter<ShelfEvent> for Shelf {}

impl Shelf {
    pub fn new(cx: &mut Context<Self>, skills: Vec<SkillView>, dark: bool) -> Self {
        let mut s = Shelf {
            skills: Rc::new(Vec::new()),
            looks: Rc::new(Vec::new()),
            order: Rc::new(Vec::new()),
            layout_cache: None,
            light: Lighting { dark, accent: hsla(0.40, 0.6, 0.5, 1.0) },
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
            tex: Textures::get(),
            measured: Rc::new(Cell::new((0.0, 0.0))),
            last_tick: Instant::now(),
        };
        s.set_skills(skills, false);
        s
    }

    /// Replace the skills. `animate_new`: books that were not there before slide in with a bounce.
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
    }

    pub fn inner_w(&self) -> f32 {
        self.width - 2.0 * POST
    }
    pub fn narrow(&self) -> bool {
        self.width < NARROW
    }

    /// Cached per (width, skills): recomputed only when one of them changes, not per frame.
    pub fn layout(&mut self) -> Rc<Layout> {
        if let Some((w, l)) = &self.layout_cache {
            if *w == self.width {
                return l.clone();
            }
        }
        let foot: Vec<f32> = self.order.iter().map(|&i| self.looks[i].footprint(&self.skills[i])).collect();
        let l = Rc::new(layout(&foot, self.inner_w(), self.narrow()));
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
                let t = now.duration_since(born).as_secs_f32() / 0.85;
                if self.reduced_motion || t >= 1.0 {
                    a.enter[i] = 1.0;
                    a.born[i] = None;
                } else {
                    // damped spring: overshoots, settles
                    a.enter[i] = 1.0 - (-7.0 * t).exp() * (11.0 * t).cos();
                    moving = true;
                }
            }
        }
        let dt_target = if self.drawer_open { 1.0 } else { 0.0 };
        let d = dt_target - a.drawer;
        if self.reduced_motion {
            a.drawer = dt_target;
        } else if d.abs() > 0.004 {
            a.drawer += d * (1.0 - (-dt * 12.0).exp());
            moving = true;
        } else {
            a.drawer = dt_target;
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
        // While the drawer's real input is up, its keys (space, enter, arrows) are the input's.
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
        // keep the focused row in view
        let (r, _) = pos_of(self.focus);
        if !self.narrow() {
            self.scroll.scroll_to_item(r, ScrollStrategy::Nearest);
        }
        cx.notify();
    }
}

fn paint_row(win: &mut Window, cx: &App, st: &RowPaint, b: Bounds<Pixels>) {
    let light = st.light;
    case::paint_row_bg(win, cx, st.tex, light, b, st.row);
    let mask = win.content_mask().bounds;
    let base_y = b.origin.y + px(BASELINE);
    let anim = st.anim.borrow();
    for pass in 0..2u8 {
        for pl in st.lay.rows.get(st.row).map(|v| v.as_slice()).unwrap_or(&[]) {
            let i = st.order[pl.idx];
            let look = &st.looks[i];
            let sk = &st.skills[i];
            let x = b.origin.x + px(pl.x);
            // virtualise: skip books outside what is visible
            if x > mask.right() + px(80.0) || x + px(look.footprint(sk) + 80.0) < mask.left() {
                continue;
            }
            let a = BookAnim { pull: anim.pull[i], enter: anim.enter[i], focused: st.focus == Some(pl.idx) };
            paint_book(win, cx, st.tex, light, look, sk, a, point(x, base_y), pass);
        }
    }
    // plank label for hovered or focused book
    if let Some(pos) = st.label_for {
        if let Some(pl) = st.lay.rows.get(st.row).and_then(|r| r.iter().find(|p| p.idx == pos)) {
            let i = st.order[pos];
            let look = &st.looks[i];
            let sk = &st.skills[i];
            let ring = (st.focus == Some(pos)).then_some(st.accent);
            case::paint_plank_label(win, cx, f32::from(b.origin.x + px(pl.x + look.footprint(sk) * 0.5)), f32::from(b.origin.y + b.size.height), &look.plate_label.key, &look.plate_label.data, ring);
        }
    }
    if let Some(sx) = st.slot_x {
        let base = point(b.origin.x + px(sx), base_y);
        case::paint_install_slot(win, cx, st.tex, light, base, anim.drawer, st.slot_hover, st.focus == Some(usize::MAX), st.accent);
    }
    if st.empty && st.row == 0 {
        detail::paint_empty_note(win, cx, point(b.origin.x + px(st.slot_x.unwrap_or(PAD) + SLOT_W + 22.0), base_y));
    }
    case::paint_row_light(win, cx, light, b, st.row == 0, st.last);
}

pub struct RowPaint {
    pub row: usize,
    pub last: bool,
    pub light: Lighting,
    pub tex: &'static Textures,
    pub lay: Rc<Layout>,
    pub order: Rc<Vec<usize>>,
    pub looks: Rc<Vec<BookLook>>,
    pub skills: Rc<Vec<SkillView>>,
    pub anim: Rc<RefCell<Anim>>,
    pub focus: Option<usize>,
    pub label_for: Option<usize>,
    pub slot_x: Option<f32>,
    pub slot_hover: bool,
    pub empty: bool,
    pub accent: Hsla,
}

impl Render for Shelf {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reduced_motion = self.reduced_motion || cx.try_global::<mlc_ui_theme::ReduceEffects>().is_some_and(|r| r.0);
        self.tick(window);
        let t = cx.global::<mlc_ui_theme::Theme>().clone();
        self.light.dark = t.appearance == mlc_ui_theme::Appearance::Dark;
        // Fill the area we are given (measured by the canvas below on the previous frame).
        let (mw, mh) = self.measured.get();
        if mw > 1.0 && mh > 1.0 && ((mw - self.width).abs() > 0.5 || (mh - self.height).abs() > 0.5) {
            self.width = mw;
            self.height = mh;
            self.layout_cache = None;
        }
        self.light.accent = t.colors.accent;
        let lay = self.layout();
        let narrow = self.narrow();
        let w = self.width;
        let rows_needed = lay.rows.len();
        let avail_rows = (((self.height - CORNICE_H - PLINTH_H) / ROW_H).floor() as usize).max(1);
        let rows_total = if narrow { 1 } else { rows_needed.max(avail_rows.min(4)) };
        let order = self.order.clone();
        let looks = self.looks.clone();
        
        let skills = self.skills.clone();
        let focused = self.focus_handle.is_focused(window);
        let n = self.order.len();
        let accent = t.colors.accent;
        let make_row = move |this: &Self, r: usize, cx: &mut Context<Self>| -> AnyElement {
            let placed: &[Placed] = lay.rows.get(r).map(|v| v.as_slice()).unwrap_or(&[]);
            let slot_x = (lay.slot.0 == r).then_some(lay.slot.1);
            let focus_pos = focused.then_some(this.focus);
            let label_for = placed.iter().map(|p| p.idx).find(|&pos| this.hovered == Some(this.order[pos]) || focus_pos == Some(pos));
            let rp = RowPaint {
                row: r,
                last: r + 1 == rows_total,
                light: this.light,
                tex: this.tex,
                lay: lay.clone(),
                order: order.clone(),
                looks: looks.clone(),
                skills: skills.clone(),
                anim: this.anim.clone(),
                focus: focus_pos.map(|f| if f == n { usize::MAX } else { f }),
                label_for,
                slot_x,
                slot_hover: this.hovered == Some(usize::MAX),
                empty: n == 0,
                accent,
            };
            let row_w = if narrow { lay.content_w } else { w };
            let mut el = div().relative().w(px(row_w)).h(px(ROW_H)).flex_none().child(
                canvas(|_, _, _| (), move |b, _, win, cx| paint_row(win, cx, &rp, b)).absolute().top_0().left_0().size_full(),
            );
            for pl in placed.iter().copied() {
                let i = this.order[pl.idx];
                let look = &this.looks[i];
                let sk = &this.skills[i];
                let fw = look.footprint(sk);
                el = el.child(
                    div()
                        .id(("skill", i))
                        .absolute()
                        .left(px(pl.x))
                        .top(px(BASELINE - look.h - 14.0))
                        .w(px(fw))
                        .h(px(look.h + 14.0))
                        .cursor_pointer()
                        .role(Role::ListItem)
                        .aria_label(SharedString::from(sk.aria()))
                        .aria_position_in_set(pl.idx + 1)
                        .aria_size_of_set(n)
                        .on_hover(cx.listener(move |s, h: &bool, _, cx| {
                            s.hovered = h.then_some(i);
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |s, _, _, cx| s.select(Some(i), cx))),
                );
            }
            if let Some(sx) = slot_x {
                el = el.child(
                    div()
                        .id("install-slot")
                        .absolute()
                        .left(px(sx))
                        .top(px(BASELINE - SLOT_H))
                        .w(px(SLOT_W + 4.0))
                        .h(px(SLOT_H))
                        .cursor_pointer()
                        .role(Role::Button)
                        .aria_label("Install a skill")
                        .on_hover(cx.listener(|s, h: &bool, _, cx| {
                            s.hovered = h.then_some(usize::MAX);
                            cx.notify();
                        }))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.drawer_open = !s.drawer_open;
                            cx.notify();
                        })),
                );
            }
            el.into_any_element()
        };

        let cornice = canvas(|_, _, _| (), {
            let (tex, light) = (self.tex, self.light);
            move |b, _, win, cx| case::paint_cornice(win, cx, tex, light, b)
        })
        .w(px(w))
        .h(px(CORNICE_H))
        .flex_none();
        let plinth = canvas(|_, _, _| (), {
            let (tex, light) = (self.tex, self.light);
            move |b, _, win, cx| case::paint_plinth(win, cx, tex, light, b)
        })
        .w(px(w))
        .h(px(PLINTH_H))
        .flex_none();

        let body: AnyElement = if narrow {
            let rows = div().flex().flex_row().child(make_row(self, 0, cx));
            div().id("shelf-scroll").overflow_x_scroll().w(px(w)).h(px(ROW_H)).child(rows).into_any_element()
        } else {
            let list = uniform_list("shelf-rows", rows_total, cx.processor(move |this, range: std::ops::Range<usize>, _w, cx| range.map(|r| make_row(this, r, cx)).collect::<Vec<_>>()))
                .track_scroll(&self.scroll)
                .w(px(w))
                .h(px((rows_total as f32 * ROW_H).min(self.height - CORNICE_H - PLINTH_H).max(ROW_H)));
            list.into_any_element()
        };

        let mut root = div()
            .id("skills-shelf")
            .key_context("SkillShelf")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|s, ev: &KeyDownEvent, _, cx| s.on_key(ev, cx)))
            .role(Role::List)
            .aria_label("Skills shelf")
            .relative()
            .w(px(w))
            .h(px(self.height))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(t.colors.background)
            .child(cornice)
            .child(body)
            .child(plinth);
        if let Some(sel) = self.selected {
            root = root.child(detail::detail_overlay(self, sel, &t, cx));
        }
        if self.anim.borrow().drawer > 0.01 {
            root = root.child(detail::install_drawer(self, &t, cx));
        }
        let _ = HAND_FONT;
        let cell = self.measured.clone();
        let view_id = cx.entity_id();
        div().relative().size_full().min_h_0().min_w_0().overflow_hidden().child(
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
        ).child(root)
    }
}

