//! # mlc-ui-system — sub-zero in the GUI
//!
//! * `ProcessesWidget` (`"processes"`): every supervised process grouped by
//!   owner; processes with no predictable end and overdue ones are pinned on
//!   top with Extend / Kill / Make daemon; a budget meter (CPU, RAM, GPU memory).
//! * `DaemonsWidget` (`"daemons"`): bash daemons with enable/disable/restart.
//! * An "Apply new UI" card (overlay) when a candidate UI build is staged.
//!
//! Reads/writes only through `mlc_ui_state::AppStore` (its sub-zero slice).
//! Never imports `mlc-ui-nav`, `mlc-ui-chat` or `mlc-ui-kdl`.

/// Register the system widgets. Call once after `mlc_ui_workspace::init` and `AppStore::init`.
pub fn register(_cx: &mut gpui::App) {
    // Implemented by the system-widgets workstream.
}
