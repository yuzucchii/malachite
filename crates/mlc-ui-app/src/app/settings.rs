//! The settings dialog: Usage, Providers & subscriptions, Layout &
//! appearance (with the font licenses), Storage (`settings/storage.rs`) and Updates & About (`updates.rs`,
//! cmd-9: versions, signed releases, the update controls).
//!
//! Entry points (wired from `app.rs` / `chrome.rs` / `titlebar.rs`):
//! * [`Page`] — which page to show; re-exported as `crate::SettingsPage`.
//! * [`Settings`] — the open dialog's state, `MalachiteRoot::settings`
//!   (`None` = closed; the root treats `Some` as modal).
//! * `MalachiteRoot::open_settings(page, window, cx)` — opens (or switches
//!   page); called by the gear button, `Surface::Layout` / `Surface::Providers`
//!   menus, `Surface::Settings(page)` (chat's "Open Settings" next to a fix), the
//!   "Settings…" row. Closes any context menu first.
//! * `MalachiteRoot::toggle_settings(window, cx)` — the `OpenSettings` action (cmd-,).
//! * `MalachiteRoot::close_settings(window, cx)` — returns focus where it was.
//! * `MalachiteRoot::settings_view(window, cx) -> Option<AnyElement>` —
//!   rendered by the root above the dock.
//! * Appearance goes through `MalachiteRoot::{appearance, set_appearance,
//!   zoom, toggle_contrast, toggle_reduce_transparency}` (persisted).
//!
//! What the pages offer depends on the source (G6). On the mock source the
//! dialog is the design preview: demo subscriptions ([`super::accounts`])
//! with environments, quota windows and countdowns, dollar estimates, add /
//! edit / remove / pin to the status bar and a simulated sign-in. On the
//! daemon it signs in for real (`AppStore::login`, then the browser) and out,
//! stores API keys for providers without a browser sign-in (xAI, custom
//! providers), and shows token counts reported by the agents (Claude Code
//! runs on the user's own subscription: no cost). Both offer the default
//! provider for new agents and favorite models.
//!
//! The root re-renders only for status-bar changes, so the open dialog
//! watches the store's `meta_revision` (auth, agents, prefs, models) and the
//! account book; nothing is watched while it is closed.
//!
//! Models (cmd-4, `capabilities_settings.rs`) is its own entity: the helpers, web search and every model's
//! capabilities; it watches the store itself.
#[path = "capabilities_settings.rs"]
mod capabilities_settings;
#[path = "permissions_settings.rs"]
mod permissions_settings;
#[path = "mcp_settings.rs"]
mod mcp_settings;
#[path = "pragma_settings.rs"]
mod pragma_settings;
mod storage;
mod usage;

use std::time::{Duration, Instant};

use gpui::{prelude::*, *};
use mlc_protocol::{AuthState, AuthStatus, ProviderId, Request};
use mlc_ui_kit::{InputEvent, ScrollExt as _, Select, SelectEvent, SelectOption, TextInput, Tooltip, icons as ic};
use mlc_ui_nav::provider_label;
use mlc_ui_state::{AppStore, Surface};
use mlc_ui_theme::{Accent, ActiveTheme as _, Colors, ReadingWidth, keys};

use super::MalachiteRoot;
use super::accounts::{self, Accounts, ENVIRONMENTS, demo_providers};
use super::appearance::{Appearance, ZOOM_RANGE};
use super::chrome::Command;
use super::updates;

/// A settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Usage,
    Providers,
    /// API keys of every provider, web search keys (`providers.rs`).
    Keys,
    Layout,
    /// Versions, signed releases, update controls and the custom-UI line (`updates.rs`).
    Updates,
    /// When agents summarize their earlier turns (`agents_settings.rs`).
    Agents,
    /// The vision and audio helpers, PDF text, web search and what every model can do (`capabilities_settings.rs`).
    Models,
    /// Blocked commands with what agents do instead, approvals ahead of time, the approval timeout
    /// (`permissions_settings.rs`).
    Permissions,
    /// The MCP servers agents get tools from (`mcp_settings.rs`).
    Mcp,
    /// What Malachite uses on the disk, recommendations and cleaning (`settings/storage.rs`).
    Storage,
}

/// The tabs in order: (page, name, icon, selector slug `settings-tab:<slug>`,
/// the digit of its shortcut). A page without one is opened from the list: no shortcut moves for a new page.
const PAGES: [(Page, &str, &str, &str, Option<char>); 10] = [
    (Page::Usage, "Usage", ic::USAGE, "usage", Some('1')),
    (Page::Providers, "Providers", ic::PLUG, "providers", Some('2')),
    (Page::Keys, "API keys", ic::KEY, "keys", Some('3')),
    (Page::Models, "Models", ic::CAPABILITY, "models", Some('4')),
    (Page::Agents, "Context", ic::CONTEXT, "agents", Some('5')),
    (Page::Permissions, "Permissions", ic::SHIELD, "permissions", Some('6')),
    (Page::Mcp, "MCP servers", ic::PLUG, "mcp", None),
    (Page::Layout, "Appearance", ic::PALETTE, "layout", Some('7')),
    (Page::Storage, "Storage", ic::DISK, "storage", Some('8')),
    (Page::Updates, "Updates", ic::DOWNLOAD, "updates", Some('9')),
];

/// Names pages had before, which a daemon or an older message may still send.
const FORMER_NAMES: [(&str, Page); 6] = [
    ("API keys & search", Page::Keys),
    ("Providers & subscriptions", Page::Providers),
    ("Agents & context", Page::Agents),
    ("Layout & appearance", Page::Layout),
    ("Updates & About", Page::Updates),
    ("Agents", Page::Agents),
];

/// The groups of the list: the page each one starts at, and its name.
const GROUPS: [(Page, &str); 3] = [(Page::Usage, "Models and accounts"), (Page::Agents, "Agents"), (Page::Layout, "Application")];

impl Page {
    /// The page whose tab slug or name is `page`, any case ("models", "Keys", "API keys & search"); else the first
    /// tab's page (`Surface::Settings` from chat and nav, which cannot name the app's pages).
    pub fn named(page: &str) -> Page {
        let page = page.trim();
        PAGES
            .iter()
            .find(|(_, name, _, slug, _)| slug.eq_ignore_ascii_case(page) || name.eq_ignore_ascii_case(page))
            .map(|p| p.0)
            .or_else(|| FORMER_NAMES.iter().find(|(name, _)| name.eq_ignore_ascii_case(page)).map(|p| p.1))
            .unwrap_or(PAGES[0].0)
    }
}

/// The dialog's largest size. Its parts: a title bar, the pages at the left, the open page at the right.
const DIALOG_MAX_WIDTH: f32 = 1180.;
const DIALOG_MAX_HEIGHT: f32 = 780.;
const TITLE_BAR: f32 = 54.;
/// The list of pages with names, plus this much per zoom step; and with icons only (the name is in the tooltip).
const SIDEBAR: f32 = 244.;
const SIDEBAR_PER_ZOOM: f32 = 14.;
const SIDEBAR_ICONS: f32 = 56.;
/// From this dialog width (plus [`NAMED_PER_ZOOM`] per zoom step) the list shows the names.
const NAMED_FROM: f32 = 820.;
const NAMED_PER_ZOOM: f32 = 40.;

/// How the dialog divides a window: every page takes its inset from here, so all of them line up.
#[derive(Clone, Copy)]
struct Frame {
    width: Pixels,
    height: Pixels,
    sidebar: Pixels,
    named: bool,
    /// The page has little room: smaller insets, narrower controls.
    compact: bool,
    inset: f32,
}

impl Frame {
    fn of(viewport: Size<Pixels>, zoom: f32) -> Self {
        let zoom = zoom.max(0.);
        let width = (viewport.width - px(64.)).min(px(DIALOG_MAX_WIDTH));
        let height = (viewport.height - px(64.)).min(px(DIALOG_MAX_HEIGHT));
        let named = width >= px(NAMED_FROM + zoom * NAMED_PER_ZOOM);
        let sidebar = px(if named { SIDEBAR + zoom * SIDEBAR_PER_ZOOM } else { SIDEBAR_ICONS });
        let compact = width - sidebar < px(780. + zoom * 40.);
        Self { width, height, sidebar, named, compact, inset: if compact { 18. } else { PAGE_INSET } }
    }
}

