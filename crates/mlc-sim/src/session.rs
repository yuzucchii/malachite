//! The session's thread: one tokio runtime for the list, boot and shutdown, and for the watched device.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::companion::{self, Companion};
use crate::{Command, DeviceState, Frame, State, Status, idb, input, minicap, simctl};

/// Half the pixels of the screen: sharp at the sizes the widget has on a Retina display, and quick to encode.
const SCALE: f64 = 0.5;
const QUALITY: f64 = 0.8;
/// How long a watch that is told to stop may take to send what is already queued (the lift of a finger).
const DRAIN: Duration = Duration::from_millis(500);

struct Shared {
    state: watch::Sender<State>,
    frames: watch::Sender<Option<Frame>>,
    number: AtomicU64,
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut State)) {
        self.state.send_if_modified(|state| {
            let before = state.clone();
            change(state);
            *state != before
        });
    }

    /// Only the watch of `udid` may speak of it: one that was replaced is still ending.
    fn update_watched(&self, udid: &str, change: impl FnOnce(&mut State)) {
        self.update(|s| {
            if s.watching.as_deref() == Some(udid) {
                change(s);
            }
        });
    }
}

pub(crate) fn spawn(commands: mpsc::UnboundedReceiver<Command>, state: watch::Sender<State>, frames: watch::Sender<Option<Frame>>) {
    let shared = Arc::new(Shared { state, frames, number: AtomicU64::new(0) });
    let inside = shared.clone();
    let started = std::thread::Builder::new().name("simulator".into()).spawn(move || {
        match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(run(commands, inside)),
            Err(e) => inside.update(|s| s.status = Status::Failed(format!("the simulator session could not start: {e}"))),
        }
    });
    if let Err(e) = started {
        shared.update(|s| s.status = Status::Failed(format!("the simulator session could not start: {e}")));
    }
}

/// The task that shows one device.
struct Watch {
    udid: String,
    input: mpsc::UnboundedSender<Command>,
    stop: watch::Sender<bool>,
}

async fn run(mut commands: mpsc::UnboundedReceiver<Command>, shared: Arc<Shared>) {
    let mut watching: Option<Watch> = None;
    let mut watches = JoinSet::new();
    let mut boots = JoinSet::new();
    let mut lists = JoinSet::new();
    let mut list_again = true;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if list_again && lists.is_empty() {
            list_again = false;
            lists.spawn(simctl::list());
        }
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Refresh => list_again = true,
                    Command::Boot(udid) => {
                        shared.update(|s| s.error = None);
                        boots.spawn(async move { simctl::boot(&udid).await });
                        list_again = true;
                    }
                    Command::Shutdown(udid) => {
                        shared.update(|s| s.error = None);
                        boots.spawn(async move { simctl::shutdown(&udid).await });
                        list_again = true;
                    }
                    Command::Watch(udid) => {
                        // Watching it already, and it has not failed: nothing to do.
                        let failed = matches!(shared.state.borrow().status, Status::Failed(_) | Status::NoCompanion);
                        if !failed && watching.as_ref().map(|w| &w.udid) == udid.as_ref() {
                            continue;
                        }
                        if let Some(old) = watching.take() {
                            old.stop.send_replace(true);
                        }
                        shared.update(|s| {
                            s.watching = udid.clone();
                            s.status = if udid.is_some() { Status::Connecting } else { Status::Idle };
                            s.screen_pt = None;
                            s.error = None;
                        });
                        shared.frames.send_replace(None);
                        if let Some(udid) = udid {
                            let (input, input_rx) = mpsc::unbounded_channel();
                            let (stop, stop_rx) = watch::channel(false);
                            watches.spawn(show(udid.clone(), shared.clone(), input_rx, stop_rx));
                            watching = Some(Watch { udid, input, stop });
                            list_again = true;
                        }
                    }
                    input => {
                        let live = shared.state.borrow().status == Status::Live;
                        match &watching {
                            // A send fails only when the watch has ended, and then the status says why.
                            Some(w) if live => {
                                // What went wrong before is over: a failure of this input is said anew.
                                shared.update(|s| s.error = None);
                                let _ = w.input.send(input);
                            }
                            // The rest of a gesture that began too early says nothing new.
                            _ if matches!(input, Command::Touch { down: false, .. }) => {}
                            _ => shared.update(|s| s.error = Some("the simulator's screen is not live yet".into())),
                        }
                    }
                }
            }
            Some(listed) = lists.join_next() => match listed {
                Ok(Ok(devices)) => shared.update(|s| {
                    s.devices = devices;
                    if matches!(s.status, Status::NoXcode(_)) {
                        s.status = Status::Idle;
                    }
                }),
                Ok(Err(simctl::Error::Missing(why))) => shared.update(|s| s.status = Status::NoXcode(why)),
                Ok(Err(e)) => shared.update(|s| s.error = Some(e.text())),
                Err(e) => shared.update(|s| s.error = Some(format!("listing the simulators failed: {e}"))),
            },
            Some(done) = boots.join_next() => {
                match done {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => shared.update(|s| s.error = Some(e.text())),
                    Err(e) => shared.update(|s| s.error = Some(format!("the simulator command failed: {e}"))),
                }
                list_again = true;
            }
            Some(ended) = watches.join_next() => {
                if let Err(e) = ended {
                    shared.update(|s| s.status = Status::Failed(format!("the simulator's screen failed: {e}")));
                }
            }
            _ = tick.tick() => list_again |= watching.is_some() || !boots.is_empty(),
        }
    }
    // The session was dropped: end the companion before the runtime goes. Devices stay as they are.
    if let Some(w) = watching {
        w.stop.send_replace(true);
    }
    while watches.join_next().await.is_some() {}
}

