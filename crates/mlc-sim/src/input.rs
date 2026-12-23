//! Touch and keys, in the order they were sent. A finger that is down keeps one `hid` call open, so that the
//! device sees it move; everything else is a call of its own.
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::companion::Client;
use crate::keys::{self, Layout};
use crate::{Button, Command, idb, simctl};

struct Gesture {
    events: mpsc::Sender<idb::HidEvent>,
    call: JoinHandle<Result<(), tonic::Status>>,
}

fn press(action: idb::Action, direction: i32) -> idb::HidEvent {
    idb::HidEvent { event: Some(idb::Event::Press(idb::Press { action: Some(idb::PressAction { action: Some(action) }), direction })) }
}

fn tap(action: idb::Action) -> Vec<idb::HidEvent> {
    vec![press(action.clone(), idb::DOWN), press(action, idb::UP)]
}

/// `keycode` pressed and released, with `held` down around it.
fn chord(held: Option<u64>, keycode: u64) -> Vec<idb::HidEvent> {
    let key = |keycode| idb::Action::Key(idb::Key { keycode });
    let mut events = tap(key(keycode));
    if let Some(held) = held {
        events.insert(0, press(key(held), idb::DOWN));
        events.push(press(key(held), idb::UP));
    }
    events
}

/// The events of a command, on a screen of `screen` points.
fn events(command: &Command, screen: (f32, f32)) -> Vec<idb::HidEvent> {
    let point = |(x, y): (f32, f32)| idb::Point {
        x: f64::from(x.clamp(0.0, 1.0) * screen.0),
        y: f64::from(y.clamp(0.0, 1.0) * screen.1),
    };
    match command {
        Command::Touch { x, y, down } => {
            let touch = idb::Action::Touch(idb::Touch { point: Some(point((*x, *y))) });
            vec![press(touch, if *down { idb::DOWN } else { idb::UP })]
        }
        Command::Swipe { from, to, seconds } => vec![idb::HidEvent {
            event: Some(idb::Event::Swipe(idb::Swipe {
                start: Some(point(*from)),
                end: Some(point(*to)),
                delta: 10.0,
                duration: f64::from(seconds.clamp(0.02, 2.0)),
            })),
        }],
        Command::Key(keycode) => tap(idb::Action::Key(idb::Key { keycode: *keycode })),
        Command::Press(button) => {
            let button = match button {
                Button::Home => 1,
                Button::Lock => 2,
                Button::Side => 3,
                Button::Siri => 4,
                Button::VolumeUp => 6,
                Button::VolumeDown => 7,
            };
            tap(idb::Action::Button(idb::HidButton { button }))
        }
        Command::Text(_) | Command::Refresh | Command::Boot(_) | Command::Shutdown(_) | Command::Watch(_) => Vec::new(),
    }
}

fn open(client: &Client) -> Gesture {
    let (events, rx) = mpsc::channel(64);
    let client = client.clone();
    Gesture { events, call: tokio::spawn(async move { client.hid(rx).await }) }
}

async fn close(gesture: Gesture) -> Result<(), String> {
    drop(gesture.events);
    match gesture.call.await {
        Ok(done) => done.map_err(|s| s.message().to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// Runs until the sender of `commands` is gone. `failed` is told what did not work.
pub(crate) async fn run(client: Client, udid: &str, screen: (f32, f32), commands: &mut mpsc::UnboundedReceiver<Command>, failed: impl Fn(String)) {
    // Asked at the first text.
    let mut layout = None;
    // The open call of a finger that is down.
    let mut held: Option<Gesture> = None;
    // Where that finger is.
    let mut at = (0.0, 0.0);
    while let Some(command) = commands.recv().await {
        let lifts = matches!(command, Command::Touch { down: false, .. });
        let downs = matches!(command, Command::Touch { down: true, .. });
        // A lift with no finger down (it went down before the screen was live) is nothing.
        if lifts && held.is_none() {
            continue;
        }
        if let Command::Touch { x, y, .. } = command {
            at = (x, y);
        }
        let events = match &command {
            Command::Text(text) => {
                if layout.is_none() {
                    match simctl::locale(udid).await {
                        Ok(locale) => layout = Some(Layout::of(&locale)),
                        Err(e) => failed(format!("the simulator's keyboard layout is unknown: {}", e.text())),
                    }
                }
                match keys::typed(text, layout.unwrap_or(Layout::Other)) {
                    Ok(strokes) => strokes.into_iter().flat_map(|(held, keycode)| chord(held, keycode)).collect(),
                    Err(c) => {
                        failed(format!("{c:?} cannot be typed with this simulator's keyboard layout"));
                        continue;
                    }
                }
            }
            other => events(other, screen),
        };
        let finger_was_down = held.is_some();
        let gesture = held.take().unwrap_or_else(|| open(&client));
        let mut broken = false;
        for event in events {
            if gesture.events.send(event).await.is_err() {
                broken = true;
                break;
            }
        }
        // While a finger is down the call stays open, keys and buttons included.
        let finger_down = downs || (finger_was_down && !lifts);
        if finger_down && !broken {
            held = Some(gesture);
        } else if let Err(e) = close(gesture).await {
            failed(format!("the input did not reach the simulator: {e}"));
        }
    }
    // Nobody is left to lift a finger that is still down.
    if let Some(gesture) = &held {
        for event in events(&Command::Touch { x: at.0, y: at.1, down: false }, screen) {
            if gesture.events.send(event).await.is_err() {
                break;
            }
        }
    }
    if let Some(gesture) = held
        && let Err(e) = close(gesture).await
    {
        failed(format!("the input did not reach the simulator: {e}"));
    }
}