/// The scroller of a settings page: the same inset, spacing and visible scrollbar on every page.
pub(super) fn page_scroll(id: &'static str, inset: f32, cx: &App) -> mlc_ui_kit::ScrollArea {
    stack()
        .flex_1()
        .min_h_0()
        .scroll_y(id)
        .scrollbar(cx.theme().colors.scrollbar)
        .px(px(inset))
        .py(px(PAGE_VERTICAL))
        .gap(px(SECTION_GAP))
}

/// The digit of a page's shortcut (`secondary-<digit>`): its place in the list.
fn page_shortcut(page: Page) -> Option<char> { PAGES.iter().find(|p| p.0 == page).and_then(|p| p.4) }

fn page_of_digit(digit: &str) -> Option<Page> { PAGES.iter().find(|p| p.4.is_some_and(|d| digit.chars().eq([d]))).map(|p| p.0) }

/// What the Usage page measures (Cost and Limits are demo only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Metric {
    Cost,
    Tokens,
    Limits,
}

/// What an open inline form edits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    /// Add (`id: None`) or edit a demo subscription.
    Plan { id: Option<usize>, env: usize },
    /// Store an API key in the daemon (`busy` while the request runs).
    ApiKey { busy: bool },
}

struct Editor {
    edit: Edit,
    provider: ProviderId,
    input: Entity<TextInput>,
    error: Option<SharedString>,
    _submit: Subscription,
}

/// The select that adds a favorite model of one provider.
struct FavoriteSelect {
    provider: ProviderId,
    select: Entity<Select>,
    _changed: Subscription,
}

/// The open settings dialog.
pub(super) struct Settings {
    pub(super) page: Page,
    metric: Metric,
    /// Provider whose section the Providers page shows first ("Manage").
    manage: Option<ProviderId>,
    editor: Option<Editor>,
    /// Demo subscription awaiting removal confirmation.
    remove: Option<usize>,
    /// Font licenses expanded (Layout page).
    licenses: bool,
    /// Daemon sign-in waiting for the browser.
    pending: Option<ProviderId>,
    /// The "Add a favorite" select of each provider on the Providers page.
    favorites: Vec<FavoriteSelect>,
    cancel_remove: FocusHandle,
    pub(super) focus: FocusHandle,
    previous: Option<FocusHandle>,
    refreshed: Option<Instant>,
    /// What only the Updates & About page needs (`updates.rs`).
    pub(super) updates: updates::PageState,
    /// What only the Agents & context page needs (`agents_settings.rs`).
    pub(super) agents: super::agents_settings::PageState,
    /// The Pragma section of that page, made when the page first opens (`pragma_settings.rs`).
    pragma: Option<Entity<pragma_settings::PragmaSection>>,
    /// The Models page, made when it first opens (`capabilities_settings.rs`).
    models: Option<capabilities_settings::Models>,
    /// The Permissions page, made when it first opens (`permissions_settings.rs`).
    permissions: Option<permissions_settings::Permissions>,
    /// The MCP servers page, made when it first opens (`mcp_settings.rs`).
    mcp: Option<mcp_settings::Mcp>,
    /// The Storage page, made when it first opens (`settings/storage.rs`).
    storage: Option<Entity<storage::StoragePage>>,
    _watch: [Subscription; 2],
    _refreshed: Option<Task<()>>,
    _tick: Option<Task<()>>,
}

#[derive(Clone)]
enum Act {
    Close,
    Page(Page),
    Metric(Metric),
    Refresh,
    Pin(Option<usize>),
    DefaultProvider(ProviderId),
    SignIn(ProviderId),
    SignOut(ProviderId),
    /// The old inline key form. Keys are managed on the API keys page now (an API key is not an account); the form
    /// stays reachable by this action only.
    #[allow(dead_code)]
    ApiKey(ProviderId),
    Manage(ProviderId),
    Edit(ProviderId, Option<usize>),
    Env(usize),
    Save,
    Cancel,
    Remove(usize),
    Favorite(String),
    Run(Command),
    Zoom(i8),
    Contrast,
    ReduceTransparency,
    Light(bool),
    Accent(Accent),
    Reading(ReadingWidth),
    Licenses,
}

/// How long "Refreshed" stays in the header.
const REFRESHED_FOR: Duration = Duration::from_secs(4);

impl MalachiteRoot {
    /// Open the settings on `page` (or switch to it).
    pub fn open_settings(&mut self, page: Page, w: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_popup(w, cx);
        if self.settings.is_some() {
            return self.settings_action(Act::Page(page), w, cx);
        }
        let demo = self.is_demo(cx);
        let focus = cx.focus_handle();
        self.settings = Some(Settings {
            page,
            metric: if demo { Metric::Limits } else { Metric::Tokens },
            manage: None,
            editor: None,
            remove: None,
            licenses: false,
            pending: None,
            favorites: Vec::new(),
            cancel_remove: cx.focus_handle().tab_stop(true),
            focus: focus.clone(),
            previous: w.focused(cx),
            refreshed: None,
            updates: updates::PageState::default(),
            agents: Default::default(),
            pragma: None,
            models: None,
            permissions: None,
            mcp: None,
            storage: None,
            _watch: self.watch_settings(cx),
            _refreshed: None,
            _tick: demo.then(|| tick_countdowns(cx)),
        });
        w.focus(&focus, cx);
        self.chrome_changed(cx);
        self.sync_favorites(cx);
        if page == Page::Updates {
            self.updates_opened(cx);
        }
        if page == Page::Agents {
            self.agents_opened(cx);
            self.pragma_opened(w, cx);
        }
        if page == Page::Models {
            self.models_opened(w, cx);
        }
        if page == Page::Permissions {
            self.permissions_opened(w, cx);
        }
        if page == Page::Mcp {
            self.mcp_opened(cx);
        }
        if page == Page::Storage {
            self.storage_opened(false, cx);
        }
        cx.notify();
    }

