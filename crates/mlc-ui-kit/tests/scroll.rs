//! Scroll arbitration, end to end through GPUI's input path: `simulate_event(ScrollEvent)` into real windows with
//! the virtual clock.
#![allow(dead_code)] // scaffolding: the module is included by path until it is public (removed when it is)

#[path = "../src/scroll.rs"]
mod scroll;

use std::{cell::RefCell, rc::Rc, time::Duration};

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, Modifiers, Pixels, Point, Render, ScrollDelta, ScrollEvent, ScrollHandle,
    TestAppContext, TouchPhase, VisualTestContext, Window, div, point, prelude::*, px,
};
use scroll::{ScrollExt, LATCH_GAP};

/// A window whose content is whatever the closure builds each frame.
struct Scene {
    build: Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>,
}

impl Render for Scene {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        (self.build)(window, cx)
    }
}

fn open(cx: &mut TestAppContext, build: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) -> (Entity<Scene>, &mut VisualTestContext) {
    let (scene, cx) = cx.add_window_view(|_, _| Scene { build: Rc::new(build) });
    cx.run_until_parked();
    (scene, cx)
}

fn event(x: f32, y: f32, dx: f32, dy: f32, phase: TouchPhase) -> ScrollEvent {
    ScrollEvent {
        position: point(px(x), px(y)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        modifiers: Modifiers::none(),
        touch_phase: phase,
        ..Default::default()
    }
}

/// A vertical wheel step at (x, y).
fn wheel(x: f32, y: f32, dy: f32) -> ScrollEvent {
    event(x, y, 0., dy, TouchPhase::Moved)
}

fn y(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().y)
}

fn x(handle: &ScrollHandle) -> f32 {
    f32::from(handle.offset().x)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// outer (300x300, content: 50 + inner 100 + 800) containing inner (100 tall, content 500).
fn nested(outer: ScrollHandle, inner: ScrollHandle) -> impl Fn(&mut Window, &mut App) -> AnyElement {
    move |_, _| {
        div()
            .size(px(300.))
            .child(
                div()
                    .size(px(300.))
                    .scroll_y("outer")
                    .track_scroll(&outer)
                    .child(div().h(px(50.)))
                    .child(div().w_full().h(px(100.)).scroll_y("inner").track_scroll(&inner).child(div().h(px(500.))))
                    .child(div().h(px(800.))),
            )
            .into_any_element()
    }
}

#[gpui::test]
fn the_inner_container_moves_and_the_outer_does_not(cx: &mut TestAppContext) {
    let (outer, inner) = (ScrollHandle::new(), ScrollHandle::new());
    let (_, cx) = open(cx, nested(outer.clone(), inner.clone()));
    cx.simulate_event(wheel(10., 100., -30.));
    assert_eq!(y(&inner), -30.);
    assert_eq!(y(&outer), 0.);
}
