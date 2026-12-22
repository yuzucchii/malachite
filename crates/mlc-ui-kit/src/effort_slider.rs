//! [`EffortSlider`]: how hard an agent thinks, from the weakest level its model has to the strongest, then Pragma, set
//! apart as the last stop, which burns.
//!
//! * The stops are the caller's (`mlc_protocol::pragma::effort_stops`): the kit knows nothing of models. At most one stop
//!   is the fire stop ([`EffortStop::fire`]), and it is the last.
//! * Controlled: [`EffortSlider::selected`] is what is in force. While a press lasts the thumb follows the pointer from
//!   stop to stop by itself; [`EffortSlider::on_choose`] is called **once**, with the index of the stop, when the press
//!   ends on another stop than the one the thumb stood on, or for each key that moves it. The caller stores the choice
//!   (or asks first) and passes the new `selected`. The thumb waits for that on the chosen stop for a moment; when nothing
//!   changed by then, it glides back.
//! * Keys: Left / Down and Right / Up go to the next stop that can be chosen, Home / End to the first and the last one,
//!   Enter takes the stop the thumb stands on when it is not in force (the unnamed default, an open question), Escape
//!   gives up a press.
//! * A blocked stop never holds the thumb. Its reason is its tooltip, and stands over the thumb when a press or a key
//!   runs into it.
//! * [`EffortSlider::asking`]: the thumb rests on the fire stop while a question is open and nothing is stored yet: a
//!   small fire. With the fire stop in force the whole track burns. Flames reach about 34 px above the middle of the
//!   track and take no room in the layout: the caller leaves it free and does not clip it.
//! * The fire (`effort_fire.rs`) is a view of its own ([`EffortFire`]) with its own clock, about 30 frames a second. It
//!   ticks only while something burns and the window is active; with reduced motion it is one still picture and the thumb
//!   jumps.
//! * GPUI draws a view that notifies *and every view around it* again; only cached views beside that path are replayed. A
//!   fire inside the slider therefore builds the caller's whole view for each frame. A caller that is dear to build keeps
//!   an [`EffortFire::layer`] beside its own (cached) view and names it with [`EffortSlider::fire_layer`]: the slider then
//!   says only where it burns, and the layer draws the flames there, and the thumb standing in them.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AccessibleAction, Anchor, Animation, AnimationExt as _, App, Bounds, BoxShadow, Context, DispatchPhase, ElementId, Entity, FocusHandle,
    FontWeight, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Orientation, Pixels, Role, SharedString, Subscription, Task, Window,
    BorderStyle, ContentMask, Hsla, anchored, canvas, deferred, div, ease_out_quint, linear_color_stop, linear_gradient, point,
    prelude::*, px, quad, relative, size,
};
use mlc_ui_theme::{ActiveTheme, Appearance};

use crate::Tooltip;
use crate::effort_fire::{FIRE_RISE, paint_fire};
use crate::slider::THUMB;

/// The halo around the thumb (hover, press, keyboard focus).
const HALO: f32 = 28.;
const TRACK: f32 = 4.;
/// Height of the pressable band around the track.
const BAND: f32 = 24.;
/// The mark of a stop on the track.
const DOT: f32 = 6.;
/// The gap before the fire stop, in gaps between ordinary stops.
const APART: f32 = 1.6;
const GLIDE: Duration = Duration::from_millis(140);
/// How long the thumb waits on a chosen stop for the caller to put it in force.
const PATIENCE: Duration = Duration::from_millis(900);

/// One stop of the slider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortStop {
    /// "Low", "Extra high", "Pragma".
    pub label: SharedString,
    /// The stop that burns (Pragma): drawn apart from the others.
    pub fire: bool,
    /// Why it cannot be chosen (shown as its tooltip and read out); `None`: it can.
    pub blocked: Option<SharedString>,
}

impl EffortStop {
    pub fn new(label: impl Into<SharedString>) -> Self { Self { label: label.into(), fire: false, blocked: None } }
    /// The last stop, which burns.
    pub fn fire(label: impl Into<SharedString>) -> Self { Self { label: label.into(), fire: true, blocked: None } }
    pub fn blocked(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.blocked = reason.map(Into::into);
        self
    }
}

type ChooseHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