    /// Open the settings (Layout page) or close them.
    pub fn toggle_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            self.close_settings(w, cx);
        } else {
            self.open_settings(Page::Layout, w, cx);
        }
    }

    /// Close the settings; focus returns where it was.
    pub fn close_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = self.settings.take() {
            if let Some(prev) = settings.previous {
                w.focus(&prev, cx);
            }
            self.chrome_changed(cx);
            cx.notify();
        }
    }

    /// Whether the settings dialog is open.
    pub fn is_settings_open(&self) -> bool {
        self.settings.is_some()
    }

    /// The open settings page.
    pub fn settings_page(&self) -> Option<Page> {
        self.settings.as_ref().map(|s| s.page)
    }

    /// The mock source: the dialog is the design preview (G6).
    fn is_demo(&self, cx: &App) -> bool {
        self.store.read(cx).source_name() == "mock"
    }

    /// Re-render the open dialog when its data changes: store metadata
    /// (not streamed tokens) and the account book.
    fn watch_settings(&self, cx: &mut Context<Self>) -> [Subscription; 2] {
        let mut seen = self.store.read(cx).meta_revision;
        let store = cx.observe(&self.store, move |this, store, cx| {
            let s = store.read(cx);
            // The update status moves without touching the metadata (download progress, a release applied):
            // the Updates page compares what it shows itself.
            let updates_moved = this.settings.as_mut().is_some_and(|d| d.page == Page::Updates && d.updates.watch(s));
            if s.meta_revision == seen {
                if updates_moved {
                    cx.notify();
                }
                return;
            }
            seen = s.meta_revision;
            let Some(d) = this.settings.as_mut() else { return };
            if let Some(p) = &d.pending
                && s.auth_for(p).is_some_and(|a| !matches!(a.state, AuthState::SignedOut))
            {
                d.pending = None;
            }
            this.sync_favorites(cx);
            cx.notify();
        });
        let book = accounts::book(cx);
        let accounts = cx.observe(&book, |this, _, cx| {
            if this.settings.is_some() {
                cx.notify()
            }
        });
        [store, accounts]
    }

    /// One select per provider with models, holding those that are not favorites yet.
    fn sync_favorites(&mut self, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let mut wanted: Vec<(ProviderId, Vec<SelectOption>)> = Vec::new();
        for m in s.models.iter() {
            let at = wanted.iter().position(|(p, _)| *p == m.provider).unwrap_or_else(|| {
                wanted.push((m.provider.clone(), Vec::new()));
                wanted.len() - 1
            });
            if !s.prefs.favorite_models.contains(&m.id) {
                let option = SelectOption::new(m.id.clone(), m.display_name.clone());
                wanted[at].1.push(if m.id == m.display_name { option } else { option.detail(m.id.clone()) });
            }
        }
        let Some(d) = self.settings.as_mut() else { return };
        let mut old = std::mem::take(&mut d.favorites);
        let mut favorites = Vec::with_capacity(wanted.len());
        for (provider, options) in wanted {
            if let Some(i) = old.iter().position(|f| f.provider == provider) {
                let kept = old.swap_remove(i);
                kept.select.update(cx, |select, cx| select.set_options(options, cx));
                favorites.push(kept);
                continue;
            }
            let name = format!("Add a favorite model of {}", provider_label(&provider));
            let select = cx.new(|cx| Select::new(options, cx).field(name).placeholder("Add a favorite…").width(px(260.)));
            let _changed = cx.subscribe(&select, |root, select, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(_, id) = ev;
                let id = id.to_string();
                // The model leaves the list; the select offers the next one.
                select.update(cx, |select, cx| select.set_selected(None, cx));
                root.store.update(cx, |s, cx| s.toggle_favorite_model(&id, cx));
            });
            favorites.push(FavoriteSelect { provider, select, _changed });
        }
        if let Some(d) = self.settings.as_mut() {
            d.favorites = favorites;
        }
    }

    fn settings_action(&mut self, action: Act, w: &mut Window, cx: &mut Context<Self>) {
        let demo = self.is_demo(cx);
        let Some(d) = self.settings.as_mut() else { return };
        if !matches!(action, Act::Remove(_)) {
            d.remove = None
        }
        if !matches!(action, Act::Cancel) {
            d.updates.cancel_confirm();
        }
        match action {
            Act::Close => return self.close_settings(w, cx),
            Act::Page(page) => {
                d.page = page;
                d.manage = None;
                d.editor = None;
                w.focus(&d.focus, cx);
                if page == Page::Updates {
                    self.updates_opened(cx);
                }
                if page == Page::Agents {
                    self.agents_opened(cx);
                    self.pragma_opened(w, cx);
                }
                if page == Page::Models {
                    self.models_opened(w, cx);
                }
                if page == Page::Permissions {
                    self.permissions_opened(w, cx);
                }
                if page == Page::Mcp {
                    self.mcp_opened(cx);
                }
                if page == Page::Storage {
                    self.storage_opened(false, cx);
                }
            }
            Act::Manage(provider) => {
                d.page = Page::Providers;
                d.manage = Some(provider);
                d.editor = None;
                w.focus(&d.focus, cx);
            }
            Act::Metric(metric) => d.metric = metric,
            Act::Refresh => {
                d.refreshed = Some(Instant::now());
                d._refreshed = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(REFRESHED_FOR).await;
                    let _ = this.update(cx, |root, cx| {
                        if root.settings.is_some() {
                            cx.notify()
                        }
                    });
                }));
                self.store.update(cx, |s, cx| {
                    s.refresh_auth(cx).detach();
                    s.list_models(None, cx).detach();
                });
                let page = d.page;
                if page == Page::Models {
                    self.models_opened(w, cx);
                }
                if page == Page::Permissions {
                    self.permissions_opened(w, cx);
                }
                if page == Page::Mcp {
                    self.mcp_opened(cx);
                }
                if page == Page::Storage {
                    self.storage_opened(true, cx);
                }
                // The status bar's memory / disk / process readings too.
                self.monitor.refresh(cx);
            }
            Act::Pin(id) => accounts::edit(cx, |a| a.pinned = id),
            Act::DefaultProvider(provider) => self.store.update(cx, |s, cx| s.set_preferred_provider(Some(provider), cx)),
            Act::SignIn(provider) => {
                // The mock signs in by itself; its URL leads nowhere.
                if !demo {
                    d.pending = Some(provider.clone());
                }
                let task = self.store.update(cx, |s, cx| s.login(provider.clone(), cx));
                cx.spawn(async move |this, cx| match task.await {
                    Ok(url) if !demo && !url.is_empty() => cx.update(|cx| cx.open_url(&url)),
                    Ok(_) => {}
                    // The store reports the error in the status bar.
                    Err(_) => {
                        let _ = this.update(cx, |root, cx| {
                            if let Some(d) = root.settings.as_mut()
                                && d.pending.as_ref() == Some(&provider)
                            {
                                d.pending = None;
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
            }
            Act::SignOut(provider) => {
                d.pending = None;
                self.store.update(cx, |s, cx| s.logout(provider, cx)).detach();
            }
            Act::ApiKey(provider) => self.open_editor(provider, Edit::ApiKey { busy: false }, String::new(), w, cx),
            Act::Edit(provider, id) => {
                let book = accounts::book(cx);
                let plan = book.read(cx).plans.iter().find(|p| Some(p.id) == id).map(|p| (p.name.clone(), p.env));
                let (name, env) = plan.unwrap_or_default();
                self.open_editor(provider, Edit::Plan { id, env }, name, w, cx);
            }
            Act::Env(env) => {
                if let Some(Editor { edit: Edit::Plan { env: current, .. }, .. }) = &mut d.editor {
                    *current = env;
                }
            }
            Act::Save => self.save_editor(w, cx),
            Act::Cancel => {
                d.editor = None;
                d.updates.cancel_confirm();
                w.focus(&d.focus, cx);
            }
            Act::Remove(id) => {
                d.editor = None;
                if d.remove == Some(id) {
                    d.remove = None;
                    w.focus(&d.focus, cx);
                    accounts::edit(cx, |a| a.remove(id));
                } else {
                    d.remove = Some(id);
                    w.focus(&d.cancel_remove, cx);
                }
            }
            Act::Favorite(model) => {
                self.store.update(cx, |s, cx| s.toggle_favorite_model(&model, cx));
            }
            Act::Licenses => d.licenses = !d.licenses,
            Act::Run(command) => {
                self.close_settings(w, cx);
                self.run_command(command, Surface::Layout, w, cx);
            }
            Act::Zoom(step) => self.zoom(step, w, cx),
            Act::Contrast => self.toggle_contrast(w, cx),
            Act::ReduceTransparency => self.toggle_reduce_transparency(w, cx),
            Act::Light(light) => self.set_appearance(Appearance { light, ..self.appearance }, w, cx),
            Act::Accent(accent) => self.set_appearance(Appearance { accent, ..self.appearance }, w, cx),
            Act::Reading(width) => self.set_appearance(Appearance { width, ..self.appearance }, w, cx),
        }
        cx.notify();
    }

    fn open_editor(&mut self, provider: ProviderId, edit: Edit, text: String, w: &mut Window, cx: &mut Context<Self>) {
        let label = provider_label(&provider);
        let input = cx.new(|cx| {
            let input = TextInput::single_line(cx);
            match edit {
                Edit::ApiKey { .. } => input.field(format!("{label} API key")).placeholder("Paste an API key").masked(true),
                Edit::Plan { .. } => input.field("Subscription name").placeholder("Subscription name").with_text(text),
            }
        });
        w.focus(&input.read(cx).focus_handle(cx), cx);
        let submit = cx.subscribe_in(&input, w, |this, _, ev: &InputEvent, w, cx| {
            if matches!(ev, InputEvent::Submit(_)) {
                this.settings_action(Act::Save, w, cx)
            }
        });
        if let Some(d) = self.settings.as_mut() {
            d.editor = Some(Editor { edit, provider, input, error: None, _submit: submit });
        }
    }

    fn save_editor(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.settings.as_ref().and_then(|d| d.editor.as_ref()) else { return };
        let (edit, provider, text) = (e.edit, e.provider.clone(), e.input.read(cx).text().trim().to_string());
        match edit {
            Edit::Plan { id, env } => {
                let result = accounts::edit(cx, |a| a.save(id, provider, &text, env));
                let Some(d) = self.settings.as_mut() else { return };
                match result {
                    Ok(()) => {
                        d.editor = None;
                        w.focus(&d.focus, cx);
                    }
                    Err(message) => {
                        if let Some(e) = &mut d.editor {
                            e.error = Some(message.into());
                            w.focus(&e.input.read(cx).focus_handle(cx), cx);
                        }
                    }
                }
            }
            Edit::ApiKey { busy: true } => {}
            Edit::ApiKey { busy: false } => {
                let Some(e) = self.settings.as_mut().and_then(|d| d.editor.as_mut()) else { return };
                if text.is_empty() {
                    e.error = Some("Paste an API key first.".into());
                    return;
                }
                e.edit = Edit::ApiKey { busy: true };
                e.error = None;
                let task = self.store.update(cx, |s, cx| s.call(Request::SetApiKey { provider: provider.clone(), key: text }, cx));
                cx.spawn_in(w, async move |this, cx| {
                    let result = task.await;
                    let _ = this.update_in(cx, |root, w, cx| {
                        let Some(d) = root.settings.as_mut() else { return };
                        let Some(e) = d.editor.as_mut().filter(|e| e.provider == provider && matches!(e.edit, Edit::ApiKey { .. })) else {
                            return;
                        };
                        match result {
                            Ok(_) => {
                                d.editor = None;
                                w.focus(&d.focus, cx);
                            }
                            Err(message) => {
                                e.edit = Edit::ApiKey { busy: false };
                                e.error = Some(message.into());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn settings_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.settings else { return };
        let mods = ev.keystroke.modifiers;
        let secondary = if cfg!(target_os = "macos") { mods.platform } else { mods.control };
        let action = match ev.keystroke.key.as_str() {
            "escape" if !mods.modified() => {
                // A list of the Storage page goes back to the page first.
                if d.page == Page::Storage && d.storage.clone().is_some_and(|s| s.update(cx, |s, cx| s.back(w, cx))) {
                    cx.stop_propagation();
                    return;
                }
                if d.editor.is_some() || d.remove.is_some() || d.updates.confirming() {
                    Act::Cancel
                } else {
                    Act::Close
                }
            }
            "tab" if !secondary && !mods.alt => {
                if mods.shift { w.focus_prev(cx) } else { w.focus_next(cx) }
                // Keep focus inside the dialog.
                if !d.focus.contains_focused(w, cx) {
                    w.focus(&d.focus, cx)
                }
                cx.stop_propagation();
                return;
            }
            digit if secondary && let Some(page) = page_of_digit(digit) => Act::Page(page),
            _ => return,
        };
        self.settings_action(action, w, cx);
        cx.stop_propagation();
    }
}

/// Wake when a demo countdown changes and re-render if it is on screen
/// (Usage › Limits). Ends with the dialog (the task is the dialog's).
fn tick_countdowns(cx: &mut Context<MalachiteRoot>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let Some(wait) = cx.update(|cx| accounts::read(cx).and_then(Accounts::next_countdown_change)) else { return };
            cx.background_executor().timer(wait).await;
            let open = this.update(cx, |root, cx| {
                let Some(d) = &root.settings else { return false };
                if d.page == Page::Usage && d.metric == Metric::Limits {
                    cx.notify();
                }
                true
            });
            if !matches!(open, Ok(true)) {
                return;
            }
        }
    })
}

/// The provider preselected for new agents: the saved preference, else what
/// the spawn dialog would pick.
fn preferred_provider(s: &AppStore) -> ProviderId {
    s.prefs
        .preferred_provider
        .clone()
        .unwrap_or_else(|| mlc_ui_nav::default_provider(s, s.source_name()).parse().unwrap_or(ProviderId::ClaudeCode))
}

/// The account a provider's browser sign-in uses, for providers whose sign-in
/// Malachite runs in the browser (OAuth); `None` = the provider takes an API
/// key. Mirrors `mlc_auth::ProviderAuthConfig` (crates/mlc-auth/src/manager.rs):
/// `ProviderAuthConfig::openai()` is the only config with `oauth`. A provider
/// that gains an OAuth config there gets one arm here and nothing else.
fn browser_sign_in(p: &ProviderId) -> Option<&'static str> {
    match p {
        ProviderId::OpenAi => Some("ChatGPT"),
        _ => None,
    }
}

const PAGE_INSET: f32 = 40.;
pub(super) const PAGE_VERTICAL: f32 = 32.;
pub(super) const SECTION_GAP: f32 = 32.;
pub(super) const SECTION_INNER: f32 = 12.;
pub(super) const ROW_HEIGHT: f32 = 60.;
pub(super) const ROW_INSET: f32 = 20.;

pub(super) fn page_heading(title: impl Into<SharedString>, description: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    line().flex_none().min_h(px(52.)).gap(px(12.)).child(
        stack()
            .flex_1()
            .min_w_0()
            .gap(px(6.))
            .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::SEMIBOLD).child(title.into()))
            .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(description.into())),
    )
}

fn provider_heading(p: &ProviderId, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let mark = mlc_ui_kit::provider_mark::provider_mark(&p.mark_key(), &provider_label(p), px(20.), cx);
    line()
        .flex_none()
        .min_h(px(32.))
        .gap(px(9.))
        .child(mark)
        .child(div().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.prose_size()).child(provider_label(p)))
        .child(spacer())
}

pub(super) fn table(c: &Colors) -> Div {
    stack().flex_none().rounded(px(10.)).border_1().border_color(c.border).bg(c.surface).overflow_hidden()
}

pub(super) fn cell() -> Div {
    stack().flex_1().min_w_0().gap(px(4.))
}

fn subscription(name: &str, env: usize, pinned: bool, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    cell()
        .child(
            line()
                .gap(px(6.))
                .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(name.to_owned()))
                .when(pinned, |v| v.child(glyph(ic::PIN).text_color(t.colors.accent))),
        )
        .child(div().text_size(t.metrics.text_xs).text_color(t.colors.text_muted).child(ENVIRONMENTS[env]))
}

/// A table row with an icon and a muted message.
pub(super) fn notice(icon: &'static str, message: impl Into<SharedString>, cx: &App) -> Div {
    let (t, message) = (cx.theme(), message.into());
    line()
        .min_h(px(ROW_HEIGHT))
        .px(px(ROW_INSET))
        .gap(px(8.))
        .text_size(t.metrics.text_sm)
        .text_color(t.colors.text_muted)
        .child(glyph(icon))
        .child(div().flex_1().min_w_0().child(mlc_ui_kit::select::words(message.clone(), message)))
}

fn grouped(n: u128) -> String {
    let mut digits = n.to_string();
    let mut at = digits.len();
    while at > 3 {
        at -= 3;
        digits.insert(at, ',');
    }
    digits
}

// Demo prices in dollars per million tokens are also microdollars per token.
const INPUT_RATE: u128 = 2;
const OUTPUT_RATE: u128 = 8;

fn amounts(metric: Metric, (input, output): (u128, u128)) -> [u128; 3] {
    let (i, o) = if metric == Metric::Cost { (input * INPUT_RATE, output * OUTPUT_RATE) } else { (input, output) };
    [i, o, i + o]
}

// Use the same number of decimals throughout a table, retaining sub-cent usage.
fn precision(rows: &[[u128; 3]]) -> usize {
    (2..6).find(|&places| rows.iter().flatten().all(|n| n % 10u128.pow(6 - places) == 0)).unwrap_or(6) as usize
}

fn totals(rows: &[[u128; 3]]) -> [u128; 3] {
    std::array::from_fn(|i| rows.iter().map(|row| row[i]).sum())
}

fn values(amounts: [u128; 3], decimals: Option<usize>) -> [String; 3] {
    amounts.map(|n| match decimals {
        None => grouped(n),
        Some(places) => {
            let fraction = format!("{:06}", n % 1_000_000);
            format!("${}.{}", grouped(n / 1_000_000), &fraction[..places])
        }
    })
}

pub(super) fn line() -> Div {
    div().flex().items_center()
}
pub(super) fn stack() -> Div {
    div().flex().flex_col()
}
fn spacer() -> Div {
    div().flex_1().min_w_0()
}
pub(super) fn glyph(icon: &'static str) -> Div {
    div().flex_none().font_family(ic::FONT).text_size(px(17.)).child(icon)
}

/// A focusable, clickable row control without content (see [`button`]).
fn control(id: impl Into<ElementId>, label: SharedString, selected: bool, selectable: bool, cx: &Context<MalachiteRoot>) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    let hover = if selected { c.selected } else { c.hover };
    let (ink, focus) = (c.text, c.focus);
    line()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .when(selectable, |d| d.aria_selected(selected))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex_none()
        .h(t.metrics.control_height() + px(2.))
        .gap(px(8.))
        .px(px(12.))
        .rounded(t.metrics.radius_sm)
        .border_1()
        .border_color(transparent_black())
        .whitespace_nowrap()
        .text_color(if selected { c.text } else { c.text_muted })
        .font_weight(FontWeight::MEDIUM)
        .when(selected, |d| d.bg(c.selected))
        .hover(move |s| s.bg(hover).text_color(ink))
        .focus_visible(move |s| s.border_color(focus).text_color(ink))
}

fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    icon: &'static str,
    selected: bool,
    action: Act,
    cx: &Context<MalachiteRoot>,
) -> Stateful<Div> {
    let label = label.into();
    let selectable = matches!(
        &action,
        Act::Page(_) | Act::Metric(_) | Act::Env(_) | Act::Pin(_) | Act::DefaultProvider(_) | Act::Contrast | Act::ReduceTransparency | Act::Light(_) | Act::Reading(_)
    );
    control(id, label.clone(), selected, selectable, cx)
        .when(!icon.is_empty(), |d| d.child(glyph(icon)))
        .child(label)
        .on_click(cx.listener(move |root, _, w, cx| {
            cx.stop_propagation();
            root.settings_action(action.clone(), w, cx)
        }))
}

