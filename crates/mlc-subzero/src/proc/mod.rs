//! Process table for Malachite's processes. What it asks the system goes through one module per system with the same
//! functions; `system` is the one of this machine.
mod common;
#[cfg(target_os = "macos")]
pub mod darwin;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod table;

#[cfg(target_os = "macos")]
pub use darwin as system;
#[cfg(target_os = "linux")]
pub use linux as system;

pub use system::{ProcNotice, ProcWatcher};
pub use table::{exit_state, ProcTable, ScanDelta, Tracked};
