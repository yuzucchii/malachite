//! Process table for Malachite's processes (macOS).
pub mod darwin;
pub mod table;

pub use darwin::{ProcNotice, ProcWatcher};
pub use table::{exit_state, ProcTable, ScanDelta, Tracked};
