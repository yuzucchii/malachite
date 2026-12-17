//! # mlc-ui-kdl — declarative, live-reloading widgets
//!
//! Agents (task agents in the system category's `#ui` channel) write `*.kdl`
//! files; the daemon materializes the system category's `main` into
//! `paths::ui_widgets_dir()`; this crate watches that directory and registers
//! each file as a widget kind `kdl:<file stem>` in the `WidgetRegistry`.
//! A file that fails to parse keeps the last good version and shows the error.
//! KDL widgets can't crash the app: the interpreter only builds GPUI elements
//! from a fixed node set, bound to read-only AppStore data and a fixed action set.
//!
//! Layering: theme ← kit ← kdl; reads/writes only through `mlc_ui_state::AppStore`.
//! Never imports `mlc-ui-nav`, `mlc-ui-chat` or `mlc-ui-system`.
//!
//! See `docs/ARCHITECTURE.md` § mlc-ui-kdl for the node/binding/action reference.

/// Register the KDL widget loader (watcher + registry entries). Call once after
/// `mlc_ui_workspace::init` and `AppStore::init`.
pub fn register(_cx: &mut gpui::App) {
    // Implemented by the KDL workstream.
}
