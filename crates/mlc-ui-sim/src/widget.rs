//! The widget: one [`mlc_sim::Session`] and the device with its live screen. The devices and the buttons are in the pane header.

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Bounds, Context, Corners, DispatchPhase, Entity, FocusHandle, Hitbox, HitboxBehavior, Hsla, ImageFrame, KeyDownEvent, Keystroke,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, RenderImage, ScrollEvent, SharedString,
    Task, WeakEntity, Window, canvas, div, point, prelude::*, px, rgb, size,
};
use mlc_sim::shape::{self, Shape};
use mlc_sim::{Button as DeviceButton, Command, Device, DeviceState, Family, Frame, Session, State, Status};
use mlc_ui_kit::{Button, ButtonSize, icons, layout, select};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::{MenuChoice, MenuGroup, Widget, WidgetAction, WidgetControls};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::geometry::{self, Rect};

/// The wheel's finger is lifted after this much silence. It has been still that long, so iOS does not take it for a flick.
const SCROLL_SILENCE: Duration = Duration::from_millis(100);
/// The session lists by itself only while it watches or boots: otherwise it is asked this often, so that a device booted
/// in Xcode shows up.
const LIST_EVERY: Duration = Duration::from_secs(3);

/// The widget's end of a session. Tests make one from channels of their own.
pub struct Link {
    pub send: Box<dyn Fn(Command)>,
    pub state: watch::Receiver<State>,
    pub frames: watch::Receiver<Option<Frame>>,
}

impl Link {
    /// A session of its own, dropped (and so stopped) with the widget.
    pub fn start() -> Self {
        let session = Session::start();
        let (state, frames) = (session.state(), session.frames());
        Self { send: Box::new(move |command| session.send(command)), state, frames }
    }
}

/// The finger that the wheel moves: down once, moved with every step, lifted when the wheel is quiet.
struct Wheel {
    /// The pointer when the scrolling began (0..=1).
    origin: (f32, f32),
    /// Where the finger is, once it is down.
    finger: Option<(f32, f32)>,
    /// Travel the finger has not made yet.
    travel: (f32, f32),
    _end: Task<()>,
}

pub struct SimulatorWidget {
    send: Box<dyn Fn(Command)>,
    state: State,
    /// The session's thread ended: nothing more will come.
    stopped: bool,
    /// The device this widget is about (saved).
    chosen: Option<String>,
    /// What the session was last told to watch.
    requested: Option<String>,
    picture: Option<(String, Arc<RenderImage>)>,
    unreadable: bool,
    /// Told to boot, and the list does not say so yet.
    booting: Option<String>,
    /// The finger is down, last sent here.
    touch: Option<(f32, f32)>,
    wheel: Option<Wheel>,
    /// Focus of the screen: keys go to the device only while it has this.
    focus: FocusHandle,
    _state_task: Task<()>,
    _frame_task: Task<()>,
    _list_task: Task<()>,
}