/// See the module documentation. As wide as its container; [`EffortSlider::least_width`] is what it needs.
#[derive(IntoElement)]
pub struct EffortSlider {
    id: ElementId,
    stops: Vec<EffortStop>,
    selected: Option<usize>,
    asking: bool,
    disabled: Option<SharedString>,
    labels: bool,
    layer: Option<(Entity<EffortFire>, bool)>,
    on_choose: Option<ChooseHandler>,
}

impl EffortSlider {
    pub fn new(id: impl Into<ElementId>, stops: Vec<EffortStop>) -> Self {
        Self { id: id.into(), stops, selected: None, asking: false, disabled: None, labels: false, layer: None, on_choose: None }
    }
    /// The stop in force; `None`: the model's own default, which nothing names (a hollow thumb at the start).
    pub fn selected(mut self, selected: Option<usize>) -> Self {
        self.selected = selected;
        self
    }
    /// The thumb waits on the fire stop for the answer to a question (nothing is stored yet).
    pub fn asking(mut self, asking: bool) -> Self {
        self.asking = asking;
        self
    }
    /// The effort cannot be changed: the slider is dimmed and shows why.
    pub fn disabled(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.disabled = reason.map(Into::into);
        self
    }
    /// Show every stop's label under the track (the roomy form); without, only the one the thumb is on is named, over
    /// the thumb during a press or keyboard use, and each stop has its name as tooltip.
    pub fn labels(mut self, labels: bool) -> Self {
        self.labels = labels;
        self
    }
    /// Burn in `layer` instead of inside the slider (see the module documentation). `in_popover`: the slider stands in a
    /// deferred popup, which the flames have to be above.
    pub fn fire_layer(mut self, layer: &Entity<EffortFire>, in_popover: bool) -> Self {
        self.layer = Some((layer.clone(), in_popover));
        self
    }
    /// Called with the index of the stop the person chose: once when a press ends, once per key that moves the thumb.
    /// Never for a blocked stop, and never for the selected one, unless the thumb stood elsewhere: leaving the open
    /// question of [`EffortSlider::asking`], or taking back a choice that is not in force yet.
    pub fn on_choose(mut self, f: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_choose = Some(Rc::new(f));
        self
    }
    /// The least width that keeps `stops` stops apart enough to press (without labels).
    pub fn least_width(stops: usize) -> Pixels { px(24. + 18. * stops.max(1) as f32) }
}

// ───────────────────────────── the stops on the track ─────────────────────────────

/// Where each stop sits on the track, 0.0 to 1.0: evenly spaced, the fire stop [`APART`].
fn places(stops: &[EffortStop]) -> Vec<f32> {
    let mut at = 0.;
    let mut out: Vec<f32> = Vec::with_capacity(stops.len());
    for (i, stop) in stops.iter().enumerate() {
        if i > 0 {
            at += if stop.fire { APART } else { 1. };
        }
        out.push(at);
    }
    if at > 0. {
        out.iter_mut().for_each(|p| *p /= at);
    }
    out
}

fn nearest(places: &[f32], fraction: f32) -> usize {
    (0..places.len()).min_by(|a, b| (places[*a] - fraction).abs().total_cmp(&(places[*b] - fraction).abs())).unwrap_or(0)
}

/// What a move ran into.
enum Move {
    To(usize),
    /// Only blocked stops that way; this is the first of them.
    Blocked(usize),
    Nowhere,
}

/// Where a key takes the thumb from `on` (`None`: the unnamed default, before the first stop).
fn key_move(key: &str, on: Option<usize>, stops: &[EffortStop]) -> Option<Move> {
    let free = |i: &usize| stops[*i].blocked.is_none();
    let or_blocked = |found: Option<usize>, first: Option<usize>| match (found, first) {
        (Some(i), _) => Move::To(i),
        (None, Some(i)) => Move::Blocked(i),
        (None, None) => Move::Nowhere,
    };
    let n = stops.len();
    Some(match key {
        "right" | "up" => {
            let from = on.map_or(0, |i| i + 1);
            or_blocked((from..n).find(free), (from..n).next())
        }
        "left" | "down" => {
            let to = on.unwrap_or(0);
            or_blocked((0..to).rev().find(free), (0..to).next_back())
        }
        "home" => or_blocked((0..n).find(free), None),
        "end" => or_blocked((0..n).rev().find(free), None),
        _ => return None,
    })
}

// ───────────────────────────── the fire ─────────────────────────────

