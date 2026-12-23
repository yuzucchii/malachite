//! The iOS / iPadOS Simulator for the desktop app: list and boot devices, a live picture, touch and keys.
//! macOS only; on every other system this crate is empty (`docs/specs/simulator.md` §0.1).
//!
//! [`Session::start`] runs a thread of its own that does everything slow (`simctl`, `idb_companion`, gRPC). The UI only
//! sends [`Command`]s and watches two channels. Dropping the session stops the stream and the companion it started.
#![cfg(target_os = "macos")]

mod companion;
mod idb;
mod input;
mod keys;
mod minicap;
mod process;
mod session;
pub mod shape;
mod simctl;

use tokio::sync::{mpsc, watch};

pub use shape::{Cutout, Shape};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Phone,
    Pad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Shutdown,
    Booting,
    Booted,
    ShuttingDown,
}

/// One simulator that exists on this Mac (`simctl list devices`), iPhone or iPad only.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub udid: String,
    pub name: String,
    /// The device type's name, for example "iPhone 17 Pro": what [`shape::for_device_type`] takes.
    pub device_type: String,
    /// "iOS 27.2"
    pub runtime: String,
    pub family: Family,
    pub state: DeviceState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Home,
    Lock,
    Side,
    Siri,
    VolumeUp,
    VolumeDown,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// List the devices again.
    Refresh,
    Boot(String),
    Shutdown(String),
    /// Stream this device (it must be booted, or be booting); `None` stops the stream.
    Watch(Option<String>),
    /// A finger on the screen at `(x, y)`, each 0..=1 of the screen. `down: true` again at another point moves it;
    /// `down: false` lifts it.
    Touch { x: f32, y: f32, down: bool },
    /// One swipe (a scroll wheel burst), in the same 0..=1 coordinates.
    Swipe { from: (f32, f32), to: (f32, f32), seconds: f32 },
    /// Printable text, typed into the focused field.
    Text(String),
    /// A HID keyboard usage (Return 0x28, Escape 0x29, Delete 0x2A, Tab 0x2B, arrows 0x4F..=0x52), pressed and released.
    Key(u64),
    Press(Button),
}

/// What the widget says under or instead of the picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    /// Nothing watched.
    #[default]
    Idle,
    Booting,
    /// The device is up; the companion is starting or no frame has come yet.
    Connecting,
    Live,
    /// Xcode or `simctl` is missing.
    NoXcode(String),
    /// `idb_companion` is not installed: no live picture.
    NoCompanion,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub devices: Vec<Device>,
    /// The udid given to [`Command::Watch`].
    pub watching: Option<String>,
    pub status: Status,
    /// The watched screen in points, as it is turned now; `None` until the companion said.
    pub screen_pt: Option<(f32, f32)>,
    /// The last thing that went wrong with a command (boot, shutdown, touch), in plain words.
    pub error: Option<String>,
}

/// One JPEG picture of the screen.
#[derive(Clone, Debug)]
pub struct Frame {
    pub udid: String,
    pub jpeg: bytes::Bytes,
    pub number: u64,
}

pub struct Session {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<State>,
    frames: watch::Receiver<Option<Frame>>,
}

impl Session {
    /// Starts the session's thread and lists the devices.
    pub fn start() -> Self {
        let (commands, rx) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(State::default());
        let (frames_tx, frames) = watch::channel(None);
        session::spawn(rx, state_tx, frames_tx);
        Self { commands, state, frames }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// `changed().await` on a clone of it works on any executor.
    pub fn state(&self) -> watch::Receiver<State> {
        self.state.clone()
    }

    /// Only the newest frame is kept: a slow reader skips frames, it never queues them.
    pub fn frames(&self) -> watch::Receiver<Option<Frame>> {
        self.frames.clone()
    }
}
