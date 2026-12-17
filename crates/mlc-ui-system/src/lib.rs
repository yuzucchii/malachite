//! # mlc-ui-system — sub-zero in the GUI
//!
//! * [`ProcessesWidget`] (`"processes"`): every supervised process grouped by
//!   owner; processes with no predictable end and overdue ones are pinned on
//!   top with Extend / Acknowledge / Kill / Make daemon…; a budget meter (CPU,
//!   RAM, GPU memory).
//! * [`DaemonsWidget`] (`"daemons"`): bash daemons with enable/disable/restart.
//! * An "Apply new UI" card (overlay) when a candidate UI build is staged,
//!   plus a toast line after a rollback: [`overlay`].
//!
//! Reads/writes only through `mlc_ui_state::AppStore` (its sub-zero slice).
//! Never imports `mlc-ui-nav`, `mlc-ui-chat` or `mlc-ui-kdl`.
//!
//! ```ignore
//! mlc_ui_theme::init(cx); mlc_ui_kit::init(cx); mlc_ui_workspace::init(cx);
//! AppStore::init(mlc_ui_state::default_source(mock), cx);
//! mlc_ui_system::register(cx);                    // "processes", "daemons"
//! // in the root view's render:
//! div().size_full().child(dock.clone()).child(mlc_ui_system::overlay(cx))
//! ```

mod daemons;
pub mod format;
mod overlay;
mod processes;

pub use daemons::DaemonsWidget;
pub use overlay::{SystemOverlay, overlay};
pub use processes::{
    AttentionItem, BudgetMeter, EXTEND_BY, METER_HEIGHT, ProcRow, ProcessesWidget, ROW_HEIGHT, agents_with_processes,
    attention_items, process_rows,
};

use gpui::AppContext as _;
use mlc_ui_workspace::{AnyWidget, register_widget};

/// Widget kinds registered by [`register`].
pub const WIDGET_KINDS: [&str; 2] = ["processes", "daemons"];

/// Register the system widgets. Call once after `mlc_ui_workspace::init` and `AppStore::init`.
pub fn register(cx: &mut gpui::App) {
    register_widget(cx, "processes", "Processes", |state, window, cx| {
        AnyWidget::new(cx.new(|cx| ProcessesWidget::new(state, window, cx)))
    });
    register_widget(cx, "daemons", "Daemons", |state, window, cx| {
        AnyWidget::new(cx.new(|cx| DaemonsWidget::new(state, window, cx)))
    });
}