/// The burning track: a view of its own, so that its clock wakes nothing but itself and the views around it.
///
/// Each slider has one inside it. [`EffortFire::layer`] is one for a place outside.
pub struct EffortFire {
    /// How strongly it burns now, and how strongly it should: it catches and dies down in between.
    heat: f32,
    target: f32,
    /// Seconds it has burnt; stands still with the window in the background.
    time: f32,
    last: Option<Instant>,
    tick: Option<Task<()>>,
    /// The priority a layer draws the flames of a popup with; `None`: the fire of a slider, which burns where it stands.
    layer: Option<usize>,
    /// Where a slider said a layer burns.
    seat: Option<Seat>,
    _activation: Subscription,
}

/// Where the flames stand and what stands in them, as the slider was laid out last.
#[derive(Clone)]
struct Seat {
    in_popover: bool,
    band: Bounds<Pixels>,
    mask: ContentMask<Pixels>,
    /// The box of the thumb with its halo.
    thumb: Bounds<Pixels>,
    center: Hsla,
    outline: Hsla,
    /// The line around the halo that shows the keyboard.
    ring: Option<Hsla>,
}

impl EffortFire {
    const FRAME: Duration = Duration::from_millis(33);
    /// Heat per second.
    const CATCH: f32 = 2.2;
    const DIE: f32 = 3.5;
    /// The moment shown with reduced motion.
    const STILL: f32 = 4.2;

    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let activation = cx.observe_window_activation(window, |_, _, cx| cx.notify());
        Self { heat: 0., target: 0., time: Self::STILL, last: None, tick: None, layer: None, seat: None, _activation: activation }
    }

    /// A fire to be drawn over the view with the slider, over the same area and after it, beside it in the tree. It takes no
    /// events and draws nothing while nothing burns. `priority`: above that of the popups with a slider in them (of two with
    /// the same, the nested one is drawn later).
    pub fn layer(priority: usize, window: &mut Window, cx: &mut Context<Self>) -> Self { Self { layer: Some(priority), ..Self::new(window, cx) } }

    /// The view with the slider is built anew: the layer is out unless a slider in it says where it burns.
    pub fn clear(&mut self) { self.seat = None; }

    fn burns(&self) -> bool { self.heat > 0. || self.target > 0. }

    /// The fire goes on to this frame, and asks for the next one while it burns.
    fn advance(&mut self, window: &Window, cx: &mut Context<Self>) {
        if reduced_motion(cx) || !window.is_window_active() {
            self.heat = self.target;
            self.last = None;
            self.tick = None;
            return;
        }
        let now = Instant::now();
        let passed = self.last.map_or(0., |last| (now - last).as_secs_f32().min(0.1));
        self.time += passed;
        self.heat = if self.heat < self.target {
            (self.heat + passed * Self::CATCH).min(self.target)
        } else {
            (self.heat - passed * Self::DIE).max(self.target)
        };
        self.last = self.burns().then_some(now);
        if !self.burns() {
            self.tick = None;
        } else if self.tick.is_none() {
            self.tick = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Self::FRAME).await;
                let _ = this.update(cx, |fire, cx| {
                    fire.tick = None;
                    cx.notify();
                });
            }));
        }
    }

    fn paint(&self, band: Bounds<Pixels>, window: &mut Window, cx: &App) {
        let track = Bounds::new(point(band.left(), band.center().y - px(TRACK / 2.)), size(band.size.width, px(TRACK)));
        let dark = cx.theme().appearance == Appearance::Dark;
        paint_fire(track, point(track.right(), track.center().y), self.heat, self.time, dark, window);
    }

    /// Paint a layer's share for sliders in popups, or for the others. The slider was laid out before, in this frame or in an
    /// earlier one that is shown again.
    fn paint_seat(&mut self, in_popover: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(seat) = self.seat.clone() else {
            (self.heat, self.target, self.last, self.tick) = (0., 0., None, None);
            return;
        };
        if seat.in_popover != in_popover {
            return;
        }
        self.advance(window, cx);
        if !self.burns() {
            return;
        }
        window.with_content_mask(Some(seat.mask.clone()), |window| {
            self.paint(seat.band, window, cx);
            let round = |bounds: Bounds<Pixels>, color: Hsla, width: f32, line: Hsla| {
                quad(bounds, bounds.size.width / 2., color, px(width), line, BorderStyle::Solid)
            };
            if let Some(ring) = seat.ring {
                window.paint_quad(round(seat.thumb, gpui::transparent_black(), 1., ring));
            }
            let knob = Bounds::centered_at(seat.thumb.center(), size(px(THUMB), px(THUMB)));
            window.paint_quad(round(knob, seat.center, 2., seat.outline));
        });
    }
}

