//! The "API keys & search" page of Settings (docs/specs/providers.md §6, §12). **Owner: package U2
//! (`ui-providers-page`).**
//!
//! Every provider of the catalog in one searchable list (OpenRouter first, then the providers that have a key, then
//! the rest), each with its mark, how it is reached, its key slots (add, name, choose the active one, test, remove,
//! never show the value), keys detected in the environment and in `~/.zshrc` with "Use" / "Save to Malachite", a base
//! URL override, and the search providers (Brave Search, Firecrawl). Reads `StoreState::providers`, acts through
//! the `AppStore` provider actions. Phase-0 state: a placeholder.

use super::settings::Settings;
use super::MalachiteRoot;
use gpui::{prelude::*, AnyElement, Context};
use mlc_ui_theme::ActiveTheme as _;

impl MalachiteRoot {
    pub(super) fn keys_view(&self, _d: &Settings, _inset: f32, cx: &Context<Self>) -> AnyElement {
        let c = &cx.theme().colors;
        gpui::div().p_4().text_color(c.text_muted).child("API keys & search").into_any_element()
    }
}
