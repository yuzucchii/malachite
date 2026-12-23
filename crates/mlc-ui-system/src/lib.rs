//! # mlc-ui-system — sub-zero in the GUI
//!
//! * [`ProcessesWidget`] (`"processes"`, glyph `icons::PROCESS_TREE`): every
//!   supervised process grouped by owner; processes with no predictable end
//!   and overdue ones are pinned on top with Extend / Acknowledge / Kill /
//!   Make daemon…; a budget meter (CPU, RAM, GPU memory). The table drops its
//!   optional columns (lifetime, state, memory, CPU, then time) as the pane narrows, and a short
//!   pane drops the meter so the table keeps its rows: both follow the pane's size in the same
//!   frame (a container query), so a resize never draws a frame with the old layout.
//! * [`DaemonsWidget`] (`"daemons"`, glyph `icons::GEAR`): bash daemons with
//!   enable/disable/restart.
//! * An "Apply new UI" card (overlay) when a candidate UI build is staged,
//!   plus a toast line after a rollback: [`overlay`]. It keeps clear of the
//!   status bar ([`status_bar_height`]; other insets through
//!   [`SystemOverlay::set_bottom_inset`]).
//!
//! [`register`] declares both kinds with their glyphs (dormant tabs, the view
//! launcher) and traits ([`processes_traits`], [`daemons_traits`]).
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
pub use overlay::{SystemOverlay, overlay, status_bar_height};
pub use processes::{
    AttentionItem, BudgetMeter, EXTEND_BY, METER_HEIGHT, ProcRow, ProcessesWidget, ROW_HEIGHT, agents_with_processes,
    attention_items, process_rows,
};

use gpui::AppContext as _;
use mlc_ui_kit::icons;
use mlc_ui_workspace::{AnyWidget, KindTraits, WidgetRegistry};

/// Widget kinds registered by [`register`].
pub const WIDGET_KINDS: [&str; 2] = ["processes", "daemons"];

/// Dock facts of the `"processes"` kind: a tool view, found in the view launcher by its
/// sub-zero vocabulary, wide enough for the command column plus the time column.
pub fn processes_traits() -> KindTraits {
    KindTraits {
        min_size: Some((320., 280.)),
        tool: true,
        keywords: "sub-zero supervised process kill lease budget cpu memory overdue".into(),
        ..Default::default()
    }
}

/// Dock facts of the `"daemons"` kind.
pub fn daemons_traits() -> KindTraits {
    KindTraits {
        min_size: Some((300., 240.)),
        tool: true,
        keywords: "sub-zero daemon service bash background restart".into(),
        ..Default::default()
    }
}

/// Register the system widgets. Call once after `mlc_ui_workspace::init` and `AppStore::init`.
///
/// Also declares their tab glyphs (so a hidden tab restored from a saved layout shows the
/// right icon before its first activation) and their [`KindTraits`].
pub fn register(cx: &mut gpui::App) {
    cx.default_global::<WidgetRegistry>()
        .register_with("processes", "Processes", processes_traits(), |state, window, cx| {
            AnyWidget::new(cx.new(|cx| ProcessesWidget::new(state, window, cx)))
        })
        .set_icon("processes", icons::PROCESS_TREE)
        .register_with("daemons", "Daemons", daemons_traits(), |state, window, cx| {
            AnyWidget::new(cx.new(|cx| DaemonsWidget::new(state, window, cx)))
        })
        .set_icon("daemons", icons::GEAR);
}

/// A Phosphor glyph sized `size` (the icon font is named explicitly, so it renders
/// wherever the widget is drawn).
pub(crate) fn glyph(icon: &'static str, size: gpui::Pixels) -> gpui::Div {
    use gpui::{ParentElement as _, Styled as _};
    gpui::div()
        .flex_none()
        .font_family(icons::FONT)
        .font_weight(gpui::FontWeight::NORMAL)
        .text_size(size)
        .line_height(size)
        .child(icon)
}