impl Render for EffortFire {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fire = cx.entity();
        let Some(priority) = self.layer else {
            self.advance(window, cx);
            return canvas(|_, _, _| {}, move |band, _, window, cx| fire.update(cx, |fire, cx| fire.paint(band, window, cx))).size_full().into_any_element();
        };
        let share = |in_popover: bool| {
            let fire = fire.clone();
            canvas(|_, _, _| {}, move |_, _, window, cx| fire.update(cx, |fire, cx| fire.paint_seat(in_popover, window, cx)))
        };
        div().size_full().child(share(false).absolute().size_full()).child(deferred(share(true)).with_priority(priority)).into_any_element()
    }
}

fn reduced_motion(cx: &App) -> bool {
    cx.reduce_motion() || cx.try_global::<mlc_ui_theme::ReduceEffects>().is_some_and(|r| r.0)
}

// ───────────────────────────── the control ─────────────────────────────

/// A choice the caller has been told of and has not put in force yet.
struct Waiting {
    stop: usize,
    /// `selected` and `asking` when it was made: once either changes, the caller has answered.
    asked_at: (Option<usize>, bool),
    _patience: Task<()>,
}

/// What the slider remembers between frames.
struct State {
    focus: FocusHandle,
    /// The track's bounds as last painted (window coordinates).
    rail: Bounds<Pixels>,
    /// The stop under a press. The outer `None`: nothing is pressed.
    press: Option<Option<usize>>,
    /// Where on the thumb it was grabbed, relative to its center, so it does not jump under the pointer.
    grab: Pixels,
    waiting: Option<Waiting>,
    /// The blocked stop the last press or key ran into.
    bumped: Option<usize>,
    /// The fraction the thumb was rendered at last, and the glide from the one before it.
    shown: f32,
    glide: Option<(f32, f32)>,
    serial: usize,
    fire: Entity<EffortFire>,
}

/// What the listeners share.
struct Control {
    state: Entity<State>,
    stops: Vec<EffortStop>,
    places: Vec<f32>,
    selected: Option<usize>,
    asking: bool,
    /// Where the thumb stands without a press: a choice on its way, the open question, or `selected`.
    stand: Option<usize>,
    on_choose: Option<ChooseHandler>,
}

impl Control {
    /// Tell the caller of `stop` and wait on it, unless the thumb stands there already.
    fn choose(&self, stop: usize, window: &mut Window, cx: &mut App) {
        // The state, not this frame's `stand`: a second key may come before the next frame.
        let stand = self.state.read(cx).waiting.as_ref().map(|w| w.stop).or(self.stand);
        if stand != Some(stop) {
            self.tell(stop, window, cx);
        }
    }