/// Returns when the watch is told to stop (or the session is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

fn device_state(state: &State, udid: &str) -> Option<DeviceState> {
    state.devices.iter().find(|d| d.udid == udid).map(|d| d.state)
}

/// Follows one device: waits for it to be booted, shows it while it is, and starts over when it was shut down.
async fn show(udid: String, shared: Arc<Shared>, mut input: mpsc::UnboundedReceiver<Command>, mut stop: watch::Receiver<bool>) {
    let mut state = shared.state.subscribe();
    loop {
        // Wait for a boot.
        loop {
            let now = device_state(&state.borrow_and_update(), &udid);
            let status = match now {
                Some(DeviceState::Booted) => break,
                Some(DeviceState::Booting) => Status::Booting,
                Some(DeviceState::Shutdown | DeviceState::ShuttingDown) => Status::Idle,
                None => Status::Connecting,
            };
            shared.update_watched(&udid, |s| s.status = status);
            tokio::select! {
                changed = state.changed() => if changed.is_err() { return },
                _ = stopped(&mut stop) => return,
            }
        }
        shared.update_watched(&udid, |s| s.status = Status::Connecting);
        let Some(program) = companion::find() else {
            shared.update_watched(&udid, |s| s.status = Status::NoCompanion);
            return;
        };
        let started = tokio::select! {
            started = Companion::start(&program, &udid) => started,
            _ = stopped(&mut stop) => return,
        };
        let ended = match started {
            Err(why) => Some(why),
            Ok(mut companion) => {
                // What was typed at an earlier screen is not for this one.
                while input.try_recv().is_ok() {}
                let (client, said) = (companion.client.clone(), companion.said());
                let ended = tokio::select! {
                    why = stream(client, &said, &udid, &shared, &mut input) => Some(why),
                    exit = companion.process.wait() => Some(format!(
                        "idb_companion ended ({}): {}",
                        exit.map_or_else(|e| e.to_string(), |s| s.to_string()),
                        said.last()
                    )),
                    _ = not_booted(&mut state, &udid) => None,
                    // The input ends by itself once its sender is gone: this cuts off one that does not.
                    _ = async { stopped(&mut stop).await; tokio::time::sleep(DRAIN).await } => None,
                };
                companion.process.stop().await;
                if *stop.borrow() {
                    return;
                }
                ended
            }
        };
        // The last picture is of a screen that is gone.
        shared.update_watched(&udid, |s| {
            s.screen_pt = None;
            shared.frames.send_replace(None);
        });
        if let Some(why) = ended {
            // A shutdown ends the stream before the list says so: look once more before calling it a failure.
            let gone = simctl::list().await.is_ok_and(|l| l.iter().any(|d| d.udid == udid && d.state != DeviceState::Booted));
            if !gone {
                shared.update_watched(&udid, |s| s.status = Status::Failed(why));
            }
            // Try again only after it was shut down (or when it is watched anew).
            tokio::select! {
                _ = not_booted(&mut state, &udid) => {}
                _ = stopped(&mut stop) => return,
            }
        }
    }
}

async fn not_booted(state: &mut watch::Receiver<State>, udid: &str) {
    let _ = state.wait_for(|s| device_state(s, udid) != Some(DeviceState::Booted)).await;
}

/// Publishes pictures and passes input on; returns only when that stops working, with why.
async fn stream(client: companion::Client, said: &companion::Said, udid: &str, shared: &Arc<Shared>, input: &mut mpsc::UnboundedReceiver<Command>) -> String {
    let screen = match client.screen().await {
        Ok(screen) => screen,
        Err(e) => return format!("the simulator could not be described: {}", e.message()),
    };
    shared.update_watched(udid, |s| s.screen_pt = Some(screen));
    let start = idb::VideoStart { fps: 0, format: idb::FORMAT_MINICAP, compression_quality: QUALITY, scale_factor: SCALE };
    let (_requests, mut video) = match client.video(start).await {
        Ok(video) => video,
        Err(e) => return format!("no picture from the simulator: {}", e.message()),
    };
    let pictures = async {
        let mut parser = minicap::Parser::default();
        loop {
            let chunk = match video.message().await {
                Ok(Some(reply)) => match reply.output {
                    Some(idb::VideoOutput::Payload(p)) => p.data,
                    _ => continue,
                },
                Ok(None) => return format!("the picture stopped: {}", said.last()),
                Err(e) => return format!("the picture stopped: {}", e.message()),
            };
            match parser.push(&chunk) {
                Ok(Some(jpeg)) => {
                    let number = shared.number.fetch_add(1, Ordering::Relaxed) + 1;
                    // Checked under the state's lock, so that a replaced watch publishes nothing.
                    let state = shared.state.borrow();
                    if state.watching.as_deref() == Some(udid) {
                        shared.frames.send_replace(Some(Frame { udid: udid.to_owned(), jpeg, number }));
                        let live = state.status == Status::Live;
                        drop(state);
                        if !live {
                            shared.update_watched(udid, |s| s.status = Status::Live);
                        }
                    }
                }
                Ok(None) => {}
                Err(why) => return why,
            }
        }
    };
    let failed = |why: String| shared.update_watched(udid, |s| s.error = Some(why));
    tokio::select! {
        why = pictures => why,
        _ = input::run(client.clone(), udid, screen, input, failed) => "the session ended".into(),
    }
}