fn symbol(id: &'static str, label: &'static str, icon: &'static str, act: Act, cx: &Context<MalachiteRoot>) -> Stateful<Div> {
    button(id, "", icon, false, act, cx).aria_label(label).px_0().gap_0().w(px(32.)).justify_center()
}

/// The provider's accent for charts. Only the tint: the mark itself is `mlc_ui_kit::provider_mark`.
fn provider_tint(p: &ProviderId, c: &Colors) -> Hsla {
    match p.mark_key().as_str() {
        "chatgpt" => c.text,
        "claude-code" => mlc_ui_theme::color_for("Quill"),
        "xai" => mlc_ui_theme::color_for("Bolt"),
        _ => c.info,
    }
}

impl MalachiteRoot {
    pub(super) fn settings_view(&self, w: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.settings.as_ref()?;
        let fallback;
        let book = match accounts::read(cx) {
            Some(book) => book,
            None => {
                fallback = Accounts::from_auth(&[]);
                &fallback
            }
        };
        let demo = book.is_demo();
        let t = cx.theme();
        let c = &t.colors;
        let viewport = w.viewport_size();
        let Frame { width, height, sidebar, named, compact, inset } = Frame::of(viewport, self.appearance.zoom as f32);
        let mut pages = stack()
            .flex_none()
            .w(sidebar)
            .scroll_y("settings-pages")
            .gap(px(2.))
            .p(px(12.))
            .bg(c.sidebar.alpha(1.))
            .border_r_1()
            .border_color(c.border);
        for (i, (page, label, icon, slug, _)) in PAGES.into_iter().enumerate() {
            // A name above each group; a rule in its place when the list shows icons only.
            if let Some((_, group)) = GROUPS.iter().find(|(first, _)| *first == page) {
                if i > 0 {
                    pages = pages.child(div().flex_none().h(px(1.)).mx(px(if named { 10. } else { 4. })).my(px(10.)).bg(c.border));
                }
                if named {
                    pages = pages.child(
                        line()
                            .flex_none()
                            .h(px(28.))
                            .px(px(12.))
                            .text_size(t.metrics.text_xs)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c.text_faint)
                            .child(*group),
                    );
                }
            }
            let selected = d.page == page;
            let tab = control(("section", i), label.into(), selected, true, cx)
                .debug_selector(move || format!("settings-tab:{slug}"))
                .w_full()
                .h(px(36.))
                .gap(px(12.))
                .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                .child(glyph(icon).w(px(18.)).text_color(if selected { c.text } else { c.text_faint }))
                .map(|tab| if named { tab.child(div().min_w_0().truncate().child(label)) } else { tab.px_0().justify_center() })
                .map(|tab| match page_shortcut(page) {
                    Some(digit) => tab.tooltip(Tooltip::with_meta(label, keys::label(&format!("secondary-{digit}")))),
                    None => tab.tooltip(Tooltip::text(label)),
                })
                .on_click(cx.listener(move |root, _, w, cx| {
                    cx.stop_propagation();
                    root.settings_action(Act::Page(page), w, cx)
                }));
            pages = pages.child(tab);
        }
        let recent = d.refreshed.is_some_and(|start| start.elapsed() < REFRESHED_FOR);
        let note = if recent { Some("Refreshed") } else { demo.then_some("Local preview") };
        let header = line()
            .flex_none()
            .gap(px(4.))
            .h(px(TITLE_BAR))
            .pl(px(20.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c.border)
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("Settings"))
            .child(spacer())
            .when_some(note, |h, note| {
                h.child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).mr(px(6.)).child(note))
            })
            .when(!matches!(d.page, Page::Layout | Page::Updates), |h| {
                h.child(
                    symbol("refresh-data", "Refresh status", if recent { ic::CHECK } else { ic::REFRESH }, Act::Refresh, cx)
                        .debug_selector(|| "settings:refresh".into())
                        .tooltip(Tooltip::text("Refresh status")),
                )
            })
            .child(
                symbol("close-settings", "Close settings", ic::CLOSE, Act::Close, cx)
                    .debug_selector(|| "settings:close".into())
                    .tooltip(Tooltip::with_meta("Close settings", keys::label("escape"))),
            );
        let content = match d.page {
            Page::Usage => self.usage_view(d, book, compact, inset, cx),
            Page::Providers => self.providers_view(d, book, inset, cx),
            Page::Keys => self.keys_view(d, inset, cx),
            Page::Layout => self.layout_view(d, inset, cx),
            Page::Updates => self.updates_view(d, inset, cx),
            Page::Agents => self.agents_view(d, inset, cx),
            Page::Models => self.models_view(d, inset, cx),
            Page::Permissions => self.permissions_view(d, inset, cx),
            Page::Mcp => self.mcp_view(d, inset, cx),
            Page::Storage => storage::view(d),
        };
        let card = stack()
            .id("settings-dialog")
            .debug_selector(|| "settings-dialog".into())
            .role(Role::Dialog)
            .aria_label("Malachite settings")
            .track_focus(&d.focus)
            .tab_group()
            .occlude()
            .on_key_down(cx.listener(Self::settings_key))
            .w(width)
            .h(height)
            .overflow_hidden()
            // Opaque, whatever the window's translucency: nothing behind a dialog shows through it.
            .bg(c.surface.alpha(1.))
            .border_1()
            .border_color(c.border_strong)
            .rounded(t.metrics.radius_lg)
            .shadow_lg()
            .text_size(t.metrics.text_base)
            .text_color(c.text)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(header)
            .child(line().flex_1().min_h_0().items_stretch().child(pages).child(stack().flex_1().min_w_0().min_h_0().child(content)));
        let backdrop = line()
            .id("settings-backdrop")
            .occlude()
            .w(viewport.width)
            .h(viewport.height)
            .justify_center()
            .bg(black().opacity(0.45))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|root, _, w, cx| {
                    cx.stop_propagation();
                    root.close_settings(w, cx)
                }),
            )
            .child(card);
        Some(
            div()
                .absolute()
                .child(mlc_ui_theme::frost(10, None))
                .child(
                    deferred(anchored().position_mode(AnchoredPositionMode::Window).position(point(px(0.), px(0.))).child(backdrop))
                        .priority(11),
                )
                .into_any_element(),
        )
    }

    fn providers_view(&self, d: &Settings, book: &Accounts, inset: f32, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let demo = book.is_demo();
        let active_id = book.active(s, self.active_room(cx)).map(|p| p.id);
        let preferred = preferred_provider(s);
        let mut body = page_scroll("providers-body", inset, cx).debug_selector(|| "settings-page:providers".into());
        body = body.child(if demo {
            page_heading("Subscriptions", "Choose a default provider and manage demo subscriptions.", cx).child(
                button(
                    "follow-chat",
                    "Follow active chat",
                    if book.pinned.is_none() { ic::CHECK } else { ic::CHAT },
                    book.pinned.is_none(),
                    Act::Pin(None),
                    cx,
                )
                .debug_selector(|| "settings:follow-chat".into()),
            )
        } else {
            page_heading("Providers", "Sign in, choose the default provider for new agents and pick favorite models.", cx)
        });
        let mut providers: Vec<ProviderId> =
            if demo { demo_providers().to_vec() } else { s.auth.iter().map(|a| a.provider.clone()).collect() };
        if let Some(i) = d.manage.as_ref().and_then(|m| providers.iter().position(|p| p == m)) {
            let first = providers.remove(i);
            providers.insert(0, first);
        }
        if providers.is_empty() {
            body = body.child(table(c).child(notice(ic::PLUG, "Sign-in status is not available yet. Refresh to try again.", cx)));
        }
        for (i, p) in providers.iter().enumerate() {
            let auth = s.auth_for(p);
            let default = preferred == *p;
            let key = p.to_string();
            let mut heading = provider_heading(p, cx).child(
                button(
                    ("preferred-provider", i),
                    if default { "Default for agents" } else { "Set as default" },
                    if default { ic::CHECK } else { "" },
                    default,
                    Act::DefaultProvider(p.clone()),
                    cx,
                )
                .debug_selector({
                    let key = key.clone();
                    move || format!("settings:default:{key}")
                }),
            );
            heading = heading.children(self.auth_control(i, p, auth, demo, cx));
            if demo {
                heading = heading.child(
                    button(("add-plan", i), "Add subscription", ic::PLUS, false, Act::Edit(p.clone(), None), cx).debug_selector({
                        let key = key.clone();
                        move || format!("settings:add-plan:{key}")
                    }),
                );
            }
            let mut list = table(c);
            let editor = d.editor.as_ref().filter(|e| e.provider == *p);
            if demo {
                list = self.plan_rows(list, d, book, p, editor, active_id, cx);
            } else if let Some(edit) = editor {
                list = list.child(edit_form(edit, cx));
            } else {
                list = list.child(account_row(p, auth, book, d.pending.as_ref() == Some(p), s, cx));
            }
            list = list.children(favorite_models(p, d, s, cx));
            body = body.child(stack().flex_none().gap(px(SECTION_INNER)).child(heading).child(list));
        }
        body.into_any_element()
    }

    /// Sign in / out, an API key, or the delegated sign-in's note.
    fn auth_control(&self, i: usize, p: &ProviderId, auth: Option<&AuthStatus>, demo: bool, cx: &Context<Self>) -> Option<AnyElement> {
        let t = cx.theme();
        let key = p.to_string();
        let control = match &auth?.state {
            AuthState::External { detail } => div()
                .id(("auth-external", i))
                .px(px(10.))
                .text_size(t.metrics.text_sm)
                .text_color(t.colors.text_muted)
                .child(if *p == ProviderId::ClaudeCode || demo { "External sign-in" } else { "Built-in" })
                .tooltip(Tooltip::text(detail.clone())),
            // Only a provider that really signs in has an account to sign out of. A key that sits in a shell file makes
            // the daemon report "signed in", which is not an account: those get no button (see `account_row`).
            AuthState::SignedIn { .. } if demo || browser_sign_in(p).is_some() => {
                button(("auth", i), "Sign out", ic::USER, false, Act::SignOut(p.clone()), cx)
                    .debug_selector(move || format!("settings:sign-out:{key}"))
                    .when(demo, |b| b.tooltip(Tooltip::text("Simulated sign-out for this preview")))
            }
            AuthState::SignedOut | AuthState::Error { .. } if demo || browser_sign_in(p).is_some() => {
                button(("auth", i), "Sign in", ic::USER, false, Act::SignIn(p.clone()), cx)
                    .debug_selector(move || format!("settings:sign-in:{key}"))
                    .tooltip(Tooltip::text(if demo { "Simulated sign-in for this preview" } else { "Opens your browser to sign in" }))
            }
            AuthState::SignedIn { .. } | AuthState::SignedOut | AuthState::Error { .. } => return None,
        };
        Some(control.into_any_element())
    }

    /// The demo subscriptions of `p` (with the add / edit form).
    #[allow(clippy::too_many_arguments)]
    fn plan_rows(
        &self,
        mut list: Div,
        d: &Settings,
        book: &Accounts,
        p: &ProviderId,
        editor: Option<&Editor>,
        active_id: Option<usize>,
        cx: &Context<Self>,
    ) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let zoom = self.appearance.zoom;
        let group = book.group(p, None);
        if let Some(edit) = editor.filter(|e| matches!(e.edit, Edit::Plan { id: None, .. })) {
            list = list.child(edit_form(edit, cx));
        } else if group.is_empty() {
            list = list.child(notice(ic::PLUG, "No subscriptions yet. Add one to track usage.", cx));
        }
        for (j, plan) in group.iter().enumerate() {
            let id = plan.id;
            let pinned = book.pinned == Some(id);
            if let Some(edit) = editor.filter(|e| matches!(e.edit, Edit::Plan { id: Some(other), .. } if other == id)) {
                list = list.child(edit_form(edit, cx));
                continue;
            }
            let current = active_id == Some(id);
            let mut row = line()
                .flex_none()
                .gap(px(12.))
                .px(px(ROW_INSET))
                .h(px(ROW_HEIGHT + zoom.max(0) as f32 * 2.))
                .when(j > 0, |r| r.border_t_1().border_color(c.border))
                .when(current, |r| r.bg(c.accent_subtle))
                .child(subscription(&plan.name, plan.env, pinned, cx))
                .child(
                    div()
                        .flex_none()
                        .w(px(132.))
                        .text_size(t.metrics.text_sm)
                        .text_color(c.text)
                        .when(current, |v| v.child("In status bar")),
                );
            if d.remove == Some(id) {
                row = row
                    .child(glyph(ic::WARNING).text_color(c.danger))
                    .child("Remove this subscription?")
                    .child(button(("no", id), "Cancel", "", false, Act::Cancel, cx).track_focus(&d.cancel_remove))
                    .child(button(("yes", id), "Remove", ic::TRASH, false, Act::Remove(id), cx).bg(c.diff_removed_bg).text_color(c.danger));
            } else {
                if let Some([short, week]) = plan.quota() {
                    let quota = |label: &'static str, window: accounts::WindowUsage| {
                        line()
                            .w(px(186.))
                            .justify_between()
                            .text_size(t.metrics.text_sm)
                            .child(div().text_color(c.text_muted).child(label))
                            .child(div().font_family(t.fonts.mono.clone()).child(format!("{}% left", window.remaining())))
                    };
                    row = row.child(
                        stack()
                            .flex_none()
                            .gap(px(3.))
                            .mr(px(12.))
                            .debug_selector(move || format!("settings:quota:{id}"))
                            .child(quota("Weekly", week))
                            .child(quota("5 hours", short)),
                    );
                }
                row = row
                    .child(
                        button(
                            ("pin", id),
                            if pinned { "Unpin" } else { "Pin to bar" },
                            if pinned { ic::UNPIN } else { ic::PIN },
                            pinned,
                            Act::Pin((!pinned).then_some(id)),
                            cx,
                        )
                        .aria_label(format!(
                            "{} · {} · {}",
                            provider_label(p),
                            plan.name,
                            if pinned { "Unpin from status bar" } else { "Pin to status bar" },
                        ))
                        .w(px(146.))
                        .justify_center(),
                    )
                    .child(button(("edit", id), "Edit", ic::PENCIL, false, Act::Edit(p.clone(), Some(id)), cx))
                    .child(div().flex_none().w(px(32.)).when(group.len() > 1, |v| {
                        v.child(
                            button(("delete", id), "", ic::TRASH, false, Act::Remove(id), cx)
                                .px_0()
                                .gap_0()
                                .w(px(32.))
                                .justify_center()
                                .aria_label(format!("Remove {} subscription", plan.name))
                                .tooltip(Tooltip::text("Remove subscription")),
                        )
                    }));
            }
            list = list.child(row);
        }
        list
    }

    fn layout_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let a = self.appearance;
        let duplicate = self.dock.read(cx).active_tab().map(Command::Duplicate);
        let mut actions = table(c);
        let rows = [
            duplicate.map(|cmd| (ic::COPY, "Duplicate view", "Add a copy of the active view to its pane", cmd)),
            Some((ic::LAYOUT, "Parallel chats", "Show three conversations side by side", Command::Parallel)),
            Some((ic::REFRESH, "Reset layout", "Restore Projects, Chat and the tool tabs", Command::Reset)),
        ];
        for (i, (icon, label, desc, command)) in rows.into_iter().flatten().enumerate() {
            actions = actions.child(
                button(("layout-option", i), label, icon, false, Act::Run(command), cx)
                    .debug_selector(move || format!("settings:layout:{i}"))
                    .rounded_none()
                    .h(px(ROW_HEIGHT))
                    .px(px(ROW_INSET))
                    .gap(px(12.))
                    .text_color(c.text)
                    .when(i > 0, |b| b.border_t_1().border_color(c.border))
                    .child(spacer())
                    .child(div().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(desc))
                    .child(glyph(ic::CHEVRON_RIGHT).text_color(c.text_muted)),
            );
        }
        let size = line()
            .h(px(ROW_HEIGHT + 10.))
            .px(px(ROW_INSET))
            .gap(px(12.))
            .child(div().font_weight(FontWeight::MEDIUM).child("Text size"))
            .child(spacer())
            .when(a.zoom != 0, |v| v.child(button("reset-size", "Reset", "", false, Act::Zoom(0), cx)))
            .child(
                line()
                    .rounded(t.metrics.radius)
                    .bg(c.hover)
                    .p(px(2.))
                    .gap(px(4.))
                    .child(
                        symbol("smaller", "Smaller text", ic::MINUS, Act::Zoom(-1), cx)
                            .debug_selector(|| "settings:zoom-out".into())
                            .when(a.zoom <= *ZOOM_RANGE.start(), |b| b.opacity(0.4))
                            .tooltip(Tooltip::with_meta("Smaller text", keys::label("secondary--"))),
                    )
                    .child(
                        div()
                            .w(px(64.))
                            .text_center()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("{} px", f32::from(t.metrics.text_base).round() as u32)),
                    )
                    .child(
                        symbol("larger", "Larger text", ic::PLUS, Act::Zoom(1), cx)
                            .debug_selector(|| "settings:zoom-in".into())
                            .when(a.zoom >= *ZOOM_RANGE.end(), |b| b.opacity(0.4))
                            .tooltip(Tooltip::with_meta("Larger text", keys::label("secondary-="))),
                    ),
            );
        let theme = preference_row("Theme", "The colours of the window.", false, cx).child(
            line().gap(px(4.)).children([false, true].map(|light| {
                let (label, icon) = if light { ("Light", ic::SUN) } else { ("Dark", ic::MOON) };
                button(("theme", light as usize), label, icon, a.light == light, Act::Light(light), cx)
                    .debug_selector(move || format!("settings:theme:{}", label.to_lowercase()))
            })),
        );
        let accent = preference_row("Accent", "Buttons, links and what is running.", true, cx)
            .child(line().gap(px(6.)).children(Accent::ALL.map(|accent| accent_swatch(accent, a.accent == accent, cx))));
        let reading = preference_row("Reading width", "How long the lines of a conversation get.", true, cx).child(
            line().gap(px(4.)).children(ReadingWidth::ALL.map(|width| {
                button(("reading-width", width as usize), width.label(), "", a.width == width, Act::Reading(width), cx)
                    .debug_selector(move || format!("settings:reading-width:{}", width.id()))
            })),
        );
        let appearance = table(c)
            .child(theme)
            .child(accent)
            .child(size.border_t_1().border_color(c.border))
            .child(reading)
            .child(preference_switch(
                "reduce-transparency",
                "Reduce transparency",
                if a.contrast {
                    "Solid backgrounds are required for high contrast."
                } else {
                    "Use solid backgrounds for the sidebar and window controls."
                },
                a.reduce_transparency || a.contrast,
                a.contrast,
                Act::ReduceTransparency,
                cx,
            ))
            .child(preference_switch(
                "contrast",
                "High contrast",
                "Strengthen borders, text and selected items.",
                a.contrast,
                false,
                Act::Contrast,
                cx,
            ))
            .child(super::corner_settings::row(cx));
        let fonts = mlc_ui_theme::assets::LICENSES.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
        let about = table(c)
            .child(
                line()
                    .min_h(px(ROW_HEIGHT))
                    .px(px(ROW_INSET))
                    .gap(px(12.))
                    .child(
                        cell()
                            .child(div().font_weight(FontWeight::MEDIUM).child(format!("Malachite {}", env!("CARGO_PKG_VERSION"))))
                            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(format!("Bundled fonts: {fonts}"))),
                    )
                    .child(
                        button("licenses", if d.licenses { "Hide licenses" } else { "Font licenses" }, ic::INFO, d.licenses, Act::Licenses, cx)
                            .debug_selector(|| "settings:licenses".into()),
                    ),
            )
            .when(d.licenses, |v| {
                v.child(
                    stack()
                        .debug_selector(|| "settings:license-texts".into())
                        .max_h(px(220.))
                        .scroll_y("license-texts")
                        .gap(px(12.))
                        .p(px(ROW_INSET))
                        .border_t_1()
                        .border_color(c.border)
                        .bg(c.code_bg)
                        .text_size(t.metrics.text_xs)
                        .children(mlc_ui_theme::assets::LICENSES.iter().map(|(name, text)| {
                            stack()
                                .gap(px(4.))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(*name))
                                .child(div().font_family(t.fonts.mono.clone()).text_color(c.text_muted).child(*text))
                        })),
                )
            });
        let section = |title: &'static str, content: Div| {
            stack()
                .flex_none()
                .gap(px(SECTION_INNER))
                .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
                .child(content)
        };
        let header = self.dock.read(cx).header_prefs().clone();
        page_scroll("layout-options", inset, cx)
            .debug_selector(|| "settings-page:layout".into())
            .child(page_heading("Appearance", "Colours, text and how the workspace is laid out.", cx))
            .child(appearance)
            .child(super::chrome::blur_settings::section(cx))
            .child(section("Workspace", actions))
            .child(super::placement_settings::section(self.dock.read(cx).placement(), cx))
            .child(super::header_settings::section(&header, cx))
            .child(section("About", about))
            .into_any_element()
    }
}

