//! Scrolling with the wheel's button, as in a browser: a press on it leaves a mark, and the text scrolls toward the pointer,
//! faster the further away it is. A press without a move stays on until the next click, key or turn of the wheel; a press
//! that is dragged ends with it.
//!
//! The view keeps an [`AutoScroll`] and draws [`AutoScroll::layer`] over what scrolls. The layer takes nothing else: clicks,
//! the wheel and selecting go to what is under it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Div, HitboxBehavior, KeyDownEvent, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    ScrollEvent, Task, Window, canvas, div, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme as _;

use crate::icons;

/// This close to the mark nothing scrolls, and a press is a click.
const REST: f32 = 12.;
const TICK: Duration = Duration::from_millis(12);
/// A frame that took longer than this scrolls no further.
const LONGEST: Duration = Duration::from_millis(80);
const MARK: Pixels = px(30.);

/// Pixels per second with the pointer `away` from the mark, down positive.
fn speed(away: f32) -> f32 {
    let over = (away.abs() - REST).max(0.);
    (over.powf(1.5) * 0.9).min(12_000.).copysign(away)
}

#[derive(Default)]
struct State {
    /// Where the press was, in the window. Set while it is on.
    mark: Cell<Option<Point<Pixels>>>,
    /// The button is still down since that press.
    held: Cell<bool>,
    /// Where the layer was drawn.
    bounds: Cell<Bounds<Pixels>>,
    task: RefCell<Option<Task<()>>>,
}

/// Whether the wheel's button scrolls a view at the moment, and from where.
#[derive(Clone, Default)]
pub struct AutoScroll(Rc<State>);

impl AutoScroll {
    pub fn is_on(&self) -> bool { self.0.mark.get().is_some() }

    fn stop(&self) {
        self.0.mark.set(None);
        self.0.held.set(false);
        // Not dropped here: the task may be what calls.
        if let Some(task) = self.0.task.take() {
            task.detach();
        }
    }