impl SimulatorWidget {
    pub fn new(link: Link, saved: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Link { send, mut state, mut frames } = link;

        let state_task = cx.spawn(async move |this, cx| {
            loop {
                let now = state.borrow_and_update().clone();
                if this.update(cx, |this, cx| this.apply(now, cx)).is_err() {
                    return;
                }
                if state.changed().await.is_err() {
                    break;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.stopped = true;
                this.lift();
                this.clear_picture(cx);
                cx.notify();
            });
        });
        let frame_task = cx.spawn(async move |this, cx| {
            loop {
                let frame = frames.borrow_and_update().clone();
                if let Some(frame) = frame {
                    let udid = frame.udid.clone();
                    let decoded = cx.background_spawn(async move { decode(&frame.jpeg) }).await;
                    if this.update(cx, |this, cx| this.show(udid, decoded, cx)).is_err() {
                        return;
                    }
                }
                // Only the newest frame is kept: what came while decoding is skipped.
                if frames.changed().await.is_err() {
                    return;
                }
            }
        });
        let list_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIST_EVERY).await;
                let ask = this.update(cx, |this, _| {
                    if this.requested.is_none() && !this.stopped {
                        (this.send)(Command::Refresh);
                    }
                });
                if ask.is_err() {
                    return;
                }
            }
        });
        cx.on_release(|this, cx| {
            this.lift();
            this.clear_picture(cx);
        })
        .detach();
        Self {
            send,
            state: State::default(),
            stopped: false,
            chosen: saved.get("udid").and_then(Value::as_str).map(str::to_owned),
            requested: None,
            picture: None,
            unreadable: false,
            booting: None,
            touch: None,
            wheel: None,
            focus: cx.focus_handle(),
            _state_task: state_task,
            _frame_task: frame_task,
            _list_task: list_task,
        }
    }

    fn device(&self) -> Option<&Device> {
        let udid = self.chosen.as_deref()?;
        self.state.devices.iter().find(|d| d.udid == udid)
    }

    fn apply(&mut self, state: State, cx: &mut Context<Self>) {
        if state == self.state {
            return;
        }
        let failed = state.error.is_some() && state.error != self.state.error;
        self.state = state;
        if failed || self.state.devices.iter().any(|d| Some(&d.udid) == self.booting.as_ref() && d.state != DeviceState::Shutdown) {
            self.booting = None;
        }
        if !self.state.devices.is_empty() && self.device().is_none() {
            self.chosen = sorted(&self.state.devices).first().map(|d| d.udid.clone());
        }

        self.watch_chosen();
        if !matches!(self.state.status, Status::Live) {
            self.lift();
        }
        if matches!(self.state.status, Status::Idle | Status::Failed(_) | Status::NoCompanion | Status::NoXcode(_))
            || self.picture.as_ref().is_some_and(|(udid, _)| Some(udid) != self.requested.as_ref())
        {
            self.clear_picture(cx);
        }
        cx.notify();
    }

    fn choose(&mut self, udid: String, cx: &mut Context<Self>) {
        self.lift();
        self.chosen = Some(udid);
        self.clear_picture(cx);
        self.watch_chosen();
        cx.notify();
    }

    /// Tells the session to watch the chosen device while it is up, and to stop when it is not.
    fn watch_chosen(&mut self) {
        let wanted = self
            .device()
            .filter(|d| matches!(d.state, DeviceState::Booted | DeviceState::Booting))
            .map(|d| d.udid.clone());
        if wanted != self.requested {
            // No finger stays down on the screen that is left.
            self.lift();
            self.end_wheel();
            (self.send)(Command::Watch(wanted.clone()));
            self.requested = wanted;
        }
    }

    fn show(&mut self, udid: String, decoded: Result<Arc<RenderImage>, String>, cx: &mut Context<Self>) {
        // A late frame of the device watched before.
        if self.requested.as_deref() != Some(udid.as_str()) {
            return;
        }
        match decoded {
            Ok(image) => {
                self.unreadable = false;
                if let Some((_, old)) = self.picture.replace((udid, image)) {
                    cx.drop_image(old, None);
                }
            }
            Err(error) => {
                if !self.unreadable {
                    tracing::warn!("simulator frame: {error}");
                }
                self.unreadable = true;
            }
        }
        cx.notify();
    }

    fn clear_picture(&mut self, cx: &mut gpui::App) {
        self.unreadable = false;
        if let Some((_, image)) = self.picture.take() {
            cx.drop_image(image, None);
        }
    }

    /// The watch starts when the list says that the device is booting.
    fn boot(&mut self) {
        let Some(udid) = self.device().map(|d| d.udid.clone()) else { return };
        (self.send)(Command::Boot(udid.clone()));
        self.booting = Some(udid);
    }

    fn can_boot(&self) -> bool {
        self.device().is_some_and(|d| d.state == DeviceState::Shutdown) && self.booting != self.chosen
    }

    fn booted(&self) -> bool {
        self.device().is_some_and(|d| d.state == DeviceState::Booted)
    }

    fn shut_down(&mut self) {
        let Some(udid) = self.device().map(|d| d.udid.clone()) else { return };
        self.lift();
        (self.send)(Command::Shutdown(udid));
    }

    /// Only a live screen takes input: the session calls anything else an error.
    fn live(&self) -> bool {
        self.state.status == Status::Live
    }

    fn retry(&mut self) {
        (self.send)(Command::Refresh);
        if self.requested.take().is_some() {
            (self.send)(Command::Watch(None));
        }
        self.watch_chosen();
    }

    fn touch_down(&mut self, at: (f32, f32)) {
        if !self.live() {
            return;
        }
        self.end_wheel();
        self.touch = Some(at);
        (self.send)(Command::Touch { x: at.0, y: at.1, down: true });
    }

    fn touch_move(&mut self, at: (f32, f32)) {
        if self.touch.is_some_and(|last| last != at) {
            self.touch_down(at);
        }
    }

    /// Lifts the finger where it was last, if it is down.
    fn lift(&mut self) {
        if let Some((x, y)) = self.touch.take() {
            (self.send)(Command::Touch { x, y, down: false });
        }
    }

    fn scrolled(&mut self, at: (f32, f32), delta: (f32, f32), cx: &mut Context<Self>) {
        // One finger at a time: the pointer's drag wins.
        if !self.live() || self.touch.is_some() {
            return;
        }
        let screen = self.state.screen_pt.unwrap_or((400.0, 800.0));
        let end = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SCROLL_SILENCE).await;
            _ = this.update(cx, |this, _| this.end_wheel());
        });
        let wheel = self.wheel.get_or_insert_with(|| Wheel { origin: at, finger: None, travel: (0.0, 0.0), _end: Task::ready(()) });
        wheel._end = end;
        wheel.travel = (wheel.travel.0 + delta.0, wheel.travel.1 + delta.1);
        let from = match wheel.finger {
            Some(finger) => finger,
            // Too little to be a scroll yet: iOS would take so short a touch for a tap.
            None if geometry::is_tap(wheel.travel, screen) => return,
            None => {
                let start = geometry::wheel_start(wheel.origin, wheel.travel);
                (self.send)(Command::Touch { x: start.0, y: start.1, down: true });
                start
            }
        };
        let wanted = (from.0 + wheel.travel.0, from.1 + wheel.travel.1);
        let to = geometry::on_screen(wanted);
        wheel.travel = (0.0, 0.0);
        (self.send)(Command::Touch { x: to.0, y: to.1, down: true });
        if to == wanted {
            wheel.finger = Some(to);
        } else {
            // It ran out of screen: lifted here, and put down again by the next steps.
            (self.send)(Command::Touch { x: to.0, y: to.1, down: false });
            wheel.finger = None;
        }
    }

    /// Lifts the wheel's finger, if it is down: still first, then up, so that the screen does not coast on.
    fn end_wheel(&mut self) {
        if let Some((x, y)) = self.wheel.take().and_then(|w| w.finger) {
            (self.send)(Command::Touch { x, y, down: true });
            (self.send)(Command::Touch { x, y, down: false });
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(command) = key_command(&event.keystroke).filter(|_| self.live()) {
            (self.send)(command);
            cx.stop_propagation();
        }
    }

    /// The line under the device, and whether it offers "Try again".
    fn line(&self) -> Option<(String, bool)> {
        if self.stopped {
            return Some(("The simulator session stopped. Close this view and open it again.".into(), false));
        }
        let name = self.device().map(|d| d.name.as_str());
        Some(match (&self.state.status, self.device().map(|d| d.state)) {
            (Status::NoXcode(why), _) => (format!("Xcode's simulator is not available: {why}"), true),
            (Status::NoCompanion, _) => ("For the live screen, install: brew install facebook/fb/idb-companion".into(), true),
            (Status::Failed(why), _) => (why.clone(), true),
            _ if self.state.error.is_some() => (self.state.error.clone().unwrap_or_default(), false),
            (_, None) => ("No iPhone or iPad simulator yet. Make one in Xcode: Window, Devices and Simulators.".into(), true),
            (_, Some(DeviceState::Shutdown)) if self.booting.is_some() && self.booting == self.chosen => {
                (format!("Booting {}…", name.unwrap_or_default()), false)
            }
            (_, Some(DeviceState::Shutdown)) => (format!("{} is shut down.", name.unwrap_or_default()), false),
            (_, Some(DeviceState::ShuttingDown)) => (format!("Shutting down {}…", name.unwrap_or_default()), false),
            (Status::Booting, _) | (_, Some(DeviceState::Booting)) => (format!("Booting {}…", name.unwrap_or_default()), false),
            _ if self.unreadable => ("The picture from the simulator could not be read.".into(), true),
            (Status::Live, _) if self.picture.is_some() => return None,
            _ => ("Connecting to the screen…".into(), false),
        })
    }
}

