//! # mlc-ui-chat — chat widgets
//!
//! * [`ChatWidget`] (kind `"chat"`): a virtualized transcript rendering every
//!   [`mlc_protocol::Part`] in a centered prose column, a Trajectory (activity)
//!   view, permission cards and a composer. Its tab-strip toolbar shows the
//!   agent's status and the Chat / Trajectory toggle. Merges waiting for
//!   decisions on the room's agent's branch get a card above the composer
//!   ([`merge`]).
//! * [`DiffWidget`] (kind `"diff"`): branches, log and a colored unified diff of
//!   the selected changeset.
//! * [`SymbolSearchWidget`] (kind `"symbols"`): fuzzy symbol search over the
//!   category's code index.
//! * [`GalleryWidget`] (kind `"gallery"`): every image of the project as it
//!   arrives, with a viewer and approve / reject ([`gallery`]).
//!
//! Scrolling (docs/specs/scroll.md): every scroll container here is made with
//! `scroll_y` / `scroll_x` / `guard_scroll`, and a `gpui::list` with
//! `scroll_list`, so that one wheel event moves one thing. A popup over a dimmed
//! part of the window occludes that part (`chat/composer.rs`, `popover`). The
//! `scroll_tests` modules hold each widget against the real dock.
//!
//! All widgets talk only to [`mlc_ui_state::AppStore`] (global) and render
//! with `mlc-ui-kit` + `mlc-ui-theme`. Call [`register`] once after
//! `mlc_ui_theme::init`, `mlc_ui_kit::init`, `mlc_ui_workspace::init` and
//! `AppStore::init`.

pub mod attachment;
pub mod chat;
pub mod diff;
pub mod gallery;
mod inspector;
pub mod merge;
pub mod model;
mod parts;
pub mod perf;
mod scroll_list;
pub mod symbols;
#[cfg(test)]
mod test_stage;

pub use chat::{ChatTab, ChatWidget};
pub use inspector::{CapabilitiesPanel, PerformancePanel};
pub use parts::{DEADLINE_SELECTOR, MESSAGE_COPY_SELECTOR, NUDGE_ROW_SELECTOR, WAIT_FOR_ME_SELECTOR};
pub use diff::DiffWidget;
pub use gallery::{GALLERY_KIND, GalleryWidget};
pub use symbols::SymbolSearchWidget;

use gpui::{App, AppContext as _};
use mlc_protocol::{CategoryId, Room};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_workspace::{AnyWidget, PlaceholderWidget, register_widget};

/// Widget kinds registered by [`register`].
pub const CHAT_KIND: &str = "chat";
pub const DIFF_KIND: &str = "diff";
pub const SYMBOLS_KIND: &str = "symbols";

/// Register the `"chat"`, `"diff"` and `"symbols"` widget kinds with the
/// workspace registry. If no `AppStore` global exists when a widget is built,
/// a placeholder is returned instead.
pub fn register(cx: &mut App) {
    register_widget(cx, CHAT_KIND, "Chat", |state, window, cx| {
        if AppStore::try_global(cx).is_none() {
            return PlaceholderWidget::build(CHAT_KIND, state, cx);
        }
        AnyWidget::new(cx.new(|cx| ChatWidget::new(state, window, cx).docked(window, cx)))
    });
    register_widget(cx, DIFF_KIND, "Diff", |state, window, cx| {
        if AppStore::try_global(cx).is_none() {
            return PlaceholderWidget::build(DIFF_KIND, state, cx);
        }
        AnyWidget::new(cx.new(|cx| DiffWidget::new(state, window, cx)))
    });
    register_widget(cx, SYMBOLS_KIND, "Symbols", |state, window, cx| {
        if AppStore::try_global(cx).is_none() {
            return PlaceholderWidget::build(SYMBOLS_KIND, state, cx);
        }
        AnyWidget::new(cx.new(|cx| SymbolSearchWidget::new(state, window, cx)))
    });
    register_widget(cx, GALLERY_KIND, "Gallery", |state, window, cx| {
        if AppStore::try_global(cx).is_none() {
            return PlaceholderWidget::build(GALLERY_KIND, state, cx);
        }
        AnyWidget::new(cx.new(|cx| GalleryWidget::new(state, window, cx)))
    });
    cx.default_global::<mlc_ui_workspace::WidgetRegistry>()
        .set_traits(CHAT_KIND, mlc_ui_workspace::KindTraits {
            min_size: Some((352., 320.)),
            keywords: "conversation message room".into(),
            ..Default::default()
        })
        .set_icon(CHAT_KIND, mlc_ui_kit::icons::CHAT)
        .set_traits(DIFF_KIND, diff::kind_traits())
        .set_icon(DIFF_KIND, mlc_ui_kit::icons::DIFF)
        .set_traits(SYMBOLS_KIND, symbols::kind_traits())
        .set_icon(SYMBOLS_KIND, mlc_ui_kit::icons::SYMBOL)
        .set_traits(GALLERY_KIND, gallery::kind_traits())
        .set_icon(GALLERY_KIND, mlc_ui_kit::icons::IMAGE);
}

/// The category a category-scoped widget should show: the pinned one if it
/// still exists, else the selected category, else the selected room's
/// category, else the first category.
pub fn effective_category(state: &StoreState, pinned: Option<CategoryId>) -> Option<CategoryId> {
    if let Some(c) = pinned.filter(|c| state.category(*c).is_some()) {
        return Some(c);
    }
    state
        .selected_category
        .filter(|c| state.category(*c).is_some())
        .or_else(|| state.selected_room.and_then(|r| state.category_of_room(r)))
        .or_else(|| state.categories.first().map(|c| c.id))
}

pub(crate) fn parse_room(state: &serde_json::Value) -> Option<Room> {
    serde_json::from_value(state.get("room")?.clone()).ok()
}

pub(crate) fn parse_category(state: &serde_json::Value) -> Option<CategoryId> {
    state.get("category")?.as_str()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::*;

    /// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
    #[test]
    fn no_raw_scroll_containers() {
        mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn state_parsing() {
        let room = Room::thread(ChannelId::new(), ThreadId::new());
        let v = serde_json::json!({ "room": room });
        assert_eq!(parse_room(&v), Some(room));
        assert_eq!(parse_room(&serde_json::Value::Null), None);
        let cat = CategoryId::new();
        assert_eq!(parse_category(&serde_json::json!({ "category": cat.to_string() })), Some(cat));
    }

    #[test]
    fn category_fallbacks() {
        let mut s = StoreState::new();
        assert_eq!(effective_category(&s, None), None);
        let cat = Category { id: CategoryId::new(), name: "p".into(), root: "/tmp".into(), position: 0, created_ms: 0 };
        let cat2 = Category { id: CategoryId::new(), name: "q".into(), root: "/tmp".into(), position: 1, created_ms: 0 };
        s.set_categories(vec![cat.clone(), cat2.clone()]);
        assert_eq!(effective_category(&s, None), Some(cat.id));
        assert_eq!(effective_category(&s, Some(cat2.id)), Some(cat2.id));
        assert_eq!(effective_category(&s, Some(CategoryId::new())), Some(cat.id));
        s.select_category(Some(cat2.id));
        assert_eq!(effective_category(&s, None), Some(cat2.id));
    }
}