/// The daemon account row of `p`: who is signed in, or how to sign in.
fn account_row(p: &ProviderId, auth: Option<&AuthStatus>, book: &Accounts, pending: bool, s: &AppStore, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let account = book.group(p, None).first().map(|plan| plan.name.clone());
    let signs_in = browser_sign_in(p).is_some() || book.is_demo();
    let (title, detail, tone) = match auth.map(|a| &a.state) {
        Some(AuthState::SignedIn { .. }) if signs_in => (account.unwrap_or_else(|| "Signed in".into()), "Signed in".to_string(), c.text_muted),
        Some(AuthState::External { detail }) => (account.unwrap_or_else(|| "External sign-in".into()), detail.clone(), c.text_muted),
        Some(AuthState::Error { message }) if signs_in => ("Sign-in failed".into(), message.clone(), c.danger),
        Some(AuthState::SignedOut) | None if signs_in => (
            "Not signed in".into(),
            match browser_sign_in(p) {
                Some(account) => format!("Sign in with your {account} account."),
                None => "Add an API key to use this provider.".to_string(),
            },
            c.text_muted,
        ),
        // An API-key provider is not an account: one muted line that leads to where keys live.
        _ => return api_key_line(p, cx),
    };
    let detail = if pending { "Finish signing in in your browser.".to_string() } else { detail };
    let agents = s.agents.values().filter(|a| a.spec.provider == *p).count();
    line()
        .min_h(px(ROW_HEIGHT))
        .px(px(ROW_INSET))
        .py(px(10.))
        .gap(px(12.))
        .child(
            cell()
                .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_size(t.metrics.text_xs).text_color(tone).child(detail)),
        )
        .child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child(match agents {
            0 => "No agents".to_string(),
            1 => "1 agent".to_string(),
            n => format!("{n} agents"),
        }))
}

