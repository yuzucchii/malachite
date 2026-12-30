use std::cell::RefCell;
use std::rc::Rc;

use gpui::{Modifiers, TestAppContext, VisualTestContext};

use super::*;

struct Far {
    sent: Rc<RefCell<Vec<Command>>>,
    state: watch::Sender<State>,
    frames: watch::Sender<Option<Frame>>,
}

fn open(cx: &mut TestAppContext, saved: Value) -> (Entity<SimulatorWidget>, Far, &mut VisualTestContext) {
    cx.update(mlc_ui_kit::init);
    let sent = Rc::new(RefCell::new(Vec::new()));
    let (state, state_rx) = watch::channel(State::default());
    let (frames, frames_rx) = watch::channel(None);
    let log = sent.clone();
    let link = Link { send: Box::new(move |c| log.borrow_mut().push(c)), state: state_rx, frames: frames_rx };
    let (widget, cx) = cx.add_window_view(|window, cx| SimulatorWidget::new(link, saved, window, cx));
    cx.simulate_resize(size(px(500.), px(800.)));
    (widget, Far { sent, state, frames }, cx)
}

fn device(udid: &str, name: &str, state: DeviceState) -> Device {
    Device { udid: udid.into(), name: name.into(), device_type: name.into(), runtime: "iOS 27.2".into(), family: Family::Phone, state }
}

fn live(far: &Far) {
    let mut jpeg = Vec::new();
    image::RgbImage::from_pixel(40, 87, image::Rgb([10, 20, 30]))
        .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
        .unwrap();
    far.state.send_replace(State {
        devices: vec![device("a", "iPhone 14", DeviceState::Shutdown), device("b", "iPhone 17 Pro", DeviceState::Booted)],
        status: Status::Live,
        ..State::default()
    });
    far.frames.send_replace(Some(Frame { udid: "b".into(), jpeg: jpeg.into(), number: 1 }));
}

#[gpui::test]
fn the_booted_device_is_watched_and_saved(cx: &mut TestAppContext) {
    let (widget, far, cx) = open(cx, json!(null));
    live(&far);
    cx.run_until_parked();
    assert_eq!(*far.sent.borrow(), vec![Command::Watch(Some("b".into()))]);
    widget.read_with(cx, |w, cx| {
        assert_eq!(w.save_state(cx), json!({"udid": "b"}));
        assert!(w.picture.is_some() && w.line().is_none());
    });
}

#[gpui::test]
fn a_saved_device_that_is_down_is_not_watched(cx: &mut TestAppContext) {
    let (widget, far, cx) = open(cx, json!({"udid": "a"}));
    live(&far);
    cx.run_until_parked();
    assert!(far.sent.borrow().is_empty());
    widget.read_with(cx, |w, _| {
        assert!(w.picture.is_none(), "another device's frame is not shown");
        assert_eq!(w.line(), Some(("iPhone 14 is shut down.".into(), false)));
    });
}

