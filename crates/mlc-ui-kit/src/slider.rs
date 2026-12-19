//! [`Slider`]: pick one number from a range by dragging a thumb along a track.
//!
//! * The value is controlled: pass it with [`Slider::value`] and take changes from [`Slider::on_change`] (called
//!   with the new, snapped and clamped value, only when it differs from the last one). [`Slider::on_release`] is
//!   called once when a pointer press ends, so a caller can save then instead of on every pixel.
//! * A press on the track jumps there; dragging follows the pointer even outside the track while the button is
//!   down (the move and release listeners are registered for the whole window while pressed).
//! * Focusable. Keys: Left / Down one step down, Right / Up one step up, PageUp / PageDown ten steps, Home / End
//!   the ends. The focus ring (on the thumb) shows for keyboard focus only.
//! * Accessibility: role slider, the label carries the current value, numeric value / range / step are exposed.
//! * Optional markers: a tick on the track and a label under it, clickable to jump to that value.
//! * Colors come from the theme only. A disabled slider is dimmed and does nothing.
//!
//! The mapping between values and track positions is in [`value_to_fraction`], [`position_to_value`] and
//! [`key_value`], plain functions with tests.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, App, Bounds, BoxShadow, DispatchPhase, ElementId, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseMoveEvent, MouseUpEvent, Orientation, Pixels, Role, SharedString, Window, canvas, div, ease_out_quint, prelude::*, px, relative,
};
use mlc_ui_theme::ActiveTheme;

/// Thumb diameter.
pub const THUMB: f32 = 16.;
/// The halo around the thumb (hover, press, keyboard focus).
const HALO: f32 = 30.;
/// Track thickness.
const TRACK: f32 = 4.;
/// Height of the pressable band around the track.
const BAND: f32 = 24.;
/// How long the thumb takes to glide to a value set by a click, a key or the caller.
const GLIDE: Duration = Duration::from_millis(110);

type ValueHandler = Rc<dyn Fn(&f32, &mut Window, &mut App)>;

// ───────────────────────────── the mapping (pure) ─────────────────────────────

/// Where `value` sits on the track: 0.0 at `min`, 1.0 at `max`, clamped. An empty range is 0.0.
pub fn value_to_fraction(value: f32, min: f32, max: f32) -> f32 {
    if max.partial_cmp(&min) != Some(std::cmp::Ordering::Greater) || !value.is_finite() {
        return 0.;
    }
    ((value - min) / (max - min)).clamp(0., 1.)
}

/// The value at `fraction` of the track (clamped to 0..1), snapped to the nearest multiple of `step` from `min`
/// and clamped to the range. A `step` of zero or less means no snapping.
pub fn position_to_value(fraction: f32, min: f32, max: f32, step: f32) -> f32 {
    if max.partial_cmp(&min) != Some(std::cmp::Ordering::Greater) {
        return min;
    }
    let fraction = if fraction.is_finite() { fraction.clamp(0., 1.) } else { 0. };
    snap(min + fraction * (max - min), min, max, step)
}

/// `raw` snapped to the grid of `step` from `min`, then clamped (the top end counts even when the range is not a
/// whole number of steps).
fn snap(raw: f32, min: f32, max: f32, step: f32) -> f32 {
    let value = if step > 0. { min + ((raw - min) / step).round() * step } else { raw };
    // Float noise from the step arithmetic (70.00001) is not a value.
    ((value * 1e4).round() / 1e4).clamp(min, max)
}

/// What a key does to `value`: `None` for a key the slider does not use.
pub fn key_value(key: &str, value: f32, min: f32, max: f32, step: f32) -> Option<f32> {
    let step = if step > 0. { step } else { (max - min) / 100. };
    let by = |steps: f32| Some(snap(value + steps * step, min, max, step));
    match key {
        "left" | "down" => by(-1.),
        "right" | "up" => by(1.),
        "pagedown" => by(-10.),
        "pageup" => by(10.),
        "home" => Some(min),
        "end" => Some(max),
        _ => None,
    }
}

