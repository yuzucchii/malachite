//! The window's root view: titlebar, dock, status bar, the
//! nav overlay (dialogs + palette), the system overlay, the settings dialog
//! and context menus, plus layout / appearance persistence and the "reveal
//! the right panel" glue.
//!
//! Submodules:
//! * `chrome` — context menus for every [`Surface`] (`popup`, `run_command`,
//!   `menu_view`), the tab menu and the "Parallel chats" layout.
//! * `titlebar` — the [`titlebar::TitleBar`] entity (own entity: it re-renders
//!   only when its breadcrumb changes).
//! * `history` — back / forward between visited rooms.
//! * `widgets` — launcher targets and tab matching (`WidgetTargets`, reveal).
//! * `appearance` — zoom / contrast / reduce transparency (`ui.appearance`).
//! * `clone` — the clone-project folder dialog.
//! * `settings` (+ `usage`) — the settings dialog (Usage, Providers &
//!   subscriptions, Layout & appearance); `accounts` — the model-account book.
//! * `explorer` (kind `files`) — project files over `ListFiles` / `ReadFile`.
//! * `terminal` (+ `session`, `shell`, `live`, `pty`, `screen`, `palette`, `wire`, `state`, `toolbar`; kind `terminal`) — the terminal
//!   widget, several instances: the simulated shell on the mock, real line-mode commands on the daemon.
//! * `status` (+ `system`) — the status bar and its telemetry entities.
//! * `compat_banner` — the row under the titlebar that says when mlcd and this app do not fit (and its button);
//!   `updates` — Settings → Updates & About and the status-bar chip (docs/specs/updates.md §9).
//! * `skills` (kind `skills`) — one agent's skills shelf: install, scan report, load (permanent), the held
//!   grant decision and "New agent without skills" (docs/specs/skills.md section 15.2).
//! * `orchestration` (kind `orchestration`), `tools` (+ `inbox`; kinds
//!   `approvals`, `outbox`) — delegation, approvals and the delivery queue.

mod accounts;
mod agents_settings;
mod appearance;
mod chrome;
mod clone;
mod compat_banner;
mod corner_settings;
mod explorer;
mod header_settings;
mod history;
pub(crate) mod media_backend;
mod orchestration;
mod placement_settings;
mod providers;
mod settings;
mod skills;
mod status;
mod terminal;
pub(crate) use terminal::bind_keys as terminal_keys;
mod titlebar;
mod tools;
mod updates;
mod widgets;

use std::time::Duration;

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement as _, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled as _, Subscription, Task, Window, div,
};
use mlc_protocol::{CategoryId, ChannelKind, Room};
use mlc_ui_nav::NavOverlay;
use mlc_ui_state::{AppStore, StoreEvent, Surface};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::{Direction, Dock, DockEvent, KindTraits, LayoutSnapshot, TabId, WidgetRegistry};
use serde_json::Value;

use crate::layout::{LAYOUT_SETTING, default_layout, parse_saved_layout};

pub use appearance::{APPEARANCE_SETTING, Appearance};
pub use settings::Page as SettingsPage;
pub(crate) use titlebar::traffic_light_position;

gpui::actions!(
    malachite,
    [
        /// Quit the app (cmd-q).
        Quit,
        /// Replace the dock layout with the default one.
        ResetLayout,
        /// Hide the error shown in the status bar.
        DismissError,
        /// Show sub-zero's Processes widget.
        ShowProcesses,
        /// Show sub-zero's Daemons widget.
        ShowDaemons,
        /// Open or focus a terminal; from inside one, go back to the pane it came from (cmd-shift-t, ctrl-`).
        ToggleTerminal,
        /// Open (or focus) a terminal widget.
        ShowTerminal,
        /// Open another terminal widget (cmd-alt-t).
        NewTerminal,
        /// Show the project files widget (cmd-shift-e).
        ShowFiles,
        /// Show the approvals inbox (cmd-shift-a).
        ShowApprovals,
        /// Show the delivery queue (cmd-shift-o).
        ShowDeliveryQueue,
        /// Open (or close) the settings dialog (cmd-,).
        OpenSettings,
        /// Open the "Quick create" menu under the titlebar (cmd-shift-p).
        QuickCreate,
        /// Open the dock's view launcher (cmd-t outside the dock, e.g. in the terminal).
        OpenViewPicker,
        /// Open the command palette scoped to commands.
        OpenCommands,
        /// Larger text (cmd-=).
        ZoomIn,
        /// Smaller text (cmd--).
        ZoomOut,
        /// Default text size (cmd-0).
        ZoomReset,
        /// Go back to the previously visited room (cmd-[).
        NavigateBack,
        /// Go forward again (cmd-]).
        NavigateForward,
    ]
);

