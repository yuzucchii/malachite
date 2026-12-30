//! # mlc-subzero — Malachite's init system
//!
//! See `docs/ARCHITECTURE.md` § mlc-subzero and the wire contract in
//! [`mlc_protocol::subzero`]. Module ownership (one workstream each; modules
//! talk only through the signatures below):
//! * [`proc`]      — process table: discovery, tags, ancestry, usage, signals, exits; one module per system.
//! * [`budget`]    — hardware probe → budget, per-owner split, violations.
//! * [`estimate`]  — timeout estimation: editable rules + learned history.
//! * [`enforce`]   — graduated enforcement state machine (deprioritize → TERM → KILL).
//! * [`daemons`]   — bash daemon scripts: headers, enable/disable, runner with restart policy.
//! * [`launchd`]   — LaunchAgent plist install/uninstall/status.
//! * `systemd`     — the same on Linux: a unit of the user or of the system.
//! * [`ui`]        — versioned UI builds, supervised UI process, hot swap + rollback.
//! * [`schedules`] — schedule store (`subzero/schedules.toml`), cron loop, fired runs and their outbox.
//! * [`supervisor`]— the main loop tying the above together; emits `SzEvent`s.
//! * [`server`]    — the Unix-socket server (`SzRequest` → supervisor).
//!
//! Library-only crate dependency: `mlc-protocol`. Never depends on other core crates.

pub mod budget;
pub mod config;
pub mod daemons;
pub mod enforce;
pub mod estimate;
pub mod launchd;
pub mod proc;
pub mod releases;
pub mod schedules;
pub mod server;
pub mod supervisor;
#[cfg(target_os = "linux")]
pub mod systemd;
mod tools;
pub mod ui;

pub use config::Config;
pub use schedules::{ManualClock, ScheduleClock};
pub use supervisor::{SubZero, SubZeroHandle};