/// Booted first, then iPhones before iPads, then by name and system.
fn sorted(devices: &[Device]) -> Vec<&Device> {
    let mut all: Vec<&Device> = devices.iter().collect();
    all.sort_by_key(|d| (d.state != DeviceState::Booted, d.family == Family::Pad, d.name.clone(), d.runtime.clone()));
    all
}

/// What a key pressed on the screen sends; `None` leaves it to the app (every Command and Control chord).
fn key_command(key: &Keystroke) -> Option<Command> {
    if key.modifiers.platform || key.modifiers.control || key.modifiers.function && key.key.len() == 1 {
        return None;
    }
    let usage = match key.key.as_str() {
        "enter" => 0x28,
        "escape" => 0x29,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "space" => return Some(Command::Text(" ".into())),
        _ => {
            let text = key.key_char.as_deref()?;
            let printable = !text.is_empty() && !text.chars().any(|c| c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c));
            return printable.then(|| Command::Text(text.to_owned()));
        }
    };
    Some(Command::Key(usage))
}

/// A JPEG as the BGRA picture GPUI draws.
fn decode(jpeg: &[u8]) -> Result<Arc<RenderImage>, String> {
    let mut pixels = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).map_err(|e| e.to_string())?.into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let (width, height) = pixels.dimensions();
    let frame = ImageFrame::from_bgra(width, height, pixels.into_raw(), Duration::ZERO).map_err(|e| e.to_string())?;
    Ok(Arc::new(RenderImage::from_frames([frame])))
}