    /// Goes over what scrolls, in a parent that is `relative`. `scroll` moves it by so much, down positive, and says whether
    /// it is still there to be scrolled.
    pub fn layer(&self, scroll: impl Fn(Pixels, &mut Window, &mut App) -> bool + 'static, cx: &App) -> Div {
        let c = &cx.theme().colors;
        let (state, scroll) = (self.clone(), Rc::new(scroll));
        let mark = self.0.mark.get().map(|at| {
            let at = at - self.0.bounds.get().origin;
            div()
                .debug_selector(|| "autoscroll-mark".into())
                .absolute()
                .left(at.x - MARK / 2.)
                .top(at.y - MARK / 2.)
                .size(MARK)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(c.border_strong)
                .bg(c.elevated)
                .shadow_sm()
                .font_family(icons::FONT)
                .text_size(px(10.))
                .line_height(px(10.))
                .text_color(c.text_muted)
                .child(icons::CARET_UP)
                .child(icons::CARET_DOWN)
        });
        div()
            .absolute()
            .inset_0()
            .child(
                canvas(
                    {
                        let state = state.clone();
                        move |bounds, window, _| {
                            state.0.bounds.set(bounds);
                            window.insert_hitbox(bounds, HitboxBehavior::Normal)
                        }
                    },
                    move |_, hitbox, window, _| {
                        let view = window.current_view();
                        window.on_mouse_event({
                            let state = state.clone();
                            move |ev: &MouseDownEvent, phase, window, cx| {
                                if state.is_on() {
                                    // The click that ends it does nothing else.
                                    if phase == DispatchPhase::Capture {
                                        state.stop();
                                        cx.stop_propagation();
                                        cx.notify(view);
                                    }
                                } else if phase == DispatchPhase::Bubble && ev.button == MouseButton::Middle && hitbox.is_hovered(window) {
                                    state.start(ev.position, scroll.clone(), window, cx);
                                    cx.stop_propagation();
                                    cx.notify(view);
                                }
                            }
                        });
                        if !state.is_on() {
                            return;
                        }
                        window.set_window_cursor_style(CursorStyle::ResizeUpDown);
                        window.on_mouse_event({
                            let state = state.clone();
                            move |ev: &MouseUpEvent, phase, _, cx| {
                                if phase == DispatchPhase::Capture && ev.button == MouseButton::Middle && state.0.held.replace(false) {
                                    let dragged = state.0.mark.get().is_some_and(|mark| (ev.position - mark).magnitude() > f64::from(REST));
                                    if dragged {
                                        state.stop();
                                        cx.notify(view);
                                    }
                                }
                            }
                        });
                        window.on_mouse_event({
                            let state = state.clone();
                            move |_: &ScrollEvent, phase, _, cx| {
                                if phase == DispatchPhase::Capture && state.is_on() {
                                    state.stop();
                                    cx.notify(view);
                                }
                            }
                        });
                        window.on_key_event(move |ev: &KeyDownEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture && state.is_on() {
                                state.stop();
                                cx.notify(view);
                                if ev.keystroke.key == "escape" {
                                    cx.stop_propagation();
                                }
                            }
                        });
                    },
                )
                .size_full(),
            )
            .children(mark)
    }

    fn start(&self, at: Point<Pixels>, scroll: Rc<dyn Fn(Pixels, &mut Window, &mut App) -> bool>, window: &mut Window, cx: &mut App) {
        self.0.mark.set(Some(at));
        self.0.held.set(true);
        let state = Rc::downgrade(&self.0);
        *self.0.task.borrow_mut() = Some(window.spawn(cx, async move |cx| {
            let mut last = cx.background_executor().now();
            loop {
                cx.background_executor().timer(TICK).await;
                let now = cx.background_executor().now();
                let past = now.saturating_duration_since(last).min(LONGEST);
                last = now;
                let on = cx.update(|window, cx| {
                    let Some(state) = state.upgrade().map(AutoScroll) else { return false };
                    // A press that came after this one has a task of its own.
                    let Some(mark) = state.0.mark.get().filter(|mark| *mark == at) else { return false };
                    let by = px(speed(f32::from(window.mouse_position().y - mark.y)) * past.as_secs_f32());
                    if by != px(0.) && !scroll(by, window, cx) {
                        state.stop();
                        window.refresh();
                        return false;
                    }
                    true
                });
                if !on.unwrap_or(false) {
                    break;
                }
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, ScrollHandle, TestAppContext, VisualTestContext, point};

    use super::*;
    use crate::select::scroll_handle;
    use crate::test_scene::{open, wheel, y};

    fn scene(cx: &mut TestAppContext) -> (AutoScroll, ScrollHandle, &mut VisualTestContext) {
        let (auto, handle) = (AutoScroll::default(), ScrollHandle::new());
        let (a, h) = (auto.clone(), handle.clone());
        let (_, cx) = open(cx, move |_, cx| {
            let h2 = h.clone();
            let layer = a.layer(
                move |by, window, _| {
                    scroll_handle(&h2, point(px(0.), by));
                    window.refresh();
                    true
                },
                cx,
            );
            div()
                .relative()
                .size(px(300.))
                .child(div().id("text").size_full().overflow_hidden().track_scroll(&h).child(div().h(px(5000.)).w_full()))
                .child(layer)
                .into_any_element()
        });
        (auto, handle, cx)
    }

    fn pass(cx: &mut VisualTestContext) {
        for _ in 0..20 {
            cx.executor().advance_clock(TICK);
            cx.run_until_parked();
        }
    }

    fn click(cx: &mut VisualTestContext, at: Point<Pixels>, button: MouseButton) {
        cx.simulate_mouse_down(at, button, Modifiers::none());
        cx.simulate_mouse_up(at, button, Modifiers::none());
        cx.run_until_parked();
    }

    #[test]
    fn it_is_faster_further_away_and_rests_at_the_mark() {
        assert_eq!(speed(REST).abs(), 0.);
        assert_eq!(speed(-5.).abs(), 0.);
        assert!(speed(40.) > 0. && speed(200.) > speed(40.) * 4.);
        assert_eq!(speed(-90.), -speed(90.));
    }

    #[gpui::test]
    fn a_press_stays_on_until_the_next_click(cx: &mut TestAppContext) {
        let (auto, handle, cx) = scene(cx);
        let at = point(px(150.), px(100.));
        click(cx, at, MouseButton::Middle);
        assert!(auto.is_on() && cx.debug_bounds("autoscroll-mark").is_some());
        pass(cx);
        assert_eq!(y(&handle), 0., "it waits for the pointer to leave the mark");
        cx.simulate_mouse_move(point(px(150.), px(220.)), None, Modifiers::none());
        pass(cx);
        let down = y(&handle);
        assert!(down < -20., "it goes down: {down}");
        cx.simulate_mouse_move(point(px(150.), px(20.)), None, Modifiers::none());
        pass(cx);
        assert!(y(&handle) > down, "and up");
        click(cx, at, MouseButton::Left);
        assert!(!auto.is_on() && cx.debug_bounds("autoscroll-mark").is_none());
        let rest = y(&handle);
        cx.simulate_mouse_move(point(px(150.), px(290.)), None, Modifiers::none());
        pass(cx);
        assert_eq!(y(&handle), rest);
    }

    #[gpui::test]
    fn a_drag_ends_with_the_button_and_the_wheel_ends_it_too(cx: &mut TestAppContext) {
        let (auto, handle, cx) = scene(cx);
        cx.simulate_mouse_down(point(px(150.), px(100.)), MouseButton::Middle, Modifiers::none());
        cx.simulate_mouse_move(point(px(150.), px(200.)), Some(MouseButton::Middle), Modifiers::none());
        pass(cx);
        assert!(y(&handle) < 0.);
        cx.simulate_mouse_up(point(px(150.), px(200.)), MouseButton::Middle, Modifiers::none());
        assert!(!auto.is_on());

        click(cx, point(px(150.), px(100.)), MouseButton::Middle);
        assert!(auto.is_on());
        cx.simulate_event(wheel(150., 100., -30.));
        assert!(!auto.is_on());
        click(cx, point(px(290.), px(290.)), MouseButton::Left);
        assert!(!auto.is_on(), "only the wheel's button turns it on");
    }
}
