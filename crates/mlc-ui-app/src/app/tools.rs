//! Cross-project tools: the approvals inbox (pending permission requests of
//! every project) and the delivery queue ("outbox", the client-side queue of
//! every conversation).
//!
//! Entry point: [`register`], called from `app::register_widgets` (in
//! `crate::init`); it delegates to `inbox::register`. Dock traits and icons
//! of `approvals` / `outbox` live in `app::APP_KINDS`.
mod inbox;

use gpui::{App, Div, div, prelude::*, px};
use mlc_ui_kit::{ScrollArea, ScrollExt as _};
use mlc_ui_workspace::WidgetRegistry;

/// Register the `approvals` and `outbox` widget kinds.
pub(super) fn register(cx: &mut gpui::App) {
    register_tools(cx.default_global::<WidgetRegistry>());
}

fn register_tools(registry: &mut WidgetRegistry) {
    inbox::register(registry);
}

fn column() -> Div {
    div().flex().flex_col().min_w_0()
}

fn row() -> Div {
    div().flex().items_center().min_w_0().gap(px(6.))
}

fn panel(cx: &App) -> ScrollArea {
    mlc_ui_kit::panel::body(cx).scroll_y("tool-panel")
}

/// Shared set-up of the widget tests in `app`: theme, kit and an `AppStore`
/// on the seeded mock, without `crate::init` (no KDL library, so no data dir).
#[cfg(test)]
pub(super) mod testing {
    use std::sync::Arc;
    use std::time::Duration;

    use gpui::{Entity, TestAppContext};
    use mlc_ui_state::{AppStore, MockOptions, MockSource};

    /// The seeded mock (2 projects, Atlas / Quill / Bolt in "malachite", Bolt
    /// waiting for a permission), loaded; and the source, to emit events.
    pub(in crate::app) fn mock_store(cx: &mut TestAppContext) -> (Entity<AppStore>, MockSource) {
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let store = cx.update(|cx| {
            mlc_ui_kit::init(cx);
            AppStore::init(Arc::new(src.clone()), cx)
        });
        pump(cx, &store, |s| s.categories.len() == 2 && !s.agents.is_empty() && !s.permissions.is_empty());
        (store, src)
    }

    /// Run until `done` holds (the mock answers from its own thread).
    pub(in crate::app) fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_tools_are_registered_once_even_when_opening_another_window() {
        let mut registry = WidgetRegistry::default();
        register_tools(&mut registry);
        register_tools(&mut registry);
        assert_eq!(registry.kinds().len(), 2);
        for kind in ["approvals", "outbox"] {
            assert!(registry.factory(kind).is_some(), "{kind}");
        }
    }
}
