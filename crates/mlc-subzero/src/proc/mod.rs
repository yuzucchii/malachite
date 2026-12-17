//! Process table for Malachite's processes (macOS).
pub mod darwin;
pub mod table;

pub use table::{ProcTable, ScanDelta, Tracked};