/// How long layout changes settle before they are written to `ui.layout`.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(800);
/// How often widget-internal state (collapsed sidebar sections, agent scope,
/// pinned rooms, …) is checked for changes: widgets have no "state changed"
/// signal, so the dock snapshot is compared periodically.
pub const LAYOUT_POLL: Duration = Duration::from_secs(2);

/// A widget kind the app registers: (kind, minimum size, hidden from the
/// launcher, launcher keywords, tab icon). Every one is a tool view.
type AppKind = (&'static str, (f32, f32), bool, &'static str, &'static str);
/// Dock traits and tab icons of the app's own kinds. The modules only
/// register factories; the traits live here so a module rewrite cannot drop them.
const APP_KINDS: [AppKind; 5] = [
    ("files", (260., 260.), false, "explorer project folders tree", mlc_ui_kit::icons::FOLDER_OPEN),
    ("orchestration", (340., 320.), false, "delegate team route parallel agents", mlc_ui_kit::icons::PROCESS_TREE),
    ("approvals", (302., 276.), true, "permissions inbox requests", mlc_ui_kit::icons::SHIELD),
    ("outbox", (302., 276.), true, "delivery queue outbox", mlc_ui_kit::icons::OUTBOX),
    (skills::KIND, (300., 280.), false, "skills shelf skill.md agent plugins commands load", skills::ICON),
];

/// Register the app's own widget kinds (`files`, `orchestration`,
/// `approvals`, `outbox`) with traits and icons. Called by [`crate::init`]
/// before any window loads a saved layout.
pub(crate) fn register_widgets(cx: &mut App) {
    accounts::install(cx);
    explorer::register(cx);
    orchestration::register(cx);
    tools::register(cx);
    skills::register(cx);
    terminal::register(cx);
    #[cfg(target_os = "macos")]
    mlc_ui_sim::register(cx);
    let registry = cx.default_global::<WidgetRegistry>();
    for (kind, min, hidden, keywords, icon) in APP_KINDS {
        registry
            .set_traits(
                kind,
                KindTraits { min_size: Some(min), tool: true, hidden_from_launcher: hidden, keywords: keywords.into(), ..Default::default() },
            )
            .set_icon(kind, icon);
    }
    registry.set_traits(terminal::KIND, terminal::kind_traits()).set_icon(terminal::KIND, mlc_ui_kit::icons::TERMINAL);
    // "New terminal": another instance next to the ones already open.
    cx.on_action(|_: &NewTerminal, cx| {
        crate::for_main_window(cx, |root, window, cx| root.when_idle(window, cx, |root, window, cx| root.new_terminal(window, cx)));
    });
    cx.bind_keys([gpui::KeyBinding::new(if cfg!(target_os = "macos") { "cmd-alt-t" } else { "ctrl-alt-t" }, NewTerminal, None)]);
}

/// The launcher's per-kind targets (installed as `WidgetTargets`).
pub(crate) fn widget_targets(kind: &str, cx: &App) -> Vec<mlc_ui_workspace::WidgetTarget> {
    widgets::targets(kind, cx)
}

pub struct MalachiteRoot {
    store: Entity<AppStore>,
    /// Status-bar data last rendered.
    status: status::StatusSnapshot,
    /// The compatibility banner's session state (dismissed, button running).
    banner: compat_banner::BannerUi,
    dock: Entity<Dock>,
    overlay: Entity<NavOverlay>,
    /// "Apply new UI" card + rollback notice (mlc-ui-system).
    system_overlay: Entity<mlc_ui_system::SystemOverlay>,
    titlebar: Entity<titlebar::TitleBar>,
    history: history::History,
    /// Status-bar sources beyond the store (telemetry, the active chat's usage).
    monitor: status::Monitor,
    /// A terminal tab exists (refreshed on every layout change).
    terminal_open: bool,
    /// The terminal tab used last (`ShowTerminal` / `ToggleTerminal` go back to it).
    last_terminal: Option<TabId>,
    /// The pane that had focus before a terminal took it (what Escape in the terminal returns to).
    terminal_return: Option<mlc_ui_workspace::PaneId>,
    settings: Option<settings::Settings>,
    popup: Option<chrome::Popup>,
    menu_focus: FocusHandle,
    /// Bounds of the dock, for keyboard-opened menus.
    anchors: chrome::MenuAnchors,
    clone_dialog: Option<(Entity<clone::CloneProjectDialog>, Subscription)>,
    appearance: Appearance,
    /// The user changed the appearance before the persisted one arrived.
    user_changed_appearance: bool,
    /// Last layout we either loaded or saved; changes equal to it are ignored.
    last_layout: Value,
    /// The persisted layout has been fetched (or failed to load).
    layout_loaded: bool,
    /// The user changed the layout before the persisted one arrived.
    user_changed_layout: bool,
    /// The user changed the header buttons in this run (`ui.pane_header`): a connection must not undo it.
    header_chosen: bool,
    /// `ui.pane_header` was read once: what the dock shows is no longer the defaults for want of an answer.
    header_loaded: bool,
    save_task: Option<Task<()>>,
    /// Last layout written to (or read from) `ui.layout`.
    saved_layout: Option<Value>,
    _poll: Task<()>,
    _subs: Vec<Subscription>,
}

impl MalachiteRoot {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let overlay = mlc_ui_nav::overlay(cx);
        let system_overlay = mlc_ui_system::overlay(cx);
        let dock = cx.new(|cx| Dock::from_snapshot(default_layout(), window, cx));
        let last_layout = dock.read(cx).snapshot(cx).to_json();
        let root = cx.entity().downgrade();
        let titlebar = cx.new(|cx| titlebar::TitleBar::new(root, store.clone(), dock.clone(), overlay.clone(), cx));
        let monitor = status::Monitor::new(window, cx);

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&dock, window, |this, _dock, ev: &DockEvent, window, cx| match ev {
            DockEvent::LayoutChanged => {
                this.terminal_open = this.has_terminal(cx);
                this.check_layout(cx);
                this.sync_forum_selection(cx);
            }
            DockEvent::TabMenu { tab, position } => this.open_tab_menu(*tab, *position, window, cx),
            DockEvent::HeaderPrefsChanged(prefs) => this.header_prefs_changed(prefs, cx),
            DockEvent::WidgetClosed(_) | DockEvent::TabClosed(_) => {}
        }));
        // Persist pending changes before the window goes away (closing the
        // last window quits the app, and by then this view is gone).
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.flush(cx));
            true
        });
        subs.push(cx.on_release(|this, cx| this.flush(cx)));
        subs.push(cx.subscribe_in(&store, window, |this, _store, ev: &StoreEvent, window, cx| {
            match ev {
                StoreEvent::SelectionChanged(Some(room)) => {
                    this.history.visit(*room);
                    this.reveal_room(*room, window, cx);
                }
                // A new connection is a new daemon: its compatibility banner is judged anew, even one that
                // was dismissed.
                StoreEvent::Connection(state) => {
                    // A (re)connection: the saved header buttons may have changed meanwhile (or never been saved).
                    if state.is_connected() {
                        this.load_header_prefs(cx);
                    }
                    if this.banner.connection(state) {
                        cx.notify();
                    }
                }
                StoreEvent::ShowSkills(agent) => this.open_skills(*agent, window, cx),
                StoreEvent::SettingChanged(key) => this.agents_setting_changed(key, cx),
                _ => {}
            }
        }));
        // Clicking a forum in the sidebar (or a forum room being selected)
        // asks for a forum panel. Idempotent: reveal, don't re-focus.
        subs.push(cx.subscribe_in(&overlay, window, |this, _, _: &mlc_ui_nav::RevealForum, window, cx| {
            this.reveal_kind("forum", window, cx);
            this.sync_forum_selection(cx);
        }));
        // Palette panel commands.
        subs.push(cx.subscribe_in(&overlay, window, |this, _, panel: &mlc_ui_nav::OpenPanel, window, cx| {
            if panel.0 == "terminal" {
                this.open_terminal(None, window, cx);
            } else {
                this.focus_kind(panel.0, window, cx);
            }
        }));
        // Re-render only when the status bar's data changed; the dock, the
        // titlebar and the widgets observe the store themselves.
        subs.push(cx.observe(&store, |this, store, cx| {
            let status = status::StatusSnapshot::of(store.read(cx));
            if status != this.status {
                this.banner.follow(status.banner.as_ref());
                this.status = status;
                cx.notify();
            }
        }));
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LAYOUT_POLL).await;
                if this.update(cx, |this, cx| this.check_layout(cx)).is_err() {
                    break;
                }
            }
        });

        let status = status::StatusSnapshot::of(store.read(cx));
        let connection = status.connection.clone();
        let mut this = Self {
            store,
            status,
            banner: compat_banner::BannerUi::new(connection),
            dock,
            overlay,
            system_overlay,
            titlebar,
            history: history::History::default(),
            monitor,
            terminal_open: false,
            last_terminal: None,
            terminal_return: None,
            settings: None,
            popup: None,
            menu_focus: cx.focus_handle(),
            anchors: chrome::MenuAnchors::default(),
            clone_dialog: None,
            appearance: Appearance::default(),
            user_changed_appearance: false,
            last_layout,
            layout_loaded: false,
            user_changed_layout: false,
            header_chosen: false,
            header_loaded: false,
            save_task: None,
            saved_layout: None,
            _poll: poll,
            _subs: subs,
        };
        this.load_layout(window, cx);
        this.load_appearance(window, cx);
        this.load_corners(window, cx);
        this.load_placement(window, cx);
        this.load_header_prefs(cx);
        chrome::blur_settings::load(cx);
        this
    }

    /// The window's dock.
    pub fn dock(&self) -> &Entity<Dock> {
        &self.dock
    }

    /// Whether nothing modal is open (palette, dialogs, launcher, settings,
    /// a context menu): global shortcuts that change the view only act then.
    /// Nav's own shortcuts are guarded separately ([`Self::capture_nav_action`]).
    fn is_idle(&self, cx: &App) -> bool {
        self.popup.is_none()
            && self.settings.is_none()
            && self.clone_dialog.is_none()
            && !self.overlay.read(cx).is_open()
            && !self.dock.read(cx).launcher_is_open()
    }

    /// Run a view-changing shortcut unless something modal is open.
    pub(crate) fn when_idle(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>)) {
        if self.is_idle(cx) {
            f(self, window, cx);
        }
    }

    /// Settings or the clone dialog is open. Both paint above nav's overlay
    /// (Settings at a higher priority, the clone dialog after it).
    fn app_dialog_open(&self) -> bool {
        self.settings.is_some() || self.clone_dialog.is_some()
    }

    /// Capture phase of the actions that open a nav modal from anywhere:
    /// nav's global `ToggleCommandPalette` (cmd-k), `NewAgent` (cmd-n) and
    /// `NewProject` (cmd-shift-n), also in the menu bar, and the app's
    /// `OpenCommands`. They run before nav's global handlers, which cannot
    /// see app state. A context menu closes first and gives focus back, so the
    /// palette or dialog that opens next returns focus there. While Settings
    /// or the clone dialog is open the action is swallowed: the nav modal
    /// would open underneath them and take keyboard focus.
    fn capture_nav_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_popup(window, cx);
        if self.app_dialog_open() {
            cx.stop_propagation();
        }
    }

    /// Something modal opened or closed: the titlebar hides its tooltips while
    /// a menu or dialog is up. Deferred: the titlebar reads the root.
    fn chrome_changed(&self, cx: &mut Context<Self>) {
        let titlebar = self.titlebar.clone();
        cx.defer(move |cx| titlebar.update(cx, |t, cx| t.refresh(cx)));
    }

    /// Mark the visible forum without changing the room shown by the chat.
    fn sync_forum_selection(&self, cx: &mut Context<Self>) {
        let id = self
            .dock
            .read(cx)
            .active_widget()
            .and_then(|widget| widget.downcast::<mlc_ui_nav::ForumWidget>())
            .and_then(|forum| forum.read(cx).forum(cx));
        self.overlay.update(cx, |o, cx| o.set_active_forum(id, cx));
    }

    /// The room of the active chat tab (a pinned chat can be active without
    /// changing the selection), else the selected room.
    fn active_room(&self, cx: &App) -> Option<Room> {
        self.dock
            .read(cx)
            .active_widget()
            .and_then(|w| w.downcast::<mlc_ui_chat::ChatWidget>())
            .and_then(|chat| chat.read(cx).room())
            .or(self.store.read(cx).selected_room)
    }

    /// Fetch `ui.layout` and restore it unless the user already rearranged things.
    fn load_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(LAYOUT_SETTING.into(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.layout_loaded = true;
                if let Ok(Some(value)) = &result {
                    this.saved_layout = Some(value.clone());
                }
                match result {
                    Ok(Some(value)) if !this.user_changed_layout => {
                        let known: Vec<SharedString> =
                            cx.default_global::<WidgetRegistry>().kinds().into_iter().map(|k| k.kind).collect();
                        match parse_saved_layout(value, |k| known.iter().any(|x| x.as_ref() == k)) {
                            Some(snap) => this.apply_layout(snap, window, cx),
                            None => tracing::warn!("ignoring unusable saved layout `{LAYOUT_SETTING}`"),
                        }
                    }
                    Ok(_) => {
                        if this.user_changed_layout {
                            this.schedule_save(cx);
                        }
                    }
                    Err(e) => tracing::warn!("could not load the saved layout: {e}"),
                }
            });
        })
        .detach();
    }

    fn apply_layout(&mut self, snap: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.update(cx, |d, cx| d.restore(snap, window, cx));
        // The LayoutChanged emitted by `restore` must not count as a user change.
        self.last_layout = self.dock.read(cx).snapshot(cx).to_json();
        cx.notify();
    }

    /// Replace the layout with [`default_layout`] and persist it (open
    /// terminals close with it, ending their commands).
    pub fn reset_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_terminal = None;
        self.apply_layout(default_layout(), window, cx);
        self.user_changed_layout = true;
        self.schedule_save(cx);
    }

    /// Note a layout / widget state change (schedules a debounced save).
    fn check_layout(&mut self, cx: &mut Context<Self>) {
        let json = self.dock.read(cx).snapshot(cx).to_json();
        if json != self.last_layout {
            self.last_layout = json;
            self.user_changed_layout = true;
            if self.layout_loaded {
                self.schedule_save(cx);
            }
        }
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.save_now(cx));
        }));
    }

    /// Write the current layout to `ui.layout` (fire and forget; skipped
    /// when it equals what was last saved).
    pub fn save_now(&mut self, cx: &mut Context<Self>) { self.write_layout(cx) }

    /// App quit: save the layout and end what the window owns (terminal sessions).
    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        self.save_now(cx);
        self.end_terminals(cx);
    }

    /// Save on window close / release / quit: only once the persisted layout
    /// was loaded (or the user changed it), so a window closed while loading
    /// never overwrites the saved layout with the default one.
    fn flush(&mut self, cx: &mut App) {
        if self.layout_loaded || self.user_changed_layout {
            self.write_layout(cx);
        }
    }

    fn write_layout(&mut self, cx: &mut App) {
        self.save_task = None;
        let json = self.dock.read(cx).snapshot(cx).to_json();
        self.last_layout = json.clone();
        if self.saved_layout.as_ref() == Some(&json) {
            return;
        }
        self.saved_layout = Some(json.clone());
        self.store.update(cx, |s, cx| s.set_setting(LAYOUT_SETTING.into(), json, cx)).detach();
    }

    /// Make sure a chat panel showing `room` is visible: prefer a chat pinned
    /// to that room, else one that follows the selection; open one if needed.
    fn reveal_room(&mut self, room: Room, window: &mut Window, cx: &mut Context<Self>) {
        // A forum channel itself is not a chat room: show its posts instead.
        let is_forum = room.thread.is_none()
            && self.store.read(cx).channel(room.channel).is_some_and(|c| c.kind == ChannelKind::Forum);
        if is_forum {
            mlc_ui_nav::focus_forum(Some(room.channel), cx);
            self.reveal_kind("forum", window, cx);
            return;
        }
        // Hidden tabs hold no widget (the dock rebuilds it from its saved
        // state when shown), so match chats by their tabs' saved state.
        let room_json = serde_json::to_value(room).unwrap_or(Value::Null);
        let target = {
            let dock = self.dock.read(cx);
            let chats: Vec<(TabId, Value)> = dock
                .tabs()
                .into_iter()
                .filter(|t| t.kind_str() == mlc_ui_chat::CHAT_KIND)
                .map(|t| (t.id(), t.save_state(cx)))
                .collect();
            chats
                .iter()
                .find(|(_, s)| s.get("room") == Some(&room_json))
                .or_else(|| chats.iter().find(|(_, s)| s.get("room").is_none()))
                .map(|(t, _)| *t)
        };
        self.show_tab_or_open(target, mlc_ui_chat::CHAT_KIND, false, window, cx);
    }

    /// Activate `tab` (rebuilding its widget if hidden; with `focus` also when
    /// it is already shown, which focuses it), or open a new widget of `kind`
    /// in the content pane when there is none.
    fn show_tab_or_open(&mut self, tab: Option<TabId>, kind: &str, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        match tab {
            Some(tab) => {
                if focus || !self.dock.read(cx).is_tab_visible(tab) {
                    self.dock.update(cx, |d, cx| d.activate_tab(tab, window, cx));
                }
            }
            None => {
                let pane = self.content_pane(cx);
                self.dock.update(cx, |d, cx| {
                    d.open_kind(kind, Value::Null, pane, window, cx);
                });
            }
        }
    }

    /// Bring up a widget of `kind` and focus it (activating the tab that
    /// matches the selection, else opening one in the content pane). Used by
    /// the View menu, palette panel commands and KDL `open_widget`.
    pub fn show_kind(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_kind(kind, window, cx);
    }

    fn focus_kind(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal(kind, true, window, cx);
    }

    /// Make a widget of `kind` visible without stealing focus from a visible one.
    pub(crate) fn reveal_kind(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal(kind, false, window, cx);
    }

    fn reveal(&mut self, kind: &str, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if kind == terminal::KIND {
            // Terminals have several instances and their own placement.
            self.open_terminal(None, window, cx);
            return;
        }
        let existing = widgets::matching_tab(self.dock.read(cx), kind, cx);
        if existing.is_none() && kind == "sidebar" {
            // Projects go back to the left edge, not into the chat's pane.
            let leftmost = self.dock.read(cx).layout().pane_ids().first().copied();
            self.dock.update(cx, |d, cx| {
                let sidebar = WidgetRegistry::build("sidebar", Value::Null, window, cx);
                d.add_widget_split(sidebar, leftmost, Direction::Left, window, cx);
            });
            return;
        }
        // The forum reveal repeats on every forum click: never re-focus it.
        self.show_tab_or_open(existing, kind, focus && kind != "forum", window, cx);
    }

    /// Show `kind` pinned to project `category`: a tab already pinned there,
    /// else a new one in the content pane.
    fn inspect(&mut self, kind: &str, category: CategoryId, window: &mut Window, cx: &mut Context<Self>) {
        let state = serde_json::json!({ "category": category.to_string() });
        let existing = self.dock.read(cx).find_tab_matching(kind, &state, cx);
        match existing {
            Some(tab) => {
                self.dock.update(cx, |d, cx| d.activate_tab(tab, window, cx));
            }
            None => {
                let pane = self.content_pane(cx);
                self.dock.update(cx, |d, cx| {
                    d.open_kind(kind, state, pane, window, cx);
                });
            }
        }
    }

    /// Show the Skills panel pinned to `agent`: a tab already pinned there, else a new one in the content pane.
    pub(crate) fn open_skills(&mut self, agent: mlc_protocol::AgentId, window: &mut Window, cx: &mut Context<Self>) {
        let state = serde_json::json!({ "agent": agent.to_string() });
        match self.dock.read(cx).find_tab_matching(skills::KIND, &state, cx) {
            Some(tab) => {
                self.dock.update(cx, |d, cx| d.activate_tab(tab, window, cx));
            }
            None => {
                let pane = self.content_pane(cx);
                self.dock.update(cx, |d, cx| {
                    d.open_kind(skills::KIND, state, pane, window, cx);
                });
            }
        }
    }

    /// Pane to open new content panels in: the chat's pane, else the active one.
    fn content_pane(&self, cx: &App) -> Option<mlc_ui_workspace::PaneId> {
        let dock = self.dock.read(cx);
        dock.find_tab_by_kind(mlc_ui_chat::CHAT_KIND).and_then(|t| dock.locate_tab(t)).map(|(p, _)| p)
    }

    /// Clear the error shown in the status bar.
    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.clear_error(cx));
    }

    /// Whether a terminal widget is open (shown or hidden behind another tab).
    pub fn is_terminal_open(&self) -> bool {
        self.terminal_open
    }

    /// `ToggleTerminal`: open or focus a terminal; from inside one, back to the previous pane.
    pub fn toggle_terminal_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_terminal(window, cx);
    }

    /// Open (or focus) a terminal widget (`ShowTerminal`).
    pub fn show_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_terminal(None, window, cx);
    }

    /// Keys nobody else handled: Tab traversal and Shift+F10 / the Menu key
    /// (the active room's menu, else the workspace menu, anchored in the
    /// focused pane). Handled here, at the bottom of the bubble phase, instead
    /// of as key bindings: bindings run before raw key handlers and would
    /// steal Tab from the composer and Shift+F10 from inputs and lists.
    fn unhandled_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.control || m.platform || m.alt || m.function {
            return;
        }
        match ev.keystroke.key.as_str() {
            "tab" if self.is_idle(cx) => {
                if m.shift {
                    window.focus_prev(cx)
                } else {
                    window.focus_next(cx)
                }
            }
            _ if chrome::context_key(ev) && self.is_idle(cx) => {
                let target = self.active_room(cx).map(Surface::Room).unwrap_or(Surface::Workspace);
                let position = self.keyboard_anchor(window, cx);
                self.popup(target, position, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for MalachiteRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status_bar = self.render_status_bar(window, cx);
        let banner = self.render_compat_banner(cx);
        let settings = self.settings_view(window, cx);
        let menu = self.menu_view(window, cx);
        let clone = self.clone_dialog.as_ref().map(|(d, _)| d.clone());
        let t = cx.theme();
        let caption = t.metrics.caption_height();
        div()
            .id("malachite-root")
            .key_context("Malachite")
            .role(gpui::Role::Application)
            .aria_label("Malachite")
            .on_key_down(cx.listener(Self::unhandled_key))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| this.popup(Surface::Workspace, ev.position, window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenViewPicker, window, cx| {
                this.when_idle(window, cx, |this, window, cx| this.dock.update(cx, |d, cx| d.open_launcher(window, cx)))
            }))
            // Every focused element is under the root (deferred overlays keep
            // their parent's dispatch node), so these see each dispatch first.
            .capture_action(cx.listener(|this, _: &mlc_ui_nav::ToggleCommandPalette, window, cx| this.capture_nav_action(window, cx)))
            .capture_action(cx.listener(|this, _: &mlc_ui_nav::NewAgent, window, cx| this.capture_nav_action(window, cx)))
            .capture_action(cx.listener(|this, _: &mlc_ui_nav::NewProject, window, cx| this.capture_nav_action(window, cx)))
            .capture_action(cx.listener(|this, _: &OpenCommands, window, cx| this.capture_nav_action(window, cx)))
            .size_full()
            .flex()
            .flex_col()
            // The window frame (the dock paints no background; its gutters show this).
            .bg(t.frame(self.appearance.opaque()))
            .text_color(t.colors.text)
            .text_size(t.metrics.text_base)
            // UI font with the Phosphor fallback, so icon code points resolve everywhere.
            .font(t.ui_font())
            // Own entity, memoized: it re-renders when its breadcrumb changes
            // (and on window resize / refresh), not with the root.
            .child(self.titlebar.clone().cached(StyleRefinement::default().w_full().h(caption).flex_none()))
            // Not a toast: it stays while mlcd and this app do not fit.
            .children(banner)
            // Memoized: the dock re-renders only when it (or a widget in it)
            // notifies, not for status-bar changes.
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .on_children_prepainted({
                        let dock = self.anchors.dock.clone();
                        move |bounds, _, _| dock.set(bounds.first().copied())
                    })
                    .child(self.dock.clone().cached(StyleRefinement::default().size_full())),
            )
            .child(status_bar)
            .child(self.overlay.clone())
            .child(self.system_overlay.clone())
            .children(settings)
            .children(clone)
            .children(menu)
    }
}

