//! The Simulator widget (dock kind `"simulator"`). macOS only; on every other system this crate is empty and the app has
//! no such widget (`docs/specs/simulator.md` §0.1).
#![cfg(target_os = "macos")]

mod geometry;
mod widget;

use gpui::{App, AppContext as _};
use mlc_ui_workspace::{AnyWidget, KindTraits, WidgetRegistry};

pub use widget::{Link, SimulatorWidget};

/// The widget kind.
pub const KIND: &str = "simulator";

/// Phosphor "device-mobile".
const ICON: &str = "\u{e1e0}";
/// Phosphor "house" and "power", for the buttons in the header.
const HOME: &str = "\u{e2c2}";
const POWER: &str = "\u{e3da}";

/// Registers the widget kind. Each widget has a simulator session of its own.
pub fn register(cx: &mut App) {
    let traits = KindTraits { min_size: Some((300., 460.)), tool: true, keywords: "ios iphone ipad xcode simulator device".into(), ..Default::default() };
    cx.default_global::<WidgetRegistry>()
        .register_with(KIND, "Simulator", traits, |state, window, cx| {
            AnyWidget::new(cx.new(|cx| SimulatorWidget::new(Link::start(), state, window, cx)))
        })
        .set_icon(KIND, ICON);
}

#[cfg(test)]
mod tests {
    /// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
    #[test]
    fn no_raw_scroll_containers() {
        mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
    }
}