/// "Uses an API key. Manage it under API keys", a link to that page, for a provider that has no sign-in.
fn api_key_line(p: &ProviderId, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    line().min_h(px(ROW_HEIGHT)).px(px(ROW_INSET)).py(px(10.)).child(
        control(ElementId::Name(format!("api-key-line:{p}").into()), "Uses an API key. Manage it under API keys".into(), false, false, cx)
            // Its text starts where the other rows' does.
            .ml(px(-13.))
            .debug_selector({
                let key = p.to_string();
                move || format!("settings:api-key-line:{key}")
            })
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .child(glyph(ic::KEY).text_size(px(15.)))
            .child("Uses an API key. Manage it under API keys")
            .on_click(cx.listener(|root, _, w, cx| {
                cx.stop_propagation();
                root.settings_action(Act::Page(Page::Keys), w, cx)
            })),
    )
}

/// The favorite models of `p` (they lead the chat's model picker; the first nine get ⌘1…⌘9 there): what it is at the
/// left; at the right the select that adds one, and under both the chosen ones, a click away from being removed.
fn favorite_models(p: &ProviderId, d: &Settings, s: &AppStore, cx: &Context<MalachiteRoot>) -> Option<Div> {
    let t = cx.theme();
    let c = &t.colors;
    let select = &d.favorites.iter().find(|f| f.provider == *p)?.select;
    let chosen: Vec<_> = s
        .prefs
        .favorite_models
        .iter()
        .enumerate()
        .filter_map(|(n, id)| s.models.iter().find(|m| m.provider == *p && m.id == *id).map(|m| (n, m)))
        .collect();
    let left = !select.read(cx).options().is_empty();
    let mut chips = line().flex_wrap().gap(px(6.));
    for (n, m) in &chosen {
        let (n, id) = (*n, m.id.clone());
        let selector = format!("settings:favorite:{id}");
        chips = chips.child(
            control(ElementId::Name(format!("favorite:{p}:{id}").into()), format!("Remove favorite {}", m.display_name).into(), false, false, cx)
                .h(px(28.))
                .gap(px(6.))
                .pl(px(9.))
                .pr(px(7.))
                .bg(c.hover)
                .text_color(c.text)
                .text_size(t.metrics.text_sm)
                .debug_selector(move || selector)
                .tooltip(Tooltip::with_meta("Remove from favorites", m.id.clone()))
                .child(m.display_name.clone())
                .when(n < 9, |v| v.child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(keys::label(&format!("secondary-{}", n + 1)))))
                .child(glyph(ic::CLOSE).text_size(px(12.)).text_color(c.text_muted))
                .on_click(cx.listener(move |root, _, w, cx| {
                    cx.stop_propagation();
                    root.settings_action(Act::Favorite(id.clone()), w, cx)
                })),
        );
    }
    Some(
        stack()
            .gap(px(10.))
            .px(px(ROW_INSET))
            .py(px(10.))
            .border_t_1()
            .border_color(c.border)
            .child(
                line()
                    .gap(px(16.))
                    .child(
                        cell()
                            .child(div().font_weight(FontWeight::MEDIUM).child("Favorite models"))
                            .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child("First in the chat's model picker.")),
                    )
                    .when(left, |v| {
                        let key = p.to_string();
                        v.child(div().flex_none().debug_selector(move || format!("settings:favorite-add:{key}")).child(select.clone()))
                    }),
            )
            .when(!chosen.is_empty(), |v| v.child(chips)),
    )
}