#[gpui::test]
fn a_drag_that_leaves_the_screen_still_lifts(cx: &mut TestAppContext) {
    let (_, far, cx) = open(cx, json!(null));
    live(&far);
    cx.run_until_parked();
    far.sent.borrow_mut().clear();
    let screen = cx.debug_bounds("sim-screen").unwrap();
    cx.simulate_mouse_down(screen.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(point(px(1.), px(1.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(px(1.), px(1.)), MouseButton::Left, Modifiers::default());
    let sent = far.sent.borrow().clone();
    assert!(matches!(sent[0], Command::Touch { down: true, x, y } if (x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01), "{sent:?}");
    assert_eq!(sent[1], Command::Touch { x: 0.0, y: 0.0, down: true });
    assert_eq!(sent[2..], [Command::Touch { x: 0.0, y: 0.0, down: false }]);
}

fn wheel(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>, by: f32) {
    cx.simulate_event(ScrollEvent { position: at, delta: gpui::ScrollDelta::Pixels(point(px(0.), px(by))), ..Default::default() });
}

#[gpui::test]
fn the_wheel_moves_one_finger_and_keys_go_to_the_focused_screen(cx: &mut TestAppContext) {
    let (_, far, cx) = open(cx, json!(null));
    live(&far);
    cx.run_until_parked();
    let screen = cx.debug_bounds("sim-screen").unwrap();
    far.sent.borrow_mut().clear();
    for _ in 0..3 {
        wheel(cx, screen.center(), -20.0);
    }
    cx.executor().advance_clock(SCROLL_SILENCE * 2);
    cx.run_until_parked();
    let sent = far.sent.borrow().clone();
    // Down once, moved upwards step by step, held still, lifted there: never a swipe.
    let touches: Vec<(f32, bool)> =
        sent.iter().map(|c| match c { Command::Touch { y, down, .. } => (*y, *down), other => panic!("{other:?}") }).collect();
    assert_eq!(touches.len(), 6, "{touches:?}");
    assert!(touches[..5].iter().all(|t| t.1) && !touches[5].1, "{touches:?}");
    assert!(touches[0].0 > touches[1].0 && touches[1].0 > touches[2].0 && touches[2].0 > touches[3].0, "{touches:?}");
    assert_eq!((touches[3].0, touches[3].0), (touches[4].0, touches[5].0));
    far.sent.borrow_mut().clear();
    cx.simulate_click(screen.center(), Modifiers::default());
    far.sent.borrow_mut().clear();
    cx.simulate_keystrokes("a enter cmd-k");
    assert_eq!(*far.sent.borrow(), vec![Command::Text("a".into()), Command::Key(0x28)]);
}

#[gpui::test]
fn a_nudge_of_the_wheel_is_not_a_tap(cx: &mut TestAppContext) {
    let (_, far, cx) = open(cx, json!(null));
    live(&far);
    cx.run_until_parked();
    let screen = cx.debug_bounds("sim-screen").unwrap();
    far.sent.borrow_mut().clear();
    wheel(cx, screen.center(), -3.0);
    cx.executor().advance_clock(SCROLL_SILENCE * 2);
    cx.run_until_parked();
    assert!(far.sent.borrow().is_empty(), "{:?}", far.sent.borrow());
}

#[gpui::test]
fn boot_is_followed_by_a_watch_only_once_the_list_says_booting(cx: &mut TestAppContext) {
    let (widget, far, cx) = open(cx, json!(null));
    let listed = |state| State { devices: vec![device("a", "iPhone 14", state)], ..State::default() };
    far.state.send_replace(listed(DeviceState::Shutdown));
    cx.run_until_parked();
    widget.update(cx, |w, _| w.boot());
    assert_eq!(*far.sent.borrow(), vec![Command::Boot("a".into())]);
    widget.read_with(cx, |w, _| assert_eq!(w.line(), Some(("Booting iPhone 14…".into(), false))));
    far.sent.borrow_mut().clear();
    far.state.send_replace(listed(DeviceState::Booting));
    cx.run_until_parked();
    assert_eq!(*far.sent.borrow(), vec![Command::Watch(Some("a".into()))]);
}

#[gpui::test]
fn a_screen_that_is_not_live_takes_no_input(cx: &mut TestAppContext) {
    let (_, far, cx) = open(cx, json!(null));
    far.state.send_replace(State { devices: vec![device("a", "iPhone 14", DeviceState::Booted)], status: Status::Connecting, ..State::default() });
    cx.run_until_parked();
    far.sent.borrow_mut().clear();
    let screen = cx.debug_bounds("sim-screen").unwrap();
    cx.simulate_click(screen.center(), Modifiers::default());
    cx.simulate_keystrokes("a");
    assert!(far.sent.borrow().is_empty(), "{:?}", far.sent.borrow());
}

/// The devices, Boot or Lock, Home and Shut down are in the pane header.
#[gpui::test]
fn the_header_has_every_control(cx: &mut TestAppContext) {
    let (widget, far, cx) = open(cx, json!(null));
    let controls = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let controls = cx.update(|_, cx| SimulatorWidget::controls(&widget, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let press = |cx: &mut VisualTestContext, id: &str| {
        let run = controls(cx).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        cx.update(|window, cx| run(window, cx));
        cx.run_until_parked();
    };
    assert!(controls(cx).run("sim-boot").is_none(), "there is no device yet");
    live(&far);
    assert_eq!(controls(cx).context.as_deref(), Some("iPhone 17 Pro · iOS 27.2"));
    far.sent.borrow_mut().clear();
    press(cx, "sim-home");
    press(cx, "sim-lock");
    press(cx, "sim-shutdown");
    let sent = [Command::Press(DeviceButton::Home), Command::Press(DeviceButton::Lock), Command::Shutdown("b".into())];
    assert_eq!(*far.sent.borrow(), sent);
    far.sent.borrow_mut().clear();
    press(cx, "sim-device:a");
    assert_eq!(controls(cx).context.as_deref(), Some("iPhone 14 · iOS 27.2"));
    assert!(controls(cx).run("sim-home").is_none(), "it is down");
    press(cx, "sim-boot");
    assert_eq!(*far.sent.borrow(), vec![Command::Watch(None), Command::Boot("a".into())]);
}
