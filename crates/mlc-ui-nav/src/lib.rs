//! # mlc-ui-nav — Discord-style navigation widgets
//!
//! * [`SidebarWidget`] (`"sidebar"`): app header, "New agent", collapsible
//!   project (category) headers with a + menu, `#` channels, `▤` forums with
//!   nested posts and relative times, agent presence dots and state, attention
//!   highlight for pending permissions, and the account row.
//! * [`ForumWidget`] (`"forum"`): post cards of a forum plus "New post".
//! * [`AgentsWidget`] (`"agents"`): agents with state, model, permission mode,
//!   tokens, pending permission requests and stop.
//! * [`CommandPalette`] (`"palette"` when docked; cmd-k overlay otherwise):
//!   fuzzy jump to any room or agent, plus create commands.
//! * Dialogs (new project, channel/forum, post, spawn agent, confirms) opened
//!   with [`open_dialog`] and drawn by the global [`NavOverlay`].
//!
//! Everything reads and writes through [`mlc_ui_state::AppStore`] only.
//!
//! ```ignore
//! mlc_ui_theme::init(cx); mlc_ui_kit::init(cx); mlc_ui_workspace::init(cx);
//! AppStore::init(mlc_ui_state::default_source(mock), cx);
//! mlc_ui_nav::register(cx);                       // widgets + cmd-k / cmd-n
//! // in the root view's render:
//! div().size_full().child(dock.clone()).child(mlc_ui_nav::overlay(cx))
//! ```

mod agents;
mod dialogs;
mod forms;
mod forum;
mod overlay;
mod palette;
mod palette_model;
mod sidebar;
mod status;
mod time;
mod tree;

pub use agents::{AgentScope, AgentsWidget, activity_rank, agents_for_panel, permission_summary};
pub use dialogs::{CategoryDialog, ChannelDialog, ConfirmDialog, PostDialog, SpawnAgentDialog, default_provider};
pub use forms::{
    AGENT_NAMES, DialogRequest, SpawnForm, SpawnRequest, build_spawn, default_model_for, derive_post_title, dir_name,
    expand_home, normalize_channel_name, parse_tags, suggest_agent_name, truncate_chars, validate_category,
    validate_channel, validate_post,
};
pub use forum::{ForumWidget, resolve_forum};
pub use overlay::{
    ActiveDialog, NavOverlay, active_dialog, close_dialog, close_palette, focus_forum, focused_forum, is_palette_open,
    open_dialog, open_palette, overlay, toggle_palette,
};
pub use palette::{CommandPalette, PALETTE_CONTEXT};
pub use palette_model::{PaletteAction, PaletteGroup, PaletteItem, Ranked, match_item, palette_items, rank_items};
pub use sidebar::{SidebarWidget, tree_options_from_state, tree_options_to_state};
pub use status::{
    AgentActivity, PERMISSION_MODES, PROVIDERS, agent_state_long, agent_state_short, fallback_model,
    permission_mode_index, permission_mode_label, provider_label,
};
pub use time::{format_count, format_relative, format_relative_long};
pub use tree::{AgentBrief, DEFAULT_THREAD_LIMIT, NavRow, RoomFlags, TreeOptions, flatten_tree, sorted_threads};

use gpui::{App, AppContext as _, Context, Entity, Global, KeyBinding, Subscription, actions};
use mlc_ui_state::AppStore;

/// Observe the store but re-render only when the navigation metadata
/// changed ([`mlc_ui_state::StoreState::meta_revision`]: rooms, agents,
/// permissions, unread counts, selection, previews, auth, connection), not on
/// message deltas, commits or sub-zero updates, which nav widgets don't show.
pub(crate) fn observe_meta<T: 'static>(store: &Entity<AppStore>, cx: &mut Context<T>) -> Subscription {
    let mut seen = store.read(cx).meta_revision;
    cx.observe(store, move |_, store, cx| {
        let rev = store.read(cx).meta_revision;
        if rev != seen {
            seen = rev;
            cx.notify();
        }
    })
}
use mlc_ui_workspace::{AnyWidget, register_widget};

actions!(
    mlc_nav,
    [
        /// Open/close the command palette (cmd-k).
        ToggleCommandPalette,
        /// Open the spawn-agent dialog (cmd-n).
        NewAgent,
        /// Open the add-project dialog (cmd-shift-n).
        NewProject,
        /// Palette: next result.
        SelectNext,
        /// Palette: previous result.
        SelectPrev,
    ]
);

/// Widget kinds registered by [`register`].
pub const WIDGET_KINDS: [&str; 4] = ["sidebar", "forum", "agents", "palette"];

struct Registered;
impl Global for Registered {}

/// Register the nav widgets (`sidebar`, `forum`, `agents`, `palette`) in the
/// `WidgetRegistry`, the global action handlers for [`ToggleCommandPalette`],
/// [`NewAgent`] and [`NewProject`], and key bindings (cmd-k, cmd-n,
/// cmd-shift-n; up/down/ctrl-n/ctrl-p inside the palette). Call after
/// `mlc_ui_kit::init` and `AppStore::init`. Widget registration is repeated on
/// every call; actions and keys are only installed once.
pub fn register(cx: &mut App) {
    register_widget(cx, "sidebar", "Sidebar", |state, window, cx| {
        AnyWidget::new(cx.new(|cx| SidebarWidget::new(state, window, cx)))
    });
    register_widget(cx, "forum", "Forum", |state, window, cx| AnyWidget::new(cx.new(|cx| ForumWidget::new(state, window, cx))));
    register_widget(cx, "agents", "Agents", |state, window, cx| {
        AnyWidget::new(cx.new(|cx| AgentsWidget::new(state, window, cx)))
    });
    register_widget(cx, "palette", "Jump to", |_state, _window, cx| AnyWidget::new(cx.new(|cx| CommandPalette::new(true, cx))));

    if cx.has_global::<Registered>() {
        return;
    }
    cx.set_global(Registered);
    cx.on_action(|_: &ToggleCommandPalette, cx| toggle_palette(cx));
    cx.on_action(|_: &NewAgent, cx| {
        let (category, forum) = AppStore::try_global(cx)
            .map(|store| {
                let s = store.read(cx);
                let category = s.selected_room.and_then(|r| s.category_of_room(r)).or(s.selected_category);
                (category, None)
            })
            .unwrap_or((None, None));
        open_dialog(DialogRequest::SpawnAgent { category, forum }, cx);
    });
    cx.on_action(|_: &NewProject, cx| open_dialog(DialogRequest::NewCategory, cx));

    let (palette, agent, project) =
        if cfg!(target_os = "macos") { ("cmd-k", "cmd-n", "cmd-shift-n") } else { ("ctrl-k", "ctrl-n", "ctrl-shift-n") };
    let ctx = Some(PALETTE_CONTEXT);
    cx.bind_keys([
        KeyBinding::new(palette, ToggleCommandPalette, None),
        KeyBinding::new(agent, NewAgent, None),
        KeyBinding::new(project, NewProject, None),
        KeyBinding::new("down", SelectNext, ctx),
        KeyBinding::new("up", SelectPrev, ctx),
        KeyBinding::new("ctrl-n", SelectNext, ctx),
        KeyBinding::new("ctrl-p", SelectPrev, ctx),
        KeyBinding::new("tab", SelectNext, ctx),
        KeyBinding::new("shift-tab", SelectPrev, ctx),
    ]);
}