fn bounds(origin: Point<Pixels>, r: Rect) -> Bounds<Pixels> {
    Bounds { origin: origin + point(px(r.x), px(r.y)), size: size(px(r.w), px(r.h)) }
}

/// An absolutely placed box.
fn at(r: Rect, radius: f32, color: impl Into<Hsla>) -> gpui::Div {
    div().absolute().left(px(r.x)).top(px(r.y)).w(px(r.w)).h(px(r.h)).rounded(px(radius)).bg(color.into())
}

/// The device drawn into `area`. Its colours are the hardware's, not the theme's.
fn device_view(
    this: WeakEntity<SimulatorWidget>,
    shape: Shape,
    buttons: &[shape::EdgeButton],
    screen: (f32, f32),
    picture: Option<Arc<RenderImage>>,
    focus: FocusHandle,
    area: (f32, f32),
) -> gpui::Div {
    let l = geometry::fit(&shape, buttons, screen, area);
    let s = l.screen;
    let rim = (l.scale * 6.0).max(1.0);
    let body = l.body;
    let glass = Rect { x: body.x + rim, y: body.y + rim, w: body.w - 2.0 * rim, h: body.h - 2.0 * rim };
    let mut root = div().relative().size_full();
    for b in &l.buttons {
        root = root.child(at(*b, l.scale * 2.0, rgb(0x4a4a4e)));
    }
    root = root
        .child(at(body, l.body_radius, rgb(0x4a4a4e)))
        .child(at(glass, (l.body_radius - rim).max(0.0), rgb(0x0b0b0c)))
        .child(at(s, l.screen_radius, rgb(0x000000)).debug_selector(|| "sim-screen".into()));
    let radius = px(l.screen_radius);
    let target = this.clone();
    // Paints the picture and hears the pointer. The listeners are the window's, so a drag that leaves the screen (or the
    // pane) is still followed to its lift.
    let surface = canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |area, hitbox: Hitbox, window, _| {
            if let Some(image) = picture {
                // The hitbox and the picture are the screen's own rectangle.
                if let Err(error) = window.paint_image(area, area, Corners::all(radius), image, 0, false) {
                    tracing::warn!("simulator picture: {error}");
                }
            }
            let screen = bounds(area.origin, Rect { x: 0.0, y: 0.0, w: s.w, h: s.h });
            let part = move |p: Point<Pixels>| {
                let r = Rect { x: screen.origin.x.into(), y: screen.origin.y.into(), w: s.w, h: s.h };
                geometry::normalized(r, p.x.into(), p.y.into())
            };
            let (this, hit, focus_on_press) = (target.clone(), hitbox.clone(), focus.clone());
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && e.button == MouseButton::Left && hit.is_hovered(window) {
                    window.focus(&focus_on_press, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                    _ = this.update(cx, |this, _| this.touch_down(part(e.position)));
                }
            });
            let this = target.clone();
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    _ = this.update(cx, |this, _| match e.pressed_button {
                        Some(MouseButton::Left) => this.touch_move(part(e.position)),
                        _ => this.lift(),
                    });
                }
            });
            let this = target.clone();
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                    _ = this.update(cx, |this, _| {
                        this.touch_move(part(e.position));
                        this.lift();
                    });
                }
            });
            let this = target.clone();
            window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    cx.stop_propagation();
                    let moved = e.delta.pixel_delta(px(20.));
                    let delta = (f32::from(moved.x) / s.w, f32::from(moved.y) / s.h);
                    _ = this.update(cx, |this, cx| this.scrolled(part(e.position), delta, cx));
                }
            });
        },
    )
    .absolute()
    .left(px(s.x))
    .top(px(s.y))
    .w(px(s.w))
    .h(px(s.h));
    root = root.child(surface);
    if let Some(c) = l.cutout {
        let radius = c.w.min(c.h) * if l.notch { 0.6 } else { 0.5 };
        let mut cut = at(c, radius, rgb(0x000000));
        if l.notch {
            // Square against the edge of the screen it hangs from.
            cut = if c.w > c.h { cut.rounded_t(px(0.)) } else { cut.rounded_l(px(0.)) };
        }
        root = root.child(cut);
    }
    if let Some(home) = l.home {
        root = root.child(at(home, home.w / 2.0, rgb(0x0b0b0c)).border_1().border_color(rgb(0x55555a)));
    }
    root
}