fn preference_row(title: &'static str, description: &'static str, divided: bool, cx: &App) -> Div {
    let t = cx.theme();
    line()
        .min_h(px(ROW_HEIGHT + 10.))
        .gap(px(16.))
        .py(px(12.))
        .px(px(ROW_INSET))
        .when(divided, |d| d.border_t_1().border_color(t.colors.border))
        .child(
            stack()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
                .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(description)),
        )
}

/// One accent to choose: its colour in a ring when it is the one in use.
fn accent_swatch(accent: Accent, selected: bool, cx: &Context<MalachiteRoot>) -> Stateful<Div> {
    let t = cx.theme();
    let c = &t.colors;
    let (hover, focus) = (c.border_strong, c.focus);
    line()
        .id(("accent", accent as usize))
        .role(Role::RadioButton)
        .aria_label(format!("{} accent", accent.label()))
        .aria_selected(selected)
        .debug_selector(move || format!("settings:accent:{}", accent.id()))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex_none()
        .justify_center()
        .size(px(30.))
        .rounded_full()
        .border_2()
        .border_color(if selected { c.text } else { transparent_black() })
        .when(!selected, |d| d.hover(move |s| s.border_color(hover)))
        .focus_visible(move |s| s.border_color(focus))
        .tooltip(Tooltip::text(accent.label()))
        .child(div().size(px(18.)).rounded_full().bg(accent.color(t.appearance)))
        .on_click(cx.listener(move |this, _, w, cx| this.settings_action(Act::Accent(accent), w, cx)))
}

