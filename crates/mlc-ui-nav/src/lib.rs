//! # mlc-ui-nav — Discord-style navigation widgets
//!
//! * [`SidebarWidget`] (`"sidebar"`): projects (categories) with search,
//!   filters, sort, pins and drag reorder; `#` channels, forums with nested
//!   posts and relative times, agent presence dots and state, attention
//!   highlight for pending permissions, and a + menu per project.
//! * [`ForumWidget`] (`"forum"`): post cards of a forum with search, views,
//!   sort and "New post".
//! * [`AgentsWidget`] (`"agents"`): agents with state, model, permission mode,
//!   tokens, pending permission requests, an inspector and stop.
//! * [`CommandPalette`] (`"palette"` when docked; ⌘K overlay on macOS, Ctrl+K
//!   elsewhere): fuzzy jump to any room or agent, plus create commands and
//!   panels.
//! * Dialogs (new project, channel/forum, post, spawn agent, rename, channel
//!   icon and color, confirms) opened with [`open_dialog`] and drawn by the global [`NavOverlay`].
//!   The spawn and edit dialogs say what the chosen model can do ([`CapabilitiesBlock`]); an agent's
//!   card details carry the same as a line of badges ([`AgentCaps`]).
//! * Context menus are raised with [`mlc_ui_state::show_menu`] and drawn by
//!   the app's handler.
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
mod build_space;
mod capabilities;
mod dialogs;
mod forms;
mod forum;
mod icon_dialog;
mod keys;
mod overlay;
mod palette;
mod palette_model;
mod sidebar;
mod status;
mod swarms;
mod time;
mod tree;

pub use agents::{
    AgentScope, AgentsWidget, FireAgentRequested, FireDialog, activity_rank, agents_for_panel, fire_button, fired_note, permission_summary,
    rehire,
};
pub use build_space::BuildSpace;
pub use capabilities::{AgentCaps, AgentCapsLine, CapabilitiesBlock, SPAWN_CHOICE_FIX, row_reason};
pub use dialogs::{AgentEditDialog, CategoryDialog, ChannelDialog, ConfirmDialog, PostDialog, RenameDialog, SpawnAgentDialog, default_provider};
pub use forms::{
    AGENT_NAMES, DialogRequest, EditForm, SpawnForm, Tri, TuningForm, build_patch, effort_view, key_choices, provider_choices,
    SpawnRequest, build_spawn, default_model_for, derive_post_title, dir_name,
    expand_home, normalize_channel_name, parse_tags, suggest_agent_name, truncate_chars, validate_category, validate_channel,
    validate_post,
};
pub use forum::{ForumWidget, resolve_forum};
pub use icon_dialog::ChannelIconDialog;
pub use overlay::{
    ActiveDialog, NavOverlay, OpenPanel, RevealForum, active_dialog, close_dialog, close_palette, focus_forum, focused_forum,
    is_palette_open, open_commands, open_dialog, open_palette, overlay, toggle_palette,
};
pub use palette::{CommandPalette, ExternalPanels, PALETTE_CONTEXT, PanelShortcuts};
pub use palette_model::{PaletteAction, PaletteGroup, PaletteItem, Ranked, match_item, palette_items, rank_items};
pub use sidebar::{ProjectScrollbar, SidebarWidget, tree_options_from_state, tree_options_to_state};
pub use status::{
    AgentActivity, PERMISSION_MODES, PROVIDERS, agent_label_long, agent_label_short, agent_state_long, agent_state_short, fallback_model,
    permission_mode_index, permission_mode_label, provider_label,
};
pub use time::{format_count, format_relative, format_relative_long};
pub use tree::{AgentBrief, DEFAULT_THREAD_LIMIT, NavRow, RoomFlags, TreeOptions, flatten_tree, sorted_threads};

use gpui::{App, AppContext as _, Context, Entity, Global, KeyBinding, Subscription, actions};
use mlc_ui_kit::icons;
use mlc_ui_state::AppStore;
use mlc_ui_workspace::{AnyWidget, KindTraits, WidgetRegistry};

