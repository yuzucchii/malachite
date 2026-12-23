//! The Simulator widget (dock kind `"simulator"`). macOS only; on every other system this crate is empty and the app has
//! no such widget (`docs/specs/simulator.md` §0.1).
#![cfg(target_os = "macos")]

/// Registers the widget kind. Not written yet.
pub fn register(_cx: &mut gpui::App) {}