fn preference_switch(
    id: &'static str,
    title: &'static str,
    description: &'static str,
    on: bool,
    disabled: bool,
    act: Act,
    cx: &Context<MalachiteRoot>,
) -> Div {
    preference_row(title, description, true, cx)
        .child(
            div().debug_selector(move || format!("settings:switch:{id}")).child(
                mlc_ui_kit::Switch::new(id, on)
                    .aria_label(title)
                    .disabled(disabled)
                    .on_change(cx.listener(move |this, _: &bool, w, cx| this.settings_action(act.clone(), w, cx))),
            ),
        )
}

/// The inline form: a subscription's name and environment, or an API key.
fn edit_form(e: &Editor, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let mut row = line().gap(px(8.)).child(div().flex_1().min_w_0().child(e.input.clone()));
    let busy = e.edit == Edit::ApiKey { busy: true };
    if let Edit::Plan { env, .. } = e.edit {
        row = row.child(div().text_color(c.text_muted).text_size(t.metrics.text_sm).child("Environment"));
        for (i, label) in ENVIRONMENTS.iter().enumerate() {
            row = row.child(button(("env", i), *label, "", i == env, Act::Env(i), cx));
        }
    }
    stack()
        .gap(px(6.))
        .p(px(12.))
        .bg(c.code_bg)
        .border_t_1()
        .border_b_1()
        .border_color(c.border_strong)
        .child(
            row.child(button("cancel-edit", "Cancel", "", false, Act::Cancel, cx)).child(
                button("save-edit", if busy { "Saving…" } else { "Save" }, ic::CHECK, false, Act::Save, cx)
                    .debug_selector(|| "settings:save".into())
                    .bg(c.accent_subtle)
                    .text_color(c.text),
            ),
        )
        .when_some(e.error.clone(), |v, msg| {
            v.child(line().gap(px(6.)).text_color(c.danger).text_size(t.metrics.text_sm).child(glyph(ic::WARNING)).child(msg))
        })
}

#[cfg(test)]
mod tests {
    use super::{Metric, amounts, grouped, precision, totals, values};

    #[test]
    fn token_totals_keep_every_digit() {
        let rows = [amounts(Metric::Tokens, (154_200, 24_800)), amounts(Metric::Tokens, (81_300, 8_900))];
        assert_eq!(values(rows[0], None), ["154,200", "24,800", "179,000"]);
        assert_eq!(values(totals(&rows), None), ["235,500", "33,700", "269,200"]);
        assert_eq!(grouped(1_000_000), "1,000,000");
        assert_eq!(grouped(0), "0");
    }

    #[test]
    fn estimated_cost_uses_the_same_totals_as_tokens() {
        let rows = [amounts(Metric::Cost, (154_200, 24_800)), amounts(Metric::Cost, (81_300, 8_900))];
        let decimals = Some(precision(&rows));
        assert_eq!(values(rows[0], decimals), ["$0.3084", "$0.1984", "$0.5068"]);
        assert_eq!(values(totals(&rows), decimals), ["$0.4710", "$0.2696", "$0.7406"]);
        assert_eq!(totals(&rows), amounts(Metric::Cost, (235_500, 33_700)));
    }

    #[test]
    fn a_single_token_is_distinct_from_zero_cost() {
        let rows = [amounts(Metric::Cost, (0, 0)), amounts(Metric::Cost, (1, 0))];
        assert_eq!(precision(&rows[..1]), 2);
        assert_eq!(values(rows[0], Some(2))[2], "$0.00");
        assert_eq!(values(rows[1], Some(precision(&rows)))[2], "$0.000002");
        use super::usage::display_amount;
        assert_eq!(display_amount(Metric::Cost, 0), "$0.00");
        assert_eq!(display_amount(Metric::Cost, rows[1][2]), "<$0.01");
        assert_eq!(display_amount(Metric::Cost, 995_000), "$1.00");
    }
}