/// Observe the store but run `f` only when the navigation metadata changed
/// ([`mlc_ui_state::StoreState::meta_revision`]: rooms, agents, permissions,
/// unread counts, selection, previews, auth, connection), not on message
/// deltas, commits or sub-zero updates, which nav widgets don't show.
pub(crate) fn observe_meta_with<T: 'static>(
    store: &Entity<AppStore>,
    cx: &mut Context<T>,
    mut f: impl FnMut(&mut T, &mut Context<T>) + 'static,
) -> Subscription {
    let mut seen = store.read(cx).meta_revision;
    cx.observe(store, move |this, store, cx| {
        let rev = store.read(cx).meta_revision;
        if rev != seen {
            seen = rev;
            f(this, cx);
        }
    })
}

/// [`observe_meta_with`], and also when a workflow is new or ended: what folds the agents of a workflow
/// (`swarms.rs`) shows that.
pub(crate) fn observe_swarms_with<T: 'static>(
    store: &Entity<AppStore>,
    cx: &mut Context<T>,
    mut f: impl FnMut(&mut T, &mut Context<T>) + 'static,
) -> Subscription {
    let mut seen = (store.read(cx).meta_revision, swarms::signal(store.read(cx)));
    cx.observe(store, move |this, store, cx| {
        let now = (store.read(cx).meta_revision, swarms::signal(store.read(cx)));
        if now != seen {
            seen = now;
            f(this, cx);
        }
    })
}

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
/// `WidgetRegistry` with their dock traits and tab icons, the global action
/// handlers for [`ToggleCommandPalette`], [`NewAgent`] and [`NewProject`], and
/// key bindings (cmd-k, cmd-n, cmd-shift-n on macOS, ctrl elsewhere;
/// up/down/ctrl-n/ctrl-p inside the palette). Call after `mlc_ui_kit::init`
/// and `AppStore::init`. Widget registration is repeated on every call;
/// actions and keys are only installed once.
pub fn register(cx: &mut App) {
    let registry = cx.default_global::<WidgetRegistry>();
    registry
        .register_with(
            "sidebar",
            "Projects",
            KindTraits { min_size: Some((248., 300.)), frameless: true, hidden_from_launcher: true, ..Default::default() },
            |state, window, cx| AnyWidget::new(cx.new(|cx| SidebarWidget::new(state, window, cx))),
        )
        .set_icon("sidebar", icons::SIDEBAR);
    registry
        .register_with(
            "forum",
            "Forum",
            KindTraits { min_size: Some((340., 264.)), hidden_from_launcher: true, ..Default::default() },
            |state, window, cx| AnyWidget::new(cx.new(|cx| ForumWidget::new(state, window, cx))),
        )
        .set_icon("forum", icons::FORUM);
    registry
        .register_with(
            "agents",
            "Agents",
            KindTraits {
                min_size: Some((360., 300.)),
                tool: true,
                keywords: "manage permissions status".into(),
                ..Default::default()
            },
            |state, window, cx| AnyWidget::new(cx.new(|cx| AgentsWidget::new(state, window, cx))),
        )
        .set_icon("agents", icons::AGENT);
    registry
        .register_with(
            "palette",
            "Jump to",
            KindTraits { hidden_from_launcher: true, ..Default::default() },
            |_state, _window, cx| AnyWidget::new(cx.new(|cx| CommandPalette::new(true, cx))),
        )
        .set_icon("palette", icons::SEARCH);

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

    let (palette, agent, project) = if cfg!(target_os = "macos") {
        ("cmd-k", "cmd-n", "cmd-shift-n")
    } else {
        ("ctrl-k", "ctrl-n", "ctrl-shift-n")
    };
    let ctx = Some(PALETTE_CONTEXT);
    cx.bind_keys([
        KeyBinding::new(palette, ToggleCommandPalette, None),
        KeyBinding::new(agent, NewAgent, None),
        KeyBinding::new(project, NewProject, None),
        KeyBinding::new("down", SelectNext, ctx),
        KeyBinding::new("up", SelectPrev, ctx),
        KeyBinding::new("ctrl-n", SelectNext, ctx),
        KeyBinding::new("ctrl-p", SelectPrev, ctx),
    ]);
}