    fn tell(&self, stop: usize, window: &mut Window, cx: &mut App) {
        let Some(f) = self.on_choose.clone() else { return };
        self.state.update(cx, |s, cx| {
            let patience = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(PATIENCE).await;
                let _ = this.update(cx, |s: &mut State, cx| {
                    s.waiting = None;
                    cx.notify();
                });
            });
            s.waiting = Some(Waiting { stop, asked_at: (self.selected, self.asking), _patience: patience });
            s.bumped = None;
            cx.notify();
        });
        f(&stop, window, cx);
    }

    /// Move the pressed thumb to the stop nearest to `x` (window coordinates); a blocked one leaves it where it is.
    fn follow(&self, x: Pixels, cx: &mut App) {
        self.state.update(cx, |s, cx| {
            let Some(on) = s.press.filter(|_| s.rail.size.width > px(0.)) else { return };
            let under = nearest(&self.places, (x - s.grab - s.rail.left()) / s.rail.size.width);
            let blocked = self.stops[under].blocked.is_some();
            let next = (if blocked { on } else { Some(under) }, blocked.then_some(under));
            if (on, s.bumped) != next {
                s.press = Some(next.0);
                s.bumped = next.1;
                cx.notify();
            }
        });
    }

    /// End a press and choose the stop it ended on.
    fn release(&self, window: &mut Window, cx: &mut App) {
        let Some(on) = self.state.update(cx, |s, cx| {
            let on = s.press.take()?;
            s.bumped = None;
            cx.notify();
            on
        }) else {
            return;
        };
        self.choose(on, window, cx);
    }

    /// A key or an assistive action. Returns whether it was one of the slider's.
    fn key(&self, key: &str, window: &mut Window, cx: &mut App) -> bool {
        let (pressed, waiting) = {
            let s = self.state.read(cx);
            (s.press.is_some(), s.waiting.as_ref().map(|w| w.stop))
        };
        match key {
            "escape" if pressed => {
                self.state.update(cx, |s, cx| {
                    s.press = None;
                    s.bumped = None;
                    cx.notify();
                });
                return true;
            }
            "enter" if pressed => {
                self.release(window, cx);
                return true;
            }
            "enter" => {
                let on = self.stand.unwrap_or(0);
                if waiting.is_none() && (self.asking || self.stand.is_none()) && self.stops[on].blocked.is_none() {
                    self.tell(on, window, cx);
                }
                return true;
            }
            _ => {}
        }
        let Some(went) = key_move(key, waiting.or(self.stand), &self.stops) else { return false };
        // The pointer has the thumb.
        if pressed {
            return true;
        }
        match went {
            Move::To(stop) => self.choose(stop, window, cx),
            Move::Blocked(stop) => self.state.update(cx, |s, cx| {
                s.bumped = Some(stop);
                cx.notify();
            }),
            Move::Nowhere => {}
        }
        true
    }
}