/// Open a context menu for `target` in this window (the `ContextMenu` global).
pub(crate) fn show_context_menu(target: Surface, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    if let Some(Some(root)) = window.root::<MalachiteRoot>() {
        root.update(cx, |r, cx| r.popup(target, position, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use mlc_protocol::{AgentId, ChangesetId, ChangesetInfo, Event};
    use mlc_ui_state::{MockOptions, MockSource};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    /// Removes the test's data dir (created by the KDL library) on drop.
    struct TestHome(std::path::PathBuf);
    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The root renders only the status bar from the store: it is not
    /// re-rendered (notified) for store changes the status bar doesn't show.
    #[gpui::test]
    fn root_rerenders_only_for_status_changes(cx: &mut TestAppContext) {
        let home = TestHome(std::env::temp_dir().join(format!("mlc-ui-app-root-test-{}", std::process::id())));
        // SAFETY: the only test in this binary that reads MLC_HOME.
        unsafe { std::env::set_var("MLC_HOME", &home.0) };
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let store = cx.update(|cx| crate::init(Arc::new(src.clone()), cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.categories.len() == 2 && !s.agents.is_empty()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
        vcx.run_until_parked();

        let notified = Rc::new(Cell::new(0usize));
        let n = notified.clone();
        let _sub = vcx.update(|_, cx| cx.observe(&root, move |_, _| n.set(n.get() + 1)));
        let (rev, other_cat) = store.read_with(vcx, |s, _| (s.revision, s.categories[1].id));

        // Unrelated: navigation, commits.
        store.update(vcx, |s, cx| s.select_category(Some(other_cat), cx));
        src.emit(Event::Committed {
            category: other_cat,
            changeset: ChangesetInfo {
                id: ChangesetId::from_hex(&"ef".repeat(32)).unwrap(),
                parents: vec![],
                author: mlc_protocol::Author::Human,
                branch: "main".into(),
                message: "unrelated".into(),
                created_ms: 1,
                files_changed: 1,
            },
        });
        vcx.run_until_parked();
        assert!(store.read_with(vcx, |s, _| s.revision) > rev);
        assert_eq!(notified.get(), 0, "root re-rendered for an unrelated store change");

        // An error shows in the status bar: re-rendered, and again when dismissed.
        let failed = store.update(vcx, |s, cx| s.stop_agent(AgentId::new(), cx));
        vcx.run_until_parked();
        drop(failed);
        assert!(notified.get() > 0);
        assert!(root.read_with(vcx, |r, _| r.status.error.is_some()));
        notified.set(0);
        root.update(vcx, |r, cx| r.dismiss_error(cx));
        vcx.run_until_parked();
        assert!(notified.get() > 0);
        assert!(root.read_with(vcx, |r, _| r.status.error.is_none()));

        // The status bar's system sampler ticks every 5 s in its own entity:
        // never a root re-render.
        notified.set(0);
        vcx.executor().advance_clock(Duration::from_secs(20));
        vcx.run_until_parked();
        assert_eq!(notified.get(), 0, "root re-rendered for a telemetry tick");
    }
}