/// `value` as text: whole numbers without decimals, otherwise as many as the step needs.
pub fn format_value(value: f32, step: f32) -> String {
    let decimals = if step >= 1. || step <= 0. {
        0
    } else {
        (0..4).find(|d| ((step * 10f32.powi(*d)).round() - step * 10f32.powi(*d)).abs() < 1e-3).unwrap_or(3) as usize
    };
    format!("{value:.decimals$}")
}

// ───────────────────────────── the control ─────────────────────────────

/// A horizontal slider. See the module documentation.
#[derive(IntoElement)]
pub struct Slider {
    id: ElementId,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    markers: Vec<(f32, SharedString)>,
    disabled: bool,
    label: Option<SharedString>,
    on_change: Option<ValueHandler>,
    on_release: Option<ValueHandler>,
}

impl Slider {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            value: 0.,
            min: 0.,
            max: 100.,
            step: 1.,
            markers: Vec::new(),
            disabled: false,
            label: None,
            on_change: None,
            on_release: None,
        }
    }
    pub fn value(mut self, value: f32) -> Self {
        self.value = value;
        self
    }
    pub fn range(mut self, min: f32, max: f32) -> Self {
        self.min = min;
        self.max = max;
        self
    }
    pub fn step(mut self, step: f32) -> Self {
        self.step = step;
        self
    }
    /// Ticks on the track with a label each, `(value, label)`.
    pub fn markers(mut self, markers: Vec<(f32, impl Into<SharedString>)>) -> Self {
        self.markers = markers.into_iter().map(|(v, l)| (v, l.into())).collect();
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    /// What the slider is for ("Auto-compaction threshold"); the current value is appended for assistive tech.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    /// Called with every new value (snapped, clamped, different from the last).
    pub fn on_change(mut self, f: impl Fn(&f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
    /// Called with the final value when a pointer press ends (a click, or the end of a drag).
    pub fn on_release(mut self, f: impl Fn(&f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_release = Some(Rc::new(f));
        self
    }
}

/// What the slider remembers between frames.
struct State {
    focus: FocusHandle,
    /// The track's bounds as last painted (window coordinates): pointer positions are mapped through it.
    rail: Bounds<Pixels>,
    pressed: bool,
    /// Where on the thumb it was grabbed, relative to its center, so it does not jump under the pointer.
    grab: Pixels,
    /// The value last reported (or shown).
    last: f32,
    /// The fraction the thumb was rendered at last, and the glide from the one before it.
    shown: f32,
    glide: Option<(f32, f32)>,
    serial: usize,
}

/// Report `value` once if it differs from the last one.
fn emit(state: &gpui::Entity<State>, value: f32, on_change: &Option<ValueHandler>, window: &mut Window, cx: &mut App) {
    let changed = state.update(cx, |s, _| {
        let changed = (s.last - value).abs() > 1e-6;
        s.last = value;
        changed
    });
    if changed && let Some(f) = on_change {
        f(&value, window, cx);
    }
}

/// End a pointer press: stop following the pointer and report the final value.
fn release(state: &gpui::Entity<State>, on_release: &Option<ValueHandler>, window: &mut Window, cx: &mut App) {
    let (was_pressed, last) = state.update(cx, |s, cx| {
        let was = std::mem::replace(&mut s.pressed, false);
        if was {
            cx.notify();
        }
        (was, s.last)
    });
    if was_pressed && let Some(f) = on_release {
        f(&last, window, cx);
    }
}

impl RenderOnce for Slider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Slider { id, value, min, max, step, markers, disabled, label, on_change, on_release } = self;
        let value = if value.is_finite() { value.clamp(min.min(max), max.max(min)) } else { min };
        let frac = value_to_fraction(value, min, max);
        let key: ElementId = (id.clone(), "state").into();
        let state = window.use_keyed_state(key, cx, |_, cx| State {
            focus: cx.focus_handle().tab_stop(true),
            rail: Bounds::default(),
            pressed: false,
            grab: px(0.),
            last: value,
            shown: frac,
            glide: None,
            serial: 0,
        });
        let interactive = !disabled && on_change.is_some();
        let (focus, pressed, glide, serial) = state.update(cx, |s, _| {
            if s.pressed || !interactive {
                s.shown = frac;
                s.glide = None;
            } else if (s.shown - frac).abs() > 1e-4 {
                s.glide = Some((s.shown, frac));
                s.serial += 1;
                s.shown = frac;
            }
            if !s.pressed {
                s.last = value;
            }
            (s.focus.clone(), s.pressed, s.glide, s.serial)
        });
        let keyboard_focus = interactive && focus.is_focused(window) && window.last_input_was_keyboard();

        let t = cx.theme();
        let c = &t.colors;
        let group: SharedString = format!("mlc-slider-{}", state.entity_id().as_u64()).into();
        let text = format_value(value, step);
        let name: SharedString = match &label {
            Some(l) => format!("{l}: {text}").into(),
            None => text.into(),
        };

        // ── parts ──
        let (accent, thumb_fill, outline, ink) = (c.accent, c.elevated, c.accent, c.text);
        let glow = if pressed {
            c.accent.opacity(0.30)
        } else if keyboard_focus {
            c.accent.opacity(0.40)
        } else {
            gpui::transparent_black()
        };
        let hover_glow = c.accent.opacity(0.18);
        let fill_at = move |at: f32| {
            div().absolute().left_0().top(px((BAND - TRACK) / 2.)).h(px(TRACK)).rounded_full().bg(accent).w(relative(at))
        };
        let group_for_thumb = group.clone();
        // The thumb sits in a larger round halo that shows hover, press and keyboard focus (a shadow with spread
        // would be a rounded square, not a circle).
        let thumb_at = move |at: f32| {
            div()
                .absolute()
                .top(px((BAND - HALO) / 2.))
                .ml(px(-HALO / 2.))
                .size(px(HALO))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(glow)
                .when(interactive && !pressed && !keyboard_focus, |d| {
                    d.group_hover(group_for_thumb.clone(), move |s| s.bg(hover_glow))
                })
                .child(
                    div()
                        .size(px(THUMB))
                        .rounded_full()
                        .bg(thumb_fill)
                        .border_2()
                        .border_color(outline)
                        .shadow(vec![BoxShadow::new(px(0.), px(1.), ink.opacity(0.25)).blur_radius(px(3.))]),
                )
                .left(relative(at))
        };
        let (fill, thumb) = match glide {
            Some((from, to)) => {
                let anim = Animation::new(GLIDE).with_easing(ease_out_quint());
                (
                    fill_at(from)
                        .with_animation(ElementId::NamedInteger("slider-fill".into(), serial as u64), anim.clone(), move |el, t| {
                            el.w(relative(from + (to - from) * t))
                        })
                        .into_any_element(),
                    thumb_at(from)
                        .with_animation(ElementId::NamedInteger("slider-thumb".into(), serial as u64), anim, move |el, t| {
                            el.left(relative(from + (to - from) * t))
                        })
                        .into_any_element(),
                )
            }
            None => (fill_at(frac).into_any_element(), thumb_at(frac).into_any_element()),
        };

        // ── the pressable band: track, fill, ticks, thumb ──
        let mut band = div()
            .id((id.clone(), "band"))
            .group(group.clone())
            .relative()
            .w_full()
            .h(px(BAND))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px((BAND - TRACK) / 2.))
                    .h(px(TRACK))
                    .rounded_full()
                    .bg(c.border_strong),
            )
            .child(fill);
        for (v, _) in &markers {
            // The thumb sits on it: no tick peeking out below.
            if (value - *v).abs() < step.max(1e-4) / 2. {
                continue;
            }
            band = band.child(
                div()
                    .absolute()
                    .left(relative(value_to_fraction(*v, min, max)))
                    .ml(px(-1.))
                    .top(px(BAND / 2. + TRACK / 2. + 2.))
                    .w(px(2.))
                    .h(px(5.))
                    .rounded_full()
                    .bg(c.text_faint),
            );
        }
        band = band.child(thumb);
        // Records the track's bounds for the pointer, and while pressed listens to the whole window.
        let (prepaint_state, paint_state) = (state.clone(), state.clone());
        let (move_change, move_release) = (on_change.clone(), on_release.clone());
        band = band.child(
            canvas(
                move |bounds, _, cx| prepaint_state.update(cx, |s, _| s.rail = bounds),
                move |_, _, window, cx| {
                    if !paint_state.read(cx).pressed {
                        return;
                    }
                    let (mv, up) = (paint_state.clone(), paint_state.clone());
                    let (change, done) = (move_change.clone(), move_release.clone());
                    let done_up = done.clone();
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                        // This frame's listener outlives a release that came before the next frame.
                        if phase != DispatchPhase::Capture || !mv.read(cx).pressed {
                            return;
                        }
                        if ev.pressed_button != Some(MouseButton::Left) {
                            // The button went up where we could not see it (outside the window).
                            return release(&mv, &done, window, cx);
                        }
                        let (rail, grab) = {
                            let s = mv.read(cx);
                            (s.rail, s.grab)
                        };
                        if rail.size.width <= px(0.) {
                            return;
                        }
                        let fraction = (ev.position.x - grab - rail.origin.x) / rail.size.width;
                        emit(&mv, position_to_value(fraction, min, max, step), &change, window, cx);
                    });
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture && ev.button == MouseButton::Left {
                            release(&up, &done_up, window, cx);
                        }
                    });
                },
            )
            .absolute()
            .size_full(),
        );
        if interactive {
            let (down_state, down_focus, down_change) = (state.clone(), focus.clone(), on_change.clone());
            // A release over the track ends the press even when the window listener has not been painted yet
            // (a quick click); one anywhere else is caught by the window listener.
            let (up_state, up_done) = (state.clone(), on_release.clone());
            band = band
                .on_mouse_up(MouseButton::Left, move |_, window, cx| release(&up_state, &up_done, window, cx))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                cx.stop_propagation();
                window.focus(&down_focus, cx);
                let (rail, last) = {
                    let s = down_state.read(cx);
                    (s.rail, s.last)
                };
                let width = rail.size.width;
                if width <= px(0.) {
                    return;
                }
                // Grabbing the thumb keeps it where it is; anywhere else the thumb jumps under the pointer.
                let offset = ev.position.x - (rail.origin.x + width * value_to_fraction(last, min, max));
                let grab = if offset.abs() <= px(THUMB / 2. + 2.) { offset } else { px(0.) };
                down_state.update(cx, |s, cx| {
                    s.pressed = true;
                    s.grab = grab;
                    cx.notify();
                });
                let fraction = (ev.position.x - grab - rail.origin.x) / width;
                emit(&down_state, position_to_value(fraction, min, max, step), &down_change, window, cx);
            });
        } else if disabled {
            band = band.cursor_not_allowed();
        }

        // ── marker labels, clickable ──
        let labels = (!markers.is_empty()).then(|| {
            let mut row = div().relative().w_full().h(px(18.)).mt(px(1.));
            for (i, (v, text)) in markers.iter().enumerate() {
                let at = value_to_fraction(*v, min, max);
                let current = (value - *v).abs() < step.max(1e-4) / 2.;
                let (st, change, done, focus) = (state.clone(), on_change.clone(), on_release.clone(), focus.clone());
                let target = *v;
                let hover = c.text;
                let label = div()
                    .id((id.clone(), SharedString::from(format!("marker-{i}"))))
                    .flex_none()
                    .whitespace_nowrap()
                    .px(px(4.))
                    .rounded(t.metrics.radius_sm)
                    .text_size(t.metrics.text_xs)
                    .text_color(if current { c.text } else { c.text_muted })
                    .when(current, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(text.clone())
                    .when(interactive, |d| {
                        d.cursor_pointer().hover(move |s| s.text_color(hover)).on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            window.focus(&focus, cx);
                            let target = snap(target, min, max, step);
                            emit(&st, target, &change, window, cx);
                            if let Some(f) = &done {
                                f(&target, window, cx);
                            }
                        })
                    });
                // A zero-width box on the marker's position; the text is centered on it and spills out evenly.
                row = row.child(div().absolute().left(relative(at)).top_0().w(px(0.)).flex().justify_center().child(label));
            }
            row
        });

        // ── the whole control ──
        let key_state = state.clone();
        let key_change = on_change.clone();
        div()
            .id(id)
            .role(Role::Slider)
            .aria_label(name)
            .aria_orientation(Orientation::Horizontal)
            .aria_numeric_value(f64::from(value))
            .aria_min_numeric_value(f64::from(min))
            .aria_max_numeric_value(f64::from(max))
            .aria_numeric_value_step(f64::from(step))
            .aria_disabled(disabled)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .px(px(THUMB / 2.))
            .when(disabled, |d| d.opacity(0.5))
            .when(interactive, |d| {
                d.track_focus(&focus).on_key_down(move |ev: &KeyDownEvent, window, cx| {
                    let m = ev.keystroke.modifiers;
                    if m.platform || m.control || m.alt {
                        return;
                    }
                    let current = key_state.read(cx).last;
                    if let Some(next) = key_value(&ev.keystroke.key, current, min, max, step) {
                        cx.stop_propagation();
                        emit(&key_state, next, &key_change, window, cx);
                    }
                })
            })
            .child(band)
            .children(labels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_map_to_snapped_clamped_values() {
        // 10..=95 in steps of 1: the ends, the middle, and positions beyond the track.
        assert_eq!(position_to_value(0., 10., 95., 1.), 10.);
        assert_eq!(position_to_value(1., 10., 95., 1.), 95.);
        assert_eq!(position_to_value(-0.4, 10., 95., 1.), 10.);
        assert_eq!(position_to_value(3., 10., 95., 1.), 95.);
        assert_eq!(position_to_value(0.5, 10., 95., 1.), 53.); // 52.5 rounds up
        // The snapping grid starts at the minimum, not at zero.
        assert_eq!(position_to_value(0.33, 10., 95., 5.), 40.);
        // A range that is not a whole number of steps still reaches its top.
        assert_eq!(position_to_value(1., 0., 10., 4.), 10.);
        assert_eq!(position_to_value(0.9, 0., 10., 4.), 8.);
        // Fractional steps stay clean.
        assert_eq!(position_to_value(0.3, 0., 1., 0.1), 0.3);
        // Nonsense in, the minimum out.
        assert_eq!(position_to_value(f32::NAN, 10., 95., 1.), 10.);
        assert_eq!(position_to_value(0.5, 5., 5., 1.), 5.);
    }

    #[test]
    fn values_map_back_to_a_fraction_of_the_track() {
        assert_eq!(value_to_fraction(10., 10., 95.), 0.);
        assert_eq!(value_to_fraction(95., 10., 95.), 1.);
        assert_eq!(value_to_fraction(52.5, 10., 95.), 0.5);
        assert_eq!(value_to_fraction(200., 10., 95.), 1.);
        assert_eq!(value_to_fraction(-5., 10., 95.), 0.);
        assert_eq!(value_to_fraction(7., 5., 5.), 0.);
        // A value that was snapped to a position maps back onto the same one.
        let v = position_to_value(0.62, 10., 95., 1.);
        assert_eq!(position_to_value(value_to_fraction(v, 10., 95.), 10., 95., 1.), v);
    }

    #[test]
    fn keys_step_page_and_jump_within_the_range() {
        let k = |key: &str, v: f32| key_value(key, v, 10., 95., 1.);
        assert_eq!(k("left", 70.), Some(69.));
        assert_eq!(k("down", 70.), Some(69.));
        assert_eq!(k("right", 70.), Some(71.));
        assert_eq!(k("up", 70.), Some(71.));
        assert_eq!(k("pagedown", 70.), Some(60.));
        assert_eq!(k("pageup", 70.), Some(80.));
        assert_eq!(k("home", 70.), Some(10.));
        assert_eq!(k("end", 70.), Some(95.));
        // Never past the ends.
        assert_eq!(k("left", 10.), Some(10.));
        assert_eq!(k("pageup", 90.), Some(95.));
        assert_eq!(k("pagedown", 15.), Some(10.));
        // Keys that are not ours are left alone.
        assert_eq!(k("a", 70.), None);
        assert_eq!(k("tab", 70.), None);
        // A value between steps lands on the grid.
        assert_eq!(key_value("right", 52.3, 10., 95., 5.), Some(55.));
    }

    #[test]
    fn values_read_as_plain_numbers() {
        assert_eq!(format_value(70., 1.), "70");
        assert_eq!(format_value(0.3, 0.1), "0.3");
        assert_eq!(format_value(0.25, 0.05), "0.25");
    }
}