impl Render for SimulatorWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (background, text, muted, gap) = (theme.colors.background, theme.colors.text, theme.colors.text_muted, theme.metrics.gap_sm);
        let text_size = theme.metrics.text_sm;
        let device = self.device();
        let this = cx.weak_entity();
        let button = |id: &'static str, label: &'static str, run: fn(&mut SimulatorWidget)| {
            let this = this.clone();
            Button::subtle(id, label).size(ButtonSize::Sm).on_click(move |_, _, cx| {
                _ = this.update(cx, |this, cx| {
                    run(this);
                    cx.notify();
                });
            })
        };

        let device_type = device.map(|d| d.device_type.clone()).unwrap_or_default();
        let shape = shape::for_device_type(&device_type);
        let buttons = shape::edge_buttons(&device_type);
        let picture = self.picture.as_ref().map(|(_, image)| image.clone());
        // Turned as the picture is; its size in points from the companion, else from the table.
        let mut screen = self.state.screen_pt.filter(|_| picture.is_some()).unwrap_or(shape.screen);
        if let Some(image) = &picture {
            let pixels = image.size(0);
            if (pixels.width.0 > pixels.height.0) != (screen.0 > screen.1) {
                screen = (screen.1, screen.0);
            }
        }
        let can_boot = self.can_boot();
        let line = self.line().map(|(words, retry)| {
            layout::row()
                .flex_none()
                .justify_center()
                .gap(gap)
                .text_size(text_size)
                .text_color(muted)
                .child(div().min_w_0().child(select::words("sim-line", SharedString::from(words))))
                .when(retry, |d| d.child(div().flex_none().child(button("sim-retry", "Try again", SimulatorWidget::retry))))
                // The one thing to do about a device that is down.
                .when(can_boot && !retry, |d| d.child(div().flex_none().child(button("sim-boot-here", "Boot it", SimulatorWidget::boot))))
        });
        let focus = self.focus.clone();
        let weak = this.clone();
        let stage = div()
            .id("sim-stage")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(
                layout::responsive(move |area, _, _| {
                    device_view(weak, shape, &buttons, screen, picture, focus, (area.width.into(), area.height.into()))
                })
                .size_full(),
            );
        layout::column()
            .size_full()
            .p(gap)
            .gap(gap)
            .bg(background)
            .text_color(text)
            .child(stage)
            .children(line)
    }
}