impl RenderOnce for EffortSlider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { id, stops, selected, asking, disabled, labels, layer, on_choose } = self;
        if stops.is_empty() {
            return div().into_any_element();
        }
        let last = stops.len() - 1;
        let places = places(&stops);
        let selected = selected.filter(|i| *i <= last);
        let interactive = disabled.is_none() && on_choose.is_some();
        let reduced = reduced_motion(cx);
        let fire_stop = stops.iter().position(|s| s.fire);
        let rest = if asking { Some(fire_stop.unwrap_or(last)) } else { selected };

        // ── what the thumb is on ──
        let state = window.use_keyed_state((id.clone(), "state"), cx, |window, cx| State {
            focus: cx.focus_handle().tab_stop(true),
            rail: Bounds::default(),
            press: None,
            grab: px(0.),
            waiting: None,
            bumped: None,
            shown: places[rest.unwrap_or(0)],
            glide: None,
            serial: 0,
            fire: cx.new(|cx| EffortFire::new(window, cx)),
        });
        let keyboard_focus = interactive && state.read(cx).focus.is_focused(window) && window.last_input_was_keyboard();
        let (focus, fire, stand, press, bumped, glide, serial) = state.update(cx, |s, _| {
            if !interactive {
                s.press = None;
            }
            // The caller answered, or the stops are not the ones that were chosen from.
            s.waiting.take_if(|w| !interactive || w.stop > last || w.asked_at != (selected, asking));
            s.press = s.press.map(|on| on.filter(|i| *i <= last));
            let shows = s.press.is_some() || keyboard_focus;
            s.bumped = s.bumped.filter(|i| shows && *i <= last && stops[*i].blocked.is_some());
            let stand = s.waiting.as_ref().map(|w| w.stop).or(rest);
            let at = places[s.press.unwrap_or(stand).unwrap_or(0)];
            if reduced {
                s.glide = None;
            } else if (s.shown - at).abs() > 1e-4 {
                s.glide = Some((s.shown, at));
                s.serial += 1;
            }
            s.shown = at;
            (s.focus.clone(), s.fire.clone(), stand, s.press, s.bumped, s.glide, s.serial)
        });
        let pressed = press.is_some();
        let on = press.unwrap_or(stand);
        let at = places[on.unwrap_or(0)];
        let on_fire = on.is_some() && on == fire_stop;
        // A slider that is dimmed as a whole keeps its fire inside.
        let layer = layer.filter(|_| disabled.is_none());
        let fire = layer.as_ref().map_or(fire, |(layer, _)| layer.clone());
        let burns = fire.update(cx, |fire, _| {
            fire.target = match on_fire {
                false => 0.,
                true if asking => 0.3,
                // Under a press, or on its way: it catches, and blazes up once in force.
                true if on != selected => 0.55,
                true => 1.,
            };
            fire.burns()
        });

        let t = cx.theme();
        let c = &t.colors;
        let (hot, ember) = (c.danger, c.warning);
        let control = Rc::new(Control { state: state.clone(), stops, places, selected, asking, stand, on_choose });
        let (stops, places) = (&control.stops, &control.places);

        // ── the track: the ordinary stops on a rail, a thin fuse from there to the fire stop ──
        let group: SharedString = format!("mlc-effort-{}", state.entity_id().as_u64()).into();
        let rail_end = match fire_stop {
            Some(i) if i > 0 => places[i - 1],
            Some(_) => 0.,
            None => 1.,
        };
        let line = |from: f32, to: f32, thick: f32| {
            div().absolute().left(relative(from)).w(relative(to - from)).top(px((BAND - thick) / 2.)).h(px(thick)).rounded_full()
        };
        let fill_color = if on_fire {
            linear_gradient(90., linear_color_stop(hot, 0.), linear_color_stop(ember, 1.))
        } else {
            c.accent.into()
        };
        let mut band = div()
            .id((id.clone(), "band"))
            .group(group.clone())
            .relative()
            .w_full()
            .h(px(BAND))
            .child(line(0., rail_end, TRACK).bg(c.border_strong));
        if fire_stop.is_some() {
            band = band.child(line(rail_end, 1., 2.).bg(linear_gradient(
                90.,
                linear_color_stop(c.border_strong, 0.),
                linear_color_stop(ember.opacity(0.7), 1.),
            )));
        }
        let fill_at = move |at: f32| line(0., at, TRACK).bg(fill_color);
        let ease = || Animation::new(GLIDE).with_easing(ease_out_quint());
        band = band.child(match glide {
            Some((from, to)) => fill_at(from)
                .with_animation(ElementId::NamedInteger("effort-fill".into(), serial as u64), ease(), move |el, t| {
                    el.w(relative(from + (to - from) * t))
                })
                .into_any_element(),
            None => fill_at(at).into_any_element(),
        });
        for (i, stop) in stops.iter().enumerate() {
            // The thumb sits on it.
            if places[i] == at {
                continue;
            }
            let passed = places[i] < at;
            let dot = if stop.fire { DOT + 2. } else { DOT };
            let color = match (passed, stop.fire) {
                (true, _) if on_fire => ember,
                (true, _) => c.accent,
                (false, true) => ember,
                (false, false) => c.text_faint,
            };
            band = band.child(
                div()
                    .absolute()
                    .left(relative(places[i]))
                    .ml(px(-dot / 2.))
                    .top(px((BAND - dot) / 2.))
                    .size(px(dot))
                    .rounded_full()
                    // A blocked stop is a hole in the track.
                    .map(|d| if stop.blocked.is_some() { d.bg(c.surface).border_1().border_color(color.opacity(0.6)) } else { d.bg(color) }),
            );
        }
        if burns && layer.is_none() {
            band = band.child(div().absolute().size_full().child(fire.clone()));
        }
        // Where the thumb is drawn in this frame, for the fire of a layer.
        let knob: Rc<Cell<Bounds<Pixels>>> = Rc::default();

        // ── the thumb ──
        let (outline, center) = match on {
            _ if on_fire => (ember, hot),
            Some(_) => (c.accent, c.elevated),
            // The model's default: no stop of its own, so a hollow one.
            None => (c.text_faint, gpui::transparent_black()),
        };
        let tint = if on_fire { ember } else { c.accent };
        let glow = if pressed {
            tint.opacity(0.30)
        } else if keyboard_focus {
            tint.opacity(0.42)
        } else {
            gpui::transparent_black()
        };
        let (hover_glow, ring, shade, hollow) = (tint.opacity(0.18), c.text, c.text.opacity(0.25), on.is_none());
        let thumb_group = group.clone();
        let drawn = knob.clone();
        let thumb_at = move |at: f32| {
            let drawn = drawn.clone();
            div()
                .absolute()
                .left(relative(at))
                .top(px((BAND - HALO) / 2.))
                .ml(px(-HALO / 2.))
                .size(px(HALO))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(glow)
                .border_1()
                .border_color(gpui::transparent_black())
                // In the flames a halo alone does not show where the keyboard is.
                .when(keyboard_focus, |d| d.border_color(if on_fire { ring } else { tint }))
                .when(interactive && !pressed && !keyboard_focus, |d| d.group_hover(thumb_group.clone(), move |s| s.bg(hover_glow)))
                .child(
                    div()
                        .size(px(THUMB))
                        .rounded_full()
                        .bg(center)
                        .border_2()
                        .border_color(outline)
                        .when(!hollow, |d| d.shadow(vec![BoxShadow::new(px(0.), px(1.), shade).blur_radius(px(3.))])),
                )
                .child(canvas(move |bounds, _, _| drawn.set(bounds), |_, _, _, _| {}).absolute().size_full())
        };
        band = band.child(match glide {
            Some((from, to)) => thumb_at(from)
                .with_animation(ElementId::NamedInteger("effort-thumb".into(), serial as u64), ease(), move |el, t| {
                    el.left(relative(from + (to - from) * t))
                })
                .into_any_element(),
            None => thumb_at(at).into_any_element(),
        });

        // ── the pointer: the track's bounds, and while pressed the whole window ──
        let (measured, listening) = (state.clone(), control.clone());
        band = band.child(
            canvas(
                move |bounds, window, cx| {
                    measured.update(cx, |s, _| s.rail = bounds);
                    if let Some((layer, in_popover)) = layer {
                        let ring = keyboard_focus.then_some(if on_fire { ring } else { tint });
                        let seat = Seat { in_popover, band: bounds, mask: window.content_mask(), thumb: knob.get(), center, outline, ring };
                        layer.update(cx, |fire, _| fire.seat = Some(seat));
                    }
                },
                move |_, _, window, cx| {
                    if listening.state.read(cx).press.is_none() {
                        return;
                    }
                    let (moved, up) = (listening.clone(), listening.clone());
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                        if phase != DispatchPhase::Capture {
                            return;
                        }
                        if ev.pressed_button == Some(MouseButton::Left) {
                            moved.follow(ev.position.x, cx);
                        } else {
                            // The button went up where we could not see it (outside the window).
                            moved.release(window, cx);
                        }
                    });
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture && ev.button == MouseButton::Left {
                            up.release(window, cx);
                        }
                    });
                },
            )
            .absolute()
            .size_full(),
        );
        if interactive {
            let (down, up) = (control.clone(), control.clone());
            band = band
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                    cx.stop_propagation();
                    down.state.update(cx, |s, cx| {
                        window.focus(&s.focus, cx);
                        // Grabbing the thumb keeps it where it is; anywhere else it jumps under the pointer. The hollow
                        // thumb of the default stands on no stop: a press there takes the first.
                        let off = ev.position.x - (s.rail.left() + s.rail.size.width * at);
                        s.grab = if off.abs() <= px(THUMB / 2. + 2.) { off } else { px(0.) };
                        s.press = Some(s.waiting.as_ref().map(|w| w.stop).or(down.stand));
                        cx.notify();
                    });
                    down.follow(ev.position.x, cx);
                })
                // A quick click can end before the window listener is painted.
                .on_mouse_up(MouseButton::Left, move |_, window, cx| up.release(window, cx));
        } else if disabled.is_some() {
            band = band.cursor_not_allowed();
        }

        // ── tooltips: each stop's share of the band ──
        if disabled.is_none() {
            for (i, stop) in stops.iter().enumerate() {
                let Some(tip) = stop.blocked.clone().or_else(|| (!labels).then(|| stop.label.clone())) else { continue };
                let from = if i == 0 { 0. } else { (places[i - 1] + places[i]) / 2. };
                let to = if i == last { 1. } else { (places[i] + places[i + 1]) / 2. };
                band = band.child(
                    div()
                        .id((id.clone(), SharedString::from(format!("stop-{i}"))))
                        .absolute()
                        .top_0()
                        .h_full()
                        .left(relative(from))
                        .right(relative(1. - to))
                        // The ends of the track are half a thumb inside the control.
                        .when(i == 0, |d| d.ml(px(-THUMB / 2.)))
                        .when(i == last, |d| d.mr(px(-THUMB / 2.)))
                        .tooltip(Tooltip::text(tip)),
                );
            }
        }

        // ── the name over the thumb while it is moved, or why it does not go further ──
        let reason = bumped.and_then(|i| stops[i].blocked.clone());
        let name = on.map(|i| stops[i].label.clone());
        let named = name.clone().filter(|_| !labels && (pressed || keyboard_focus));
        if let Some(text) = reason.clone().or(named) {
            let over = if on_fire { BAND / 2. - FIRE_RISE - 4. } else { -6. };
            band = band.child(
                div().absolute().left(relative(at)).top(px(over)).size_0().child(
                    deferred(
                        anchored().anchor(Anchor::BottomCenter).snap_to_window_with_margin(px(8.)).child(
                            div()
                                .max_w(px(280.))
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(t.metrics.radius_sm)
                                .bg(c.elevated)
                                .border_1()
                                .border_color(c.border_strong)
                                .shadow_md()
                                .font(t.ui_font())
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text)
                                .child(text),
                        ),
                    )
                    // Above the popup the slider may stand in, and above its flames.
                    .with_priority(10),
                ),
            );
        }

        // ── the labels under the track ──
        let row = labels.then(|| {
            let mut row = div().relative().w_full().h(px(18.)).mt(px(1.));
            for (i, stop) in stops.iter().enumerate() {
                let current = on == Some(i);
                let free = stop.blocked.is_none();
                let color = match current {
                    true if stop.fire => ember,
                    true => c.text,
                    false if free => c.text_muted,
                    false => c.text_faint,
                };
                let (hover, pick) = (c.text, control.clone());
                let label = div()
                    .id((id.clone(), SharedString::from(format!("label-{i}"))))
                    .flex_none()
                    .whitespace_nowrap()
                    .px(px(4.))
                    .rounded(t.metrics.radius_sm)
                    .text_size(t.metrics.text_xs)
                    .text_color(color)
                    .when(current, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(stop.label.clone())
                    .when_some(stop.blocked.clone().filter(|_| disabled.is_none()), |d, reason| d.tooltip(Tooltip::text(reason)))
                    .when(interactive && free, |d| {
                        d.cursor_pointer().when(!current, |d| d.hover(move |s| s.text_color(hover))).on_mouse_down(
                            MouseButton::Left,
                            move |_, window, cx| {
                                cx.stop_propagation();
                                let focus = pick.state.read(cx).focus.clone();
                                window.focus(&focus, cx);
                                pick.choose(i, window, cx);
                            },
                        )
                    });
                // A box without width on the stop: the text spills out of it, evenly in the middle, inwards at the ends.
                row = row.child(
                    div().absolute().left(relative(places[i])).top_0().w(px(0.)).flex().map(|d| match i {
                        0 => d.ml(px(-THUMB / 2. - 4.)).justify_start(),
                        i if i == last => d.ml(px(THUMB / 2. + 4.)).justify_end(),
                        _ => d.justify_center(),
                    })
                    .child(label),
                );
            }
            row
        });

        // ── the whole control ──
        let spoken: SharedString = match name {
            Some(name) if asking && !pressed => format!("{name}, waiting for your answer").into(),
            Some(name) => name,
            None => "Model default".into(),
        };
        let note = disabled.clone().or(reason).or_else(|| {
            let blocked: Vec<String> = stops.iter().filter_map(|s| s.blocked.as_ref().map(|why| format!("{}: {why}", s.label))).collect();
            (!blocked.is_empty()).then(|| blocked.join(". ").into())
        });
        let (keys, more, less) = (control.clone(), control.clone(), control.clone());
        div()
            .id(id)
            .role(Role::Slider)
            .aria_label("Effort")
            .aria_value(spoken)
            .aria_orientation(Orientation::Horizontal)
            .aria_numeric_value(on.unwrap_or(0) as f64)
            .aria_min_numeric_value(0.)
            .aria_max_numeric_value(last as f64)
            .aria_numeric_value_step(1.)
            .aria_disabled(disabled.is_some())
            .when_some(note, |d, note| d.aria_description(note))
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .px(px(THUMB / 2.))
            .when_some(disabled, |d, reason| d.opacity(0.5).tooltip(Tooltip::text(reason)))
            .when(interactive, |d| {
                d.track_focus(&focus)
                    .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                        let m = ev.keystroke.modifiers;
                        if !(m.platform || m.control || m.alt) && keys.key(&ev.keystroke.key, window, cx) {
                            cx.stop_propagation();
                        }
                    })
                    .on_a11y_action(AccessibleAction::Increment, move |_, window, cx| {
                        more.key("right", window, cx);
                    })
                    .on_a11y_action(AccessibleAction::Decrement, move |_, window, cx| {
                        less.key("left", window, cx);
                    })
            })
            .child(band)
            .children(row)
            .into_any_element()
    }
}