impl Widget for SimulatorWidget {
    fn kind(&self) -> SharedString {
        crate::KIND.into()
    }

    fn title(&self, _: &gpui::App) -> SharedString {
        "Simulator".into()
    }

    fn icon(&self, _: &gpui::App) -> Option<SharedString> {
        Some(crate::ICON.into())
    }

    fn save_state(&self, _: &gpui::App) -> Value {
        json!({ "udid": self.chosen })
    }

    fn focus_handle(&self, _: &gpui::App) -> Option<FocusHandle> {
        Some(self.focus.clone())
    }

    /// The device and its state; Home and Boot (or Lock) as buttons, the devices and the rest in the menu.
    fn controls(this: &Entity<Self>, cx: &gpui::App) -> WidgetControls {
        let me = this.read(cx);
        let live = me.booted() && me.live();
        let down = me.device().is_none_or(|d| d.state == DeviceState::Shutdown);
        // What a button does, and the header with it.
        let run = |f: fn(&mut SimulatorWidget)| {
            WidgetControls::on(this, move |this, _, cx| {
                f(this);
                cx.notify();
            })
        };
        let home = WidgetAction::new("sim-home", crate::HOME, "Home", run(|this| (this.send)(Command::Press(DeviceButton::Home))));
        let power = if down {
            WidgetAction::new("sim-boot", icons::PLAY, "Boot", run(SimulatorWidget::boot)).disabled(!me.can_boot())
        } else {
            WidgetAction::new("sim-lock", icons::LOCK, "Lock", run(|this| (this.send)(Command::Press(DeviceButton::Lock)))).disabled(!live)
        };
        let devices: Vec<MenuChoice> = sorted(&me.state.devices)
            .into_iter()
            .map(|d| {
                let udid = d.udid.clone();
                let label = format!("{} · {}{}", d.name, d.runtime, if d.state == DeviceState::Booted { " · booted" } else { "" });
                let choose = WidgetControls::on(this, move |this, _, cx| this.choose(udid.clone(), cx));
                MenuChoice::choose(format!("sim-device:{}", d.udid), label, me.chosen.as_ref() == Some(&d.udid), choose)
            })
            .collect();
        let mut menu = Vec::new();
        if !devices.is_empty() {
            menu.push(MenuGroup::new("Device", devices));
        }
        menu.push(MenuGroup::new(
            "",
            vec![
                MenuChoice::act("sim-shutdown", crate::POWER, "Shut down", run(SimulatorWidget::shut_down)).disabled(!me.booted()),
                MenuChoice::act("sim-refresh", icons::REFRESH, "Look for devices again", run(SimulatorWidget::retry)),
            ],
        ));
        let context = me.device().map(|d| format!("{} · {}", d.name, d.runtime).into());
        WidgetControls { context, actions: vec![power, home.disabled(!live)], menu }
    }
}

#[cfg(test)]
mod tests;
