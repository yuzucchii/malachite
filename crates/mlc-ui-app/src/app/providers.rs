//! The "Providers" page of Settings (docs/specs/providers.md §6, §10, §12), cmd-2: accounts and API keys in one place.
//!
//! The list holds what is connected or configured ([`configured`]) and nothing else: OpenRouter first, then the other
//! providers, then web search under its own heading. A row says in one line how it is connected ([`standing`]); opened
//! it shows its key slots (add, name, choose the active one, test, remove), the keys found in the environment and in the
//! user's shell files ("Use this key" / "Save to Malachite"), its address, or its sign-in. Every other provider is in the
//! searchable dropdown "Add a provider…": choosing one opens its row, which leaves again when it is closed without being
//! configured. A key value is never displayed: the page holds one only while it sits in a masked input, and the input is
//! cleared as soon as the key is saved (or the row collapses).
//!
//! * The page is its own view ([`ProvidersPage`]) created through `window.use_keyed_state`: it needs state (inputs, which
//!   rows are open, what is running) that `Settings` has no field for, and a view re-renders only itself when a
//!   key request finishes. What it shows comes from the store; what it does is an `AppStore` action (`set_key`,
//!   `use_key`, `remove_key`, `test_key`, `import_keys`, `set_provider_base_url`, `refresh_catalog`,
//!   `refresh_providers`). Signing in and out, and the subscriptions of the preview (mock source), belong to the dialog:
//!   `MalachiteRoot::account_panel` draws them inside the opened row.
//! * The daemon is asked for every provider, those without chat models included, so that a configured one is always
//!   listed; the switch in the dropdown only says whether the dropdown offers the others.
//! * The list is a GPUI `list` (virtualized, variable height): only the rows in view, and a little around them, exist.
//! * The three dropdowns (add a provider, default provider, favorite models) are one list with a search ([`Pick`]).
//! * Keyboard: Tab walks the controls, Enter in an input saves, Enter or Space on a row opens it, Escape closes the
//!   open dropdown, then the open row (or cancels a pending "Remove?"), then the dialog.
//! * Failures of an action are shown next to the field they belong to (the store returns the daemon's text); a
//!   test of a key shows the provider's answer next to that key.
//! * The Google sign-in rows (`ProviderEntry::credentials == "google_adc"`: `google-cloud`, `google-adk`;
//!   docs/specs/gemini.md §6) take no key: an open one shows the sign-in line, "Copy sign-in command"
//!   (`agents-cli login -i`; Malachite runs no Google login itself, G21), "Test sign-in" while signed in, and for the ADK
//!   row a copy button for `mlc adk install` when the daemon asks for it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Focusable, FontWeight, Hsla, KeyDownEvent, ListAlignment, ListOffset,
    ListState, MouseDownEvent, Pixels, Render, Role, ScrollStrategy, SharedString, Stateful, Subscription, UniformListScrollHandle, WeakEntity, Window, canvas, div, list,
    prelude::*, px, uniform_list,
};
use mlc_protocol::keys::KeyCheck;
use mlc_protocol::providers::ProviderKind;
use mlc_protocol::{
    AuthState, CatalogSource, CatalogStatus, DetectedKey, KeyId, KeySlot, KeySource, Millis, ProviderId, ProviderKeys, ProviderState, Reach, now_ms,
};
use mlc_ui_kit::provider_mark::provider_mark;
use mlc_ui_kit::{
    Button, ButtonSize, ButtonVariant, Chip, DropdownPlace, InputEvent, ListScrollExt as _, ListScrollbar, Spinner, Switch, TextInput, Tooltip,
    UniformListScrollExt as _, dropdown, icons as ic, select_button, select_height, select_option, select_panel,
};
use mlc_ui_nav::provider_label;
use mlc_ui_state::AppStore;
use mlc_ui_theme::{ActiveTheme as _, Colors, keys};

use super::MalachiteRoot;
use super::accounts;
use super::settings::{PAGE_VERTICAL, ROW_INSET, Settings, control, glyph, line, page_heading, preference_row, preferred_provider, stack, table};

/// What the user reads when the connected mlcd does not know the key requests.
const UPDATE_MLCD: &str = "Update mlcd to manage keys.";
/// The height an unmeasured row is assumed to have (a collapsed row), so the scroll range is right from the start.
const ROW_HEIGHT: f32 = 60.;
/// How far beyond the viewport rows are laid out, in pixels.
const OVERDRAW: f32 = 240.;
/// Where OpenRouter takes bring-your-own provider keys. Shown as text; the page opens nothing by itself.
const BYOK_URL: &str = "openrouter.ai/settings/integrations";
/// A pasted key is a short token; this keeps a pasted file out of a field and a request.
const MAX_KEY_CHARS: usize = 1024;
/// What signs in to Google for the sign-in rows (gemini.md §6, G21). Copied, never run by the page.
pub(super) const GOOGLE_SIGNIN_COMMAND: &str = "agents-cli login -i";
/// What installs the ADK runtime (gemini.md §9). Copied, never run by the page.
pub(super) const ADK_INSTALL_COMMAND: &str = "mlc adk install";
/// Signs in to Grok, and installs its program (docs/specs/grok.md).
pub(super) const GROK_SIGNIN_COMMAND: &str = "grok login";
pub(super) const GROK_INSTALL_COMMAND: &str = "curl -fsSL https://x.ai/cli/install.sh | bash";

/// An entry of a dropdown, how many show before it scrolls, the width of its list and the height of the rest of it
/// (search, gaps, border); below the list of providers there is a foot with the catalog's line and the switch.
const OPTION: f32 = 36.;
const LIST_ROWS: usize = 8;
const LIST_W: f32 = 460.;
const LIST_CHROME: f32 = 52.;
const LIST_FOOT: f32 = 84.;
/// Width of a dropdown's button on the page.
const TRIGGER_W: f32 = 260.;

impl MalachiteRoot {
    pub(super) fn providers_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        ProvidersHost { store: self.store.clone(), root: cx.weak_entity(), manage: d.manage.clone(), inset }.into_any_element()
    }
}

/// Creates the page view on first use and keeps it while the page is on screen; leaving the page drops it
/// (and with it every input).
#[derive(IntoElement)]
struct ProvidersHost {
    store: Entity<AppStore>,
    root: WeakEntity<MalachiteRoot>,
    /// The provider "Manage" was clicked for: its row opens.
    manage: Option<ProviderId>,
    inset: f32,
}

impl RenderOnce for ProvidersHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (store, root) = (self.store.clone(), self.root.clone());
        let page = window.use_keyed_state("providers-page", cx, move |window, cx| ProvidersPage::new(store, root, window, cx));
        let manage = page.update(cx, |p, _| {
            p.inset = self.inset;
            let new = p.manage != self.manage;
            p.manage = self.manage.clone();
            self.manage.filter(|_| new)
        });
        if let Some(id) = manage {
            let page = page.clone();
            window.defer(cx, move |window, cx| page.update(cx, |p, cx| p.show(id, window, cx)));
        }
        page
    }
}

// ───────────────────────────── what the list holds ─────────────────────────────

/// One entry of the list. Equality decides whether the list has to be rebuilt.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    Heading(SharedString),
    /// A provider: a row that opens.
    Row(ProviderId),
    /// A message (loading, an mlcd without keys).
    Note(SharedString),
    /// Nothing is connected: what to start with.
    Empty,
    /// The default provider and the favorite models.
    Defaults,
}

/// The dropdowns of the page. One is open at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    /// "Add a provider…": every provider that is not in the list.
    Add,
    Default,
    Favorite,
}

impl Pick {
    fn index(self) -> usize { self as usize }

    fn slug(self) -> &'static str {
        match self {
            Pick::Add => "add",
            Pick::Default => "default",
            Pick::Favorite => "favorite",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Pick::Add => "Add a provider",
            Pick::Default => "Default provider",
            Pick::Favorite => "Add a favorite model",
        }
    }
}

/// What an entry of a dropdown stands for.
#[derive(Clone, Debug, PartialEq)]
enum Choice {
    Provider(ProviderId),
    Model(String),
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    choice: Choice,
    label: SharedString,
    detail: SharedString,
}

/// A request that is running. Its button is disabled so the same request cannot race itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Op {
    Save(ProviderId),
    Test(ProviderId, KeyId),
    Use(ProviderId, KeyId),
    Remove(ProviderId, KeyId),
    Import(ProviderId, String),
    Url(ProviderId),
    /// The switch of a key found in the environment or a shell file.
    Detect(ProviderId),
    /// "Test sign-in" of a Google sign-in row.
    SignIn(ProviderId),
    /// "Turn it on": the Vertex AI API, with the owner's Google sign-in (gemini.md §17).
    EnableApi(ProviderId),
}

/// A line next to a field: what an action answered.
#[derive(Clone, Debug, PartialEq)]
struct Msg {
    ok: bool,
    text: SharedString,
}

/// The answer to a test, kept until a newer check lands in the store (`baseline` is the check that was recorded
/// when the test started; a different one means the store has the answer and shows it itself).
#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    ok: bool,
    text: SharedString,
    baseline: Option<Millis>,
}

/// The inputs of one open provider.
struct Form {
    key: Entity<TextInput>,
    label: Entity<TextInput>,
    url: Option<Entity<TextInput>>,
    _subscriptions: Vec<Subscription>,
}

/// What building a row needs to know before the store is borrowed for drawing.
struct Prep {
    name: String,
    can_key: bool,
    url: Option<UrlField>,
    has_keys: bool,
}

struct UrlField {
    placeholder: String,
    current: Option<String>,
}

/// What the page shows of the store, compared on every store change (which also happens for streamed tokens). Sign-ins,
/// preferences and models are the root's to watch: it draws this page again with itself.
#[derive(Clone, PartialEq)]
struct Seen {
    list: Vec<ProviderState>,
    catalog: Option<CatalogStatus>,
    loaded: bool,
    unsupported: bool,
    connected: bool,
}

impl Seen {
    fn of(s: &AppStore) -> Seen {
        Seen {
            list: s.providers.list.clone(),
            catalog: s.providers.catalog.clone(),
            loaded: s.providers.loaded,
            unsupported: !s.can_manage_keys(),
            connected: s.connection.is_connected(),
        }
    }

    /// Cheap check first: the list is only cloned when something differs.
    fn differs(&self, s: &AppStore) -> bool {
        self.list != s.providers.list
            || self.catalog != s.providers.catalog
            || self.loaded != s.providers.loaded
            || self.unsupported == s.can_manage_keys()
            || self.connected != s.connection.is_connected()
    }
}

pub(super) struct ProvidersPage {
    store: Entity<AppStore>,
    root: WeakEntity<MalachiteRoot>,
    /// The provider "Manage" was clicked for last.
    manage: Option<ProviderId>,
    pub(super) inset: f32,
    /// The providers state last rendered; a store change that leaves it alone does not re-render the page.
    seen: Seen,
    list: ListState,
    thumb: mlc_ui_kit::scroll::ThumbDrag,
    items: Vec<Item>,
    /// The open rows. An open one is in the list whether or not it is configured.
    open: HashSet<ProviderId>,
    /// The row that was just opened: once it is measured, scroll until all of it is in view.
    reveal: Option<ProviderId>,
    toggles: HashMap<ProviderId, FocusHandle>,
    /// One handle per provider that holds the focus of everything inside it (not a tab stop): tells which list entry
    /// the keyboard is in, so Tab can carry on into entries the virtualized list has not drawn.
    shells: HashMap<ProviderId, FocusHandle>,
    /// The same for the entry with the default provider and the favorite models.
    defaults: FocusHandle,
    /// The "Sign in" button of a provider with an account.
    sign_in: HashMap<ProviderId, FocusHandle>,
    forms: HashMap<ProviderId, Form>,
    msgs: HashMap<ProviderId, Msg>,
    /// What the daemon answered to the "Use this key" switch, shown beside it.
    detect_msgs: HashMap<ProviderId, Msg>,
    outcomes: HashMap<(ProviderId, KeyId), Outcome>,
    busy: HashSet<Op>,
    /// The slot whose "Remove" waits for a second click.
    confirm: Option<(ProviderId, KeyId)>,
    /// The open dropdown, what it offers now and the entry the keyboard is on.
    picking: Option<Pick>,
    entries: Rc<Vec<Entry>>,
    cursor: usize,
    find: Entity<TextInput>,
    triggers: [FocusHandle; 3],
    places: [DropdownPlace; 3],
    /// Holds the focus of everything inside the open dropdown.
    panel: FocusHandle,
    entry_scroll: UniformListScrollHandle,
    /// The dropdown offers providers without chat models too.
    include_non_chat: bool,
    refreshing: bool,
    /// Why the catalog could not be refreshed.
    refresh_error: Option<SharedString>,
    /// Why the first load failed (shown while nothing is loaded).
    load_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

#[cfg(test)]
thread_local! {
    /// The page the test is looking at (a keyed state has no other handle).
    pub(super) static LAST_PAGE: std::cell::RefCell<Option<gpui::WeakEntity<ProvidersPage>>> = const { std::cell::RefCell::new(None) };
}

impl ProvidersPage {
    fn new(store: Entity<AppStore>, root: WeakEntity<MalachiteRoot>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let find = cx.new(|cx| TextInput::single_line(cx).field("Search").placeholder("Search by name").bordered(false).clear_on_submit(false));
        let seen = Seen::of(store.read(cx));
        let subscriptions = vec![
            cx.observe(&store, |this, store, cx| {
                let s = store.read(cx);
                if this.seen.differs(s) {
                    this.seen = Seen::of(s);
                    this.remeasure_all_open();
                    cx.notify();
                }
            }),
            cx.subscribe_in(&find, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Changed => {
                    this.cursor = 0;
                    this.entry_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                InputEvent::Submit(_) => this.choose_at(this.cursor, window, cx),
            }),
        ];
        let stop = |cx: &mut Context<Self>| cx.focus_handle().tab_stop(true);
        let mut page = ProvidersPage {
            store,
            root,
            manage: None,
            inset: 28.,
            seen,
            list: ListState::new(0, ListAlignment::Top, px(OVERDRAW)),
            thumb: Default::default(),
            items: Vec::new(),
            open: HashSet::new(),
            reveal: None,
            toggles: HashMap::new(),
            shells: HashMap::new(),
            defaults: cx.focus_handle().tab_stop(false),
            sign_in: HashMap::new(),
            forms: HashMap::new(),
            msgs: HashMap::new(),
            detect_msgs: HashMap::new(),
            outcomes: HashMap::new(),
            busy: HashSet::new(),
            confirm: None,
            picking: None,
            entries: Rc::default(),
            cursor: 0,
            find,
            triggers: [stop(cx), stop(cx), stop(cx)],
            places: Default::default(),
            panel: cx.focus_handle().tab_stop(false),
            entry_scroll: UniformListScrollHandle::new(),
            include_non_chat: false,
            refreshing: false,
            refresh_error: None,
            load_error: None,
            _subscriptions: subscriptions,
        };
        page.load(cx);
        #[cfg(test)]
        LAST_PAGE.with(|p| *p.borrow_mut() = Some(cx.weak_entity()));
        page
    }

    /// Ask for the providers again (quiet: the store keeps its own flag for an mlcd that predates keys).
    fn load(&mut self, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.refresh_providers(true, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                page.load_error = result.err().map(SharedString::from);
                cx.notify();
            });
        })
        .detach();
    }

    // ───────────────────────────── the list ─────────────────────────────

    fn items_for(&self, cx: &App) -> Vec<Item> {
        let s = self.store.read(cx);
        let mut items = Vec::new();
        if !s.can_manage_keys() {
            items.push(Item::Note(UPDATE_MLCD.into()));
        } else if !s.providers.loaded {
            let text = match &self.load_error {
                Some(e) => format!("Could not load providers: {e}"),
                None if s.connection.is_connected() => "Loading providers…".to_string(),
                None => "Not connected to mlcd. The providers appear once it is back.".to_string(),
            };
            items.push(Item::Note(text.into()));
        }
        let (mut rows, mut search, mut any) = (Vec::new(), Vec::new(), false);
        for p in known(s).iter() {
            let connected = connected(p, s, cx);
            any |= connected;
            if connected || self.open.contains(&p.id) {
                if p.kind == ProviderKind::Search { search.push(p.id.clone()) } else { rows.push(p.id.clone()) }
            }
        }
        // The daemon's order otherwise. (`false` sorts first.)
        rows.sort_by_key(|id| *id != ProviderId::OpenRouter);
        if !any && items.is_empty() {
            items.push(Item::Empty);
        }
        items.extend(rows.into_iter().map(Item::Row));
        if !search.is_empty() {
            items.push(Item::Heading("Web search".into()));
            items.extend(search.into_iter().map(Item::Row));
        }
        if any {
            items.push(Item::Heading("New agents".into()));
            items.push(Item::Defaults);
        }
        items
    }

    /// Tell the list what it now holds. A change of the entries starts the measuring over, keeping the scroll position.
    fn sync(&mut self, items: Vec<Item>) {
        if items == self.items {
            return;
        }
        let top = self.list.logical_scroll_top();
        let keep = top.item_ix < items.len();
        self.list.reset_with_uniform_height(items.len(), px(ROW_HEIGHT));
        if keep {
            self.list.scroll_to(top);
        }
        self.items = items;
    }

    fn place_of(&self, id: &ProviderId) -> Option<usize> { self.items.iter().position(|i| matches!(i, Item::Row(p) if p == id)) }

    /// The row of `id` changed height: measure it again (the scroll position stays).
    fn remeasure(&self, id: &ProviderId) {
        if let Some(ix) = self.place_of(id) {
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    /// After the list was laid out: bring the end of the row that was just opened into view, but not its header out of it.
    fn reveal_opened(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.reveal.take() else { return };
        let Some(row) = self.place_of(&id).and_then(|ix| self.list.bounds_for_item(ix)) else { return };
        let view = self.list.viewport_bounds();
        let by = (row.bottom() - view.bottom()).min(row.top() - view.top());
        if by > px(0.) {
            self.list.scroll_by(by);
            cx.notify();
        }
    }

    // ───────────────────────────── opening and closing ─────────────────────────────

    /// The keyboard anchor of a provider: its header.
    fn toggle_handle(&mut self, id: &ProviderId, cx: &mut Context<Self>) -> FocusHandle {
        self.toggles.entry(id.clone()).or_insert_with(|| cx.focus_handle().tab_stop(true)).clone()
    }

    fn sign_in_handle(&mut self, id: &ProviderId, cx: &mut Context<Self>) -> FocusHandle {
        self.sign_in.entry(id.clone()).or_insert_with(|| cx.focus_handle().tab_stop(true)).clone()
    }

    /// Put the keyboard on the provider's header before a control it is on goes away (a button that turns into a
    /// question or a chip): a focus that vanishes would leave Escape with nobody to hear it.
    fn park(&self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(h) = self.toggles.get(id) {
            window.focus(h, cx);
        }
    }

    fn prep(&self, id: &ProviderId, cx: &App) -> Option<Prep> {
        let p = state_of(self.store.read(cx), id)?;
        Some(Prep {
            name: p.name.clone(),
            can_key: can_add_key(&p),
            url: url_field(&p),
            has_keys: p.keys.has_key(),
        })
    }

    /// Create the inputs of `id` the first time it is shown open.
    fn ensure_form(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        if self.forms.contains_key(id) {
            return;
        }
        let Some(prep) = self.prep(id, cx) else { return };
        let mut subscriptions = Vec::new();
        let submit_to = |subscriptions: &mut Vec<Subscription>, input: &Entity<TextInput>, url: bool, window: &mut Window, cx: &mut Context<Self>| {
            let id = id.clone();
            subscriptions.push(cx.subscribe_in(input, window, move |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    if url {
                        this.save_url(id.clone(), window, cx);
                    } else {
                        this.save_key(id.clone(), window, cx);
                    }
                }
            }));
        };
        let key = cx.new(|cx| TextInput::single_line(cx).field(format!("{} API key", prep.name)).placeholder("Paste an API key").masked(true).mono(true));
        let label_hint = if prep.has_keys { "Name this key" } else { "Name (optional)" };
        let label = cx.new(|cx| TextInput::single_line(cx).field(format!("{} key name", prep.name)).placeholder(label_hint));
        submit_to(&mut subscriptions, &key, false, window, cx);
        submit_to(&mut subscriptions, &label, false, window, cx);
        let url = prep.url.map(|u| {
            let input = cx.new(|cx| {
                let input = TextInput::single_line(cx).field(format!("{} API address", prep.name)).placeholder(u.placeholder).mono(true);
                match u.current {
                    Some(current) => input.with_text(current),
                    None => input,
                }
            });
            submit_to(&mut subscriptions, &input, true, window, cx);
            input
        });
        self.forms.insert(id.clone(), Form { key, label, url, _subscriptions: subscriptions });
    }

    fn toggle(&mut self, id: ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.contains(&id) {
            return self.collapse(&id, window, cx);
        }
        self.open.insert(id.clone());
        self.ensure_form(&id, window, cx);
        self.remeasure(&id);
        self.reveal = Some(id.clone());
        self.enter(&id, window, cx);
        cx.notify();
    }

    /// Open the row of `id`, wherever it was, and bring it to the top of the view: a provider chosen in the dropdown,
    /// or the one "Manage" was clicked for.
    fn show(&mut self, id: ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        if state_of(self.store.read(cx), &id).is_none() {
            return;
        }
        self.open.insert(id.clone());
        self.ensure_form(&id, window, cx);
        let items = self.items_for(cx);
        self.sync(items);
        self.remeasure(&id);
        if let Some(item_ix) = self.place_of(&id) {
            self.list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        }
        self.enter(&id, window, cx);
        cx.notify();
    }

    /// The keyboard goes where an opened provider is connected: the field for its key, or its "Sign in" button. One that
    /// is connected keeps it on its header.
    fn enter(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prep) = self.prep(id, cx) else { return };
        let signed_out = *id == ProviderId::OpenAi && !matches!(self.store.read(cx).auth_for(id).map(|a| &a.state), Some(AuthState::SignedIn { .. }));
        let target = match self.forms.get(id) {
            Some(form) if prep.can_key && !prep.has_keys => form.key.focus_handle(cx),
            _ if signed_out => self.sign_in_handle(id, cx),
            _ => self.toggle_handle(id, cx),
        };
        window.focus(&target, cx);
    }

    /// Close a row: its inputs go (a half-typed key with them). The keyboard returns to the row, or to "Add a provider…"
    /// when the row leaves the list because nothing was configured.
    fn collapse(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        self.open.remove(id);
        self.forms.remove(id);
        self.msgs.remove(id);
        if self.confirm.as_ref().is_some_and(|(p, _)| p == id) {
            self.confirm = None;
        }
        let stays = {
            let s = self.store.read(cx);
            state_of(s, id).is_some_and(|p| connected(&p, s, cx))
        };
        let target = if stays { self.toggle_handle(id, cx) } else { self.triggers[Pick::Add.index()].clone() };
        window.focus(&target, cx);
        self.remeasure(id);
        cx.notify();
    }

    /// Escape inside a provider: cancel the question, else close the row. False when there is nothing to close.
    fn escape(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.confirm.as_ref().is_some_and(|(p, _)| p == id) {
            self.confirm = None;
            self.remeasure(id);
            cx.notify();
            return true;
        }
        // A form or a question of the dialog itself (a subscription of the preview) is the dialog's to cancel.
        if self.root.upgrade().is_some_and(|root| root.read(cx).settings_asking()) {
            return false;
        }
        if self.open.contains(id) {
            self.collapse(id, window, cx);
            return true;
        }
        false
    }

    // ───────────────────────────── the dropdowns ─────────────────────────────

    fn toggle_list(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        if self.picking == Some(pick) {
            return self.close_list(window, cx);
        }
        self.picking = Some(pick);
        self.find.update(cx, |i, cx| i.clear(cx));
        self.refresh_entries(cx);
        self.cursor = 0;
        if pick == Pick::Default {
            let current = Choice::Provider(preferred_provider(self.store.read(cx)));
            self.cursor = self.entries.iter().position(|e| e.choice == current).unwrap_or(0);
        }
        self.entry_scroll.scroll_to_item(self.cursor, ScrollStrategy::Center);
        let focus = self.find.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn close_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pick) = self.picking.take() {
            window.focus(&self.triggers[pick.index()], cx);
        }
        cx.notify();
    }

    fn choose_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pick) = self.picking else { return };
        self.refresh_entries(cx);
        let Some(entry) = self.entries.get(ix).cloned() else { return };
        self.close_list(window, cx);
        match (pick, entry.choice) {
            (Pick::Add, Choice::Provider(id)) => self.show(id, window, cx),
            (_, Choice::Provider(id)) => self.store.update(cx, |s, cx| s.set_preferred_provider(Some(id), cx)),
            (_, Choice::Model(id)) => self.toggle_favorite(&id, cx),
        }
    }

    fn toggle_favorite(&mut self, model: &str, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.toggle_favorite_model(model, cx);
        });
        cx.notify();
    }

    /// Arrows, page keys and Escape in the open list (Enter comes from the search field).
    fn list_keys(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.modifiers.modified() {
            return;
        }
        let last = self.entries.len().saturating_sub(1);
        match ev.keystroke.key.as_str() {
            "down" => self.cursor = (self.cursor + 1).min(last),
            "up" => self.cursor = self.cursor.saturating_sub(1),
            "pagedown" => self.cursor = (self.cursor + LIST_ROWS).min(last),
            "pageup" => self.cursor = self.cursor.saturating_sub(LIST_ROWS),
            "escape" => {
                cx.stop_propagation();
                return self.close_list(window, cx);
            }
            _ => return,
        }
        self.entry_scroll.scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    /// What the open dropdown offers for what was typed.
    fn refresh_entries(&mut self, cx: &App) {
        let Some(pick) = self.picking else { return };
        let query = self.find.read(cx).text().trim().to_lowercase();
        let s = self.store.read(cx);
        let provider = |p: &ProviderState, detail: &'static str| Entry { choice: Choice::Provider(p.id.clone()), label: p.name.clone().into(), detail: detail.into() };
        let entries: Vec<Entry> = match pick {
            Pick::Add => {
                let known = known(s);
                let mut found: Vec<&ProviderState> = known
                    .iter()
                    .map(|p| p.as_ref())
                    .filter(|p| self.include_non_chat || p.kind.has_agent_models() || p.kind == ProviderKind::Search)
                    .filter(|p| matches_query(p, &query) && !self.open.contains(&p.id) && !connected(p, s, cx))
                    .collect();
                // What starts with the words typed first, then by how it is connected, then the daemon's order.
                found.sort_by_key(|p| (!p.name.to_lowercase().starts_with(&query), way(p)));
                found.into_iter().map(|p| provider(p, way(p).label())).collect()
            }
            Pick::Default => {
                let current = preferred_provider(s);
                known(s)
                    .iter()
                    .filter(|p| p.kind.has_agent_models() && (p.id == current || connected(p, s, cx)) && matches_query(p, &query))
                    .map(|p| provider(p, ""))
                    .collect()
            }
            Pick::Favorite => s
                .models
                .iter()
                .filter(|m| !s.prefs.favorite_models.contains(&m.id))
                .map(|m| Entry { choice: Choice::Model(m.id.clone()), label: m.display_name.clone().into(), detail: provider_label(&m.provider).into() })
                .filter(|e| {
                    let Choice::Model(id) = &e.choice else { return false };
                    let text = format!("{} {} {}", e.label, id, e.detail).to_lowercase();
                    query.split_whitespace().all(|word| text.contains(word))
                })
                .collect(),
        };
        self.cursor = self.cursor.min(entries.len().saturating_sub(1));
        self.entries = Rc::new(entries);
    }

    fn say(&mut self, id: &ProviderId, ok: bool, text: impl Into<SharedString>) {
        self.msgs.insert(id.clone(), Msg { ok, text: text.into() });
    }

    /// Put a command on the clipboard for the person to run (the page runs nothing itself).
    fn copy_command(&mut self, id: &ProviderId, command: &'static str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(command.to_string()));
        self.say(id, true, format!("Copied `{command}`. Run it in a terminal."));
        self.remeasure(id);
        cx.notify();
    }

    /// "Test sign-in": the daemon refreshes the sign-in and makes one free call. The answer is shown, not stored.
    fn test_signin(&mut self, id: ProviderId, cx: &mut Context<Self>) {
        let op = Op::SignIn(id.clone());
        if self.busy.contains(&op) {
            return;
        }
        self.busy.insert(op.clone());
        self.msgs.remove(&id);
        let task = self.store.update(cx, |s, cx| s.test_key(id.clone(), None, cx));
        let provider = id.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                let id = provider;
                page.busy.remove(&op);
                match result {
                    Ok(text) => page.say(&id, true, text),
                    Err(e) => page.say(&id, false, e),
                }
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        self.remeasure(&id);
        cx.notify();
    }

    /// "Turn it on" next to "the Vertex AI API is off": the daemon turns it on with the owner's own sign-in (it can
    /// take up to 2 minutes) and the answer replaces the error. Only the owner's click sends it.
    fn enable_api(&mut self, id: ProviderId, cx: &mut Context<Self>) {
        let op = Op::EnableApi(id.clone());
        if self.busy.contains(&op) {
            return;
        }
        self.busy.insert(op.clone());
        let call = self.store.read(cx).source().call(mlc_protocol::Request::EnableProviderApi { provider: id.clone() });
        let provider = id.clone();
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |page, cx| {
                let id = provider;
                page.busy.remove(&op);
                match result {
                    Ok(mlc_protocol::Response::ApiEnabled(a)) => {
                        let text = match (&a.link, a.is_on()) {
                            (Some(link), false) => format!("{} {link}", a.message),
                            _ => a.message.clone(),
                        };
                        page.say(&id, a.is_on(), text);
                    }
                    Ok(other) => page.say(&id, false, format!("The daemon answered something unexpected ({other:?}).")),
                    Err(e) if mlc_ui_state::is_unsupported(&e) || e.contains("unknown variant") => {
                        page.say(&id, false, "This mlcd can't turn the API on yet. Update Malachite, or turn it on from the link above.")
                    }
                    Err(e) => page.say(&id, false, e),
                }
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        self.remeasure(&id);
        cx.notify();
    }

    // ───────────────────────────── actions ─────────────────────────────

    fn save_key(&mut self, id: ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        let op = Op::Save(id.clone());
        if self.busy.contains(&op) {
            return;
        }
        let Some(form) = self.forms.get(&id) else { return };
        let key = form.key.read(cx).text().trim().to_string();
        let label = form.label.read(cx).text().trim().to_string();
        let (key_input, label_input) = (form.key.clone(), form.label.clone());
        if key.is_empty() {
            self.say(&id, false, "Paste an API key first.");
            window.focus(&key_input.focus_handle(cx), cx);
            return cx.notify();
        }
        if key.chars().count() > MAX_KEY_CHARS || key.chars().any(char::is_control) {
            self.say(&id, false, "That does not look like an API key.");
            window.focus(&key_input.focus_handle(cx), cx);
            return cx.notify();
        }
        let stored = self.store.read(cx).provider(&id).is_some_and(|p| p.keys.slots.iter().any(|s| s.source == KeySource::Stored));
        if stored && label.is_empty() {
            self.say(&id, false, "Give this key a name to keep it next to the other one.");
            window.focus(&label_input.focus_handle(cx), cx);
            return cx.notify();
        }
        self.msgs.remove(&id);
        self.busy.insert(op.clone());
        let label = (!label.is_empty()).then_some(label);
        let task = self.store.update(cx, |s, cx| s.set_key(id.clone(), None, label, key, false, cx));
        self.remeasure(&id);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |page, window, cx| {
                page.busy.remove(&op);
                match result {
                    Ok(_) => {
                        // The key is stored: nothing of it stays on the page.
                        for input in [&key_input, &label_input] {
                            input.update(cx, |i, cx| i.clear(cx));
                        }
                        page.say(&id, true, "Key saved.");
                        if let Some(h) = page.toggles.get(&id).filter(|_| page.open.contains(&id)) {
                            window.focus(h, cx);
                        }
                    }
                    Err(e) => page.say(&id, false, e),
                }
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_url(&mut self, id: ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        let op = Op::Url(id.clone());
        if self.busy.contains(&op) {
            return;
        }
        let Some(url) = self.forms.get(&id).and_then(|f| f.url.clone()) else { return };
        let text = url.read(cx).text().trim().to_string();
        self.msgs.remove(&id);
        self.busy.insert(op.clone());
        let task = self.store.update(cx, |s, cx| s.set_provider_base_url(id.clone(), (!text.is_empty()).then_some(text.clone()), cx));
        self.remeasure(&id);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |page, _, cx| {
                page.busy.remove(&op);
                match result {
                    Ok(()) if text.is_empty() => page.say(&id, true, "Back to the standard address."),
                    Ok(()) => page.say(&id, true, "Address saved."),
                    Err(e) => page.say(&id, false, e),
                }
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Run a request on one slot and show how it ended next to the slot.
    fn on_slot(
        &mut self,
        op: Op,
        provider: ProviderId,
        slot: KeyId,
        window: &mut Window,
        cx: &mut Context<Self>,
        start: impl FnOnce(&mut AppStore, &mut Context<AppStore>) -> gpui::Task<Result<String, String>>,
    ) {
        if self.busy.contains(&op) {
            return;
        }
        let baseline = self.store.read(cx).provider(&provider).and_then(|p| p.keys.slots.iter().find(|s| s.id == slot)).and_then(|s| s.last_check.as_ref().map(|c| c.checked_ms));
        self.busy.insert(op.clone());
        self.outcomes.remove(&(provider.clone(), slot.clone()));
        let task = self.store.update(cx, start);
        let removing = matches!(op, Op::Remove(..));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |page, _, cx| {
                page.busy.remove(&op);
                let key = (provider.clone(), slot);
                match result {
                    Ok(_) if removing => {
                        page.confirm = None;
                    }
                    Ok(text) if !text.is_empty() => {
                        page.outcomes.insert(key, Outcome { ok: true, text: text.into(), baseline });
                    }
                    Ok(_) => {}
                    Err(e) => {
                        page.outcomes.insert(key, Outcome { ok: false, text: e.into(), baseline });
                    }
                }
                page.remeasure(&provider);
                cx.notify();
            });
        })
        .detach();
        self.remeasure_all_open();
        cx.notify();
    }

    fn remeasure_all_open(&self) {
        for id in self.open.iter() {
            self.remeasure(id);
        }
    }

    fn test(&mut self, id: ProviderId, slot: KeyId, window: &mut Window, cx: &mut Context<Self>) {
        let (p, s) = (id.clone(), slot.clone());
        self.on_slot(Op::Test(id, slot), p.clone(), s.clone(), window, cx, move |store, cx| {
            let t = store.test_key(p, Some(s), cx);
            cx.spawn(async move |_, _| t.await)
        });
    }

    fn use_slot(&mut self, id: ProviderId, slot: KeyId, window: &mut Window, cx: &mut Context<Self>) {
        self.park(&id, window, cx);
        let (p, s) = (id.clone(), slot.clone());
        self.on_slot(Op::Use(id, slot), p.clone(), s.clone(), window, cx, move |store, cx| {
            let t = store.use_key(p, s, cx);
            cx.spawn(async move |_, _| t.await.map(|()| String::new()))
        });
    }

    /// Remove asks first; the second click removes.
    fn remove(&mut self, id: ProviderId, slot: KeyId, window: &mut Window, cx: &mut Context<Self>) {
        self.park(&id, window, cx);
        if self.confirm.as_ref() != Some(&(id.clone(), slot.clone())) {
            self.confirm = Some((id.clone(), slot));
            self.remeasure(&id);
            return cx.notify();
        }
        let (p, s) = (id.clone(), slot.clone());
        self.on_slot(Op::Remove(id, slot), p.clone(), s.clone(), window, cx, move |store, cx| {
            let t = store.remove_key(p, s, cx);
            cx.spawn(async move |_, _| t.await.map(|()| String::new()))
        });
    }

    fn cancel_remove(&mut self, id: &ProviderId, cx: &mut Context<Self>) {
        self.confirm = None;
        self.remeasure(id);
        cx.notify();
    }

    /// "Save to Malachite": copy a detected key into a slot of its own.
    fn import(&mut self, id: ProviderId, var: String, window: &mut Window, cx: &mut Context<Self>) {
        let op = Op::Import(id.clone(), var.clone());
        if self.busy.contains(&op) {
            return;
        }
        self.park(&id, window, cx);
        self.msgs.remove(&id);
        self.busy.insert(op.clone());
        let task = self.store.update(cx, |s, cx| s.import_keys(vec![var], cx));
        self.remeasure(&id);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |page, _, cx| {
                page.busy.remove(&op);
                match result {
                    Ok(0) => page.say(&id, false, "Nothing was saved: the key is already stored."),
                    Ok(_) => page.say(&id, true, "Saved to Malachite. It no longer depends on your shell file."),
                    Err(e) => page.say(&id, false, e),
                }
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The "Use this key" switch of a key found outside Malachite. The daemon's answer is shown beside it.
    fn set_detected(&mut self, id: ProviderId, enabled: bool, cx: &mut Context<Self>) {
        let op = Op::Detect(id.clone());
        if self.busy.contains(&op) {
            return;
        }
        self.busy.insert(op.clone());
        self.detect_msgs.remove(&id);
        let task = self.store.update(cx, |s, cx| s.use_detected_key(id.clone(), enabled, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                page.busy.remove(&op);
                let msg = match result {
                    Ok(()) if enabled => Msg { ok: true, text: "Switched on. Requests may use this key now.".into() },
                    Ok(()) => Msg { ok: true, text: "Switched off. The key is left alone and not used.".into() },
                    Err(e) => Msg { ok: false, text: e.into() },
                };
                page.detect_msgs.insert(id.clone(), msg);
                page.remeasure(&id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ───────────────────────────── keyboard across the virtual list ─────────────────────────────

    /// The list entry the keyboard is in, if it is in one.
    fn focused_item(&self, window: &Window, cx: &App) -> Option<usize> {
        self.items.iter().position(|i| match i {
            Item::Row(id) => self.shells.get(id).is_some_and(|h| h.contains_focused(window, cx)),
            Item::Defaults => self.defaults.contains_focused(window, cx),
            _ => false,
        })
    }

    fn has_stop(&self, ix: usize) -> bool { matches!(self.items.get(ix), Some(Item::Row(_) | Item::Defaults)) }

    /// Tab / Shift-Tab inside the list. GPUI walks only the controls that are drawn, and the list draws the rows in
    /// view and a little around them, so on its own Tab would wrap after the last drawn row. When it would leave
    /// the list (or go the wrong way), carry on into the next entry: scroll to it, and focus it once it is drawn.
    /// In an open dropdown Tab walks its controls, and leaving the last one closes it.
    /// Returns whether the key was handled; when it was not, focus is where it was.
    fn tab(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.picking.is_some() && self.panel.contains_focused(window, cx) {
            if back { window.focus_prev(cx) } else { window.focus_next(cx) }
            if !self.panel.contains_focused(window, cx) {
                self.close_list(window, cx);
            }
            return true;
        }
        let Some(cur) = self.focused_item(window, cx) else { return false };
        let before = window.focused(cx);
        if back { window.focus_prev(cx) } else { window.focus_next(cx) }
        if let Some(n) = self.focused_item(window, cx).filter(|&n| if back { n <= cur } else { n >= cur }) {
            self.list.scroll_to_reveal_item(n);
            cx.notify();
            return true;
        }
        let target = if back { (0..cur).rev().find(|&j| self.has_stop(j)) } else { (cur + 1..self.items.len()).find(|&j| self.has_stop(j)) };
        let Some(j) = target else {
            if let Some(h) = before {
                window.focus(&h, cx);
            }
            return false;
        };
        self.focus_entry(j, window, cx);
        true
    }

    /// Put the keyboard on entry `ix`: its header (Tab goes on from there into the entry's own controls).
    fn focus_entry(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        // The entry may not be drawn yet, so its handle may not exist: make it now; the row adopts it when it is drawn.
        let handle = match self.items.get(ix).cloned() {
            Some(Item::Row(id)) => self.toggle_handle(&id, cx),
            Some(Item::Defaults) => self.triggers[Pick::Default.index()].clone(),
            _ => return,
        };
        window.focus(&handle, cx);
        self.list.scroll_to_reveal_item(ix);
        cx.notify();
    }

    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.refresh_error = None;
        let task = self.store.update(cx, |s, cx| s.refresh_catalog(cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                page.refreshing = false;
                page.refresh_error = result.err().map(SharedString::from);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn set_non_chat(&mut self, on: bool, cx: &mut Context<Self>) {
        self.include_non_chat = on;
        self.cursor = 0;
        cx.notify();
    }
}

// ───────────────────────────── plain helpers (unit tested) ─────────────────────────────

/// Every provider the store knows. An mlcd that predates keys lists none: its accounts are known from their sign-ins.
fn known(s: &AppStore) -> Vec<Cow<'_, ProviderState>> {
    let mut all: Vec<Cow<'_, ProviderState>> = s.providers.list.iter().map(Cow::Borrowed).collect();
    for a in s.auth.iter().filter(|a| a.provider.catalog_slug().is_none()) {
        if !all.iter().any(|p| p.id == a.provider) {
            all.push(Cow::Owned(from_sign_in(&a.provider)));
        }
    }
    all
}

fn state_of<'a>(s: &'a AppStore, id: &ProviderId) -> Option<Cow<'a, ProviderState>> {
    s.provider(id).map(Cow::Borrowed).or_else(|| (id.catalog_slug().is_none() && s.auth_for(id).is_some()).then(|| Cow::Owned(from_sign_in(id))))
}

fn from_sign_in(id: &ProviderId) -> ProviderState {
    let reach = match id {
        ProviderId::OpenAi => Reach::Subscription,
        ProviderId::ClaudeCode => Reach::Cli,
        _ => Reach::Custom,
    };
    ProviderState { id: id.clone(), name: id.display_name(), kind: ProviderKind::Chat, entry: None, keys: ProviderKeys::default(), reach, models: None, note: None }
}

/// Is `p` in the list: [`configured`], or in the preview a provider with subscriptions?
fn connected(p: &ProviderState, s: &AppStore, cx: &App) -> bool {
    accounts::read(cx).is_some_and(|book| book.is_demo() && !book.group(&p.id, None).is_empty()) || configured(p, s.auth_for(&p.id).map(|a| &a.state))
}

/// Has somebody set `p` up? It has a key (also one that was only found, and waits for its switch), an address of its own,
/// a sign-in, or it is an endpoint of the owner's. How a provider would be reached says nothing here: `Reach::Subscription`
/// and `Reach::Cli` hold for ChatGPT and Claude Code before anyone signed in. A sign-in that broke stays in the list: it is
/// there to be repaired.
fn configured(p: &ProviderState, auth: Option<&AuthState>) -> bool {
    match &p.id {
        ProviderId::OpenAi => matches!(auth, Some(AuthState::SignedIn { .. } | AuthState::Error { .. })),
        ProviderId::ClaudeCode => match auth {
            Some(AuthState::External { detail }) => cli_found(detail),
            Some(AuthState::SignedIn { .. }) => true,
            _ => false,
        },
        ProviderId::Custom(_) => true,
        _ if program_signin(p) => signin_line(p).is_some_and(|(signed_in, _)| signed_in) || matches!(auth, Some(AuthState::Error { .. })),
        _ => p.keys.has_key() || !p.keys.detected.is_empty() || p.keys.base_url.is_some() || p.keys.signed_in.is_some(),
    }
}

/// mlcd cannot see whether the `claude` program is signed in, only whether it is there; it says so in this sentence
/// (mlc-daemon backends.rs `auth_status`: "The `claude` CLI was not found. …").
fn cli_found(detail: &str) -> bool { !detail.contains("was not found") }

/// How a provider is connected, in the order the dropdown lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Way {
    Gateway,
    SignIn,
    Key,
    Search,
    /// Images, audio, video or embeddings: agents do not run on it.
    KeyWithoutChat,
    ThroughOpenRouter,
}

impl Way {
    fn label(self) -> &'static str {
        match self {
            Way::Gateway => "Gateway, one API key",
            Way::SignIn => "Sign-in",
            Way::Key => "API key",
            Way::Search => "Web search",
            Way::KeyWithoutChat => "API key, no chat models",
            Way::ThroughOpenRouter => "Through OpenRouter",
        }
    }
}

fn way(p: &ProviderState) -> Way {
    match p.kind {
        _ if !p.id.uses_api_keys() || google_signin(p) => Way::SignIn,
        ProviderKind::Gateway => Way::Gateway,
        ProviderKind::Search => Way::Search,
        _ if gateway_only(p) => Way::ThroughOpenRouter,
        ProviderKind::Chat => Way::Key,
        _ => Way::KeyWithoutChat,
    }
}

/// How a line stands: a symbol and a colour beside the words, which say it all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Good,
    Quiet,
    Bad,
}

impl Tone {
    fn icon(self) -> &'static str {
        match self {
            Tone::Good => ic::CHECK,
            Tone::Quiet => ic::INFO,
            Tone::Bad => ic::WARNING,
        }
    }

    fn color(self, c: &Colors) -> Hsla {
        match self {
            Tone::Good => c.success,
            Tone::Quiet => c.text_muted,
            Tone::Bad => c.danger,
        }
    }
}

/// The one line of a row: how the provider is connected, and whether that works. `signing_in`: the browser is open for it.
fn standing(p: &ProviderState, auth: Option<&AuthState>, signing_in: bool, now: Millis) -> (Tone, String) {
    if signing_in {
        return (Tone::Quiet, "Finish signing in in your browser.".into());
    }
    if let Some((signed_in, text)) = signin_line(p) {
        return (if signed_in { Tone::Good } else { Tone::Quiet }, text);
    }
    match (&p.id, auth) {
        (ProviderId::OpenAi, Some(AuthState::SignedIn { account, .. })) => {
            return (Tone::Good, account.as_deref().map_or_else(|| "Signed in with ChatGPT".to_string(), |a| format!("Signed in with ChatGPT as {a}")));
        }
        (ProviderId::OpenAi, Some(AuthState::Error { .. })) => return (Tone::Bad, "The sign-in no longer works. Sign in again.".into()),
        (ProviderId::OpenAi, _) => return (Tone::Quiet, "Not signed in".into()),
        (ProviderId::ClaudeCode, Some(AuthState::External { detail })) if !cli_found(detail) => {
            return (Tone::Quiet, "The claude program was not found on this computer".into());
        }
        (ProviderId::ClaudeCode, _) => return (Tone::Good, "Through the claude program and its own sign-in".into()),
        (ProviderId::Custom(_), _) => {
            return (Tone::Good, p.keys.base_url.as_deref().map_or_else(|| "Built in".to_string(), |url| format!("Your own endpoint, {url}")));
        }
        _ => {}
    }
    if let Some(slot) = p.keys.active_slot().or_else(|| p.keys.slots.first()) {
        let mut text = match &slot.source {
            KeySource::Stored if p.keys.slots.len() > 1 => format!("{} keys, “{}” in use", p.keys.slots.len(), if slot.label.trim().is_empty() { &slot.id } else { &slot.label }),
            KeySource::Stored => "Your API key".to_string(),
            KeySource::Env { var } => format!("Key from the environment, {var}"),
            KeySource::ShellRc { var, file } => format!("Key from {file}, {var}"),
        };
        return match &slot.last_check {
            Some(check) if !check.ok => (Tone::Bad, format!("{text} · {}", check.message.trim())),
            Some(check) => {
                text.push_str(&format!(" · worked {}", ago(check.checked_ms, now)));
                (Tone::Good, text)
            }
            None => (Tone::Good, text),
        };
    }
    if let Some(d) = p.keys.detected.first() {
        return (Tone::Quiet, format!("A key was found in {}. It is not used until you switch it on.", source_where(&d.source)));
    }
    if let Some(url) = &p.keys.base_url {
        return (Tone::Good, format!("Your own server, {url}"));
    }
    if gateway_only(p) {
        return (Tone::Quiet, "Reached through OpenRouter, with its key".into());
    }
    (Tone::Quiet, "Not connected yet".into())
}

/// Does `p` match what was typed into the search field (lowercase, trimmed)? Name, slug, id and aliases.
fn matches_query(p: &ProviderState, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let has = |text: &str| text.to_lowercase().contains(query);
    has(&p.name)
        || has(&p.id.to_string())
        || p.id.catalog_slug().is_some_and(has)
        || p.entry.as_ref().is_some_and(|e| e.aliases.iter().any(|a| has(a)))
}

/// A key can be added where it would be used: a provider with an API of its own, the gateway, search and the
/// providers that only make media. Providers reached through OpenRouter only take their key there.
fn can_add_key(p: &ProviderState) -> bool {
    p.id.uses_api_keys() && !google_signin(p) && p.entry.as_ref().is_some_and(|e| e.is_direct() || e.kind != ProviderKind::Chat)
}

/// A row that signs in with Google (Application Default Credentials) instead of a key (gemini.md §2).
pub(super) fn google_signin(p: &ProviderState) -> bool { p.entry.as_ref().is_some_and(|e| e.uses_google_adc()) }

/// A row whose sign-in is made with a program in a terminal: Google's, and Grok's.
fn program_signin(p: &ProviderState) -> bool { google_signin(p) || p.id.is_grok_cli() }

/// What such a row says about itself: `(signed in, text)`. Signed in: "Signed in as you@x · project p".
/// Otherwise the daemon's note (signed out with the command to run, no project, an expired sign-in).
pub(super) fn signin_line(p: &ProviderState) -> Option<(bool, String)> {
    if !program_signin(p) {
        return None;
    }
    if let Some(si) = &p.keys.signed_in {
        return Some((true, match si.account.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
            Some(a) => format!("Signed in as {a}"),
            None => "Signed in".to_string(),
        }));
    }
    let note = p.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
    // A daemon that says it only in the note: "Signed in as you@x · project p. Requests go to Vertex AI …".
    if let Some(n) = note.filter(|n| n.starts_with("Signed in")) {
        return Some((true, n.split(". ").next().unwrap_or(n).trim_end_matches('.').to_string()));
    }
    let command = if p.id.is_grok_cli() { GROK_SIGNIN_COMMAND } else { GOOGLE_SIGNIN_COMMAND };
    Some((false, note.map_or_else(|| format!("Not signed in. Run `{command}` in a terminal, then come back."), str::to_string)))
}

/// The commands an open Google sign-in row offers to copy. The `google-cloud` row always offers the sign-in (to sign
/// in, or again as someone else); the ADK row offers `mlc adk install` when its note asks for it, else the sign-in
/// while it is not signed in. Grok's is as the ADK row.
pub(super) fn copy_commands(p: &ProviderState) -> Vec<&'static str> {
    if p.id.is_grok_cli() {
        return match signin_line(p) {
            Some((true, _)) => Vec::new(),
            _ if p.note.as_deref().is_some_and(|n| n.contains(GROK_INSTALL_COMMAND)) => vec![GROK_INSTALL_COMMAND],
            _ => vec![GROK_SIGNIN_COMMAND],
        };
    }
    if !google_signin(p) {
        return Vec::new();
    }
    if !p.entry.as_ref().is_some_and(|e| e.is_adk_backend()) {
        return vec![GOOGLE_SIGNIN_COMMAND];
    }
    if p.note.as_deref().is_some_and(|n| n.contains(ADK_INSTALL_COMMAND)) {
        vec![ADK_INSTALL_COMMAND]
    } else if p.keys.signed_in.is_none() {
        vec![GOOGLE_SIGNIN_COMMAND]
    } else {
        Vec::new()
    }
}

/// Providers without an API of ours: chat models reached through OpenRouter.
fn gateway_only(p: &ProviderState) -> bool {
    p.id != ProviderId::OpenRouter && p.entry.as_ref().is_some_and(|e| !e.is_direct() && e.kind == ProviderKind::Chat)
}

/// An address field is offered for Firecrawl (a self-hosted one) and where an address is set already.
fn url_field(p: &ProviderState) -> Option<UrlField> {
    let slug = p.id.catalog_slug()?;
    let standard = p.entry.as_ref().and_then(|e| e.direct.as_ref().map(|d| d.base_url.clone()));
    if slug != "firecrawl" && p.keys.base_url.is_none() {
        return None;
    }
    Some(UrlField { placeholder: standard.unwrap_or_else(|| "https://".into()), current: p.keys.base_url.clone() })
}

/// `"just now"`, `"5 min ago"`, `"3 h ago"`, `"2 d ago"`.
fn ago(ms: Millis, now: Millis) -> String {
    let secs = now.saturating_sub(ms) / 1000;
    match secs {
        0..=44 => "just now".into(),
        45..=3_599 => format!("{} min ago", (secs + 30) / 60),
        3_600..=86_399 => format!("{} h ago", (secs + 1_800) / 3_600),
        _ => format!("{} d ago", (secs + 43_200) / 86_400),
    }
}

fn count(n: u32, what: &str) -> String { if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") } }

/// "135 providers, 477 models, updated 3 h ago"; `known` is how many providers the list holds.
fn catalog_line(c: Option<&CatalogStatus>, known: usize, now: Millis) -> String {
    // The daemon reports the catalog's state when it changes; until then only the list itself is known.
    let Some(c) = c else {
        let known = u32::try_from(known).unwrap_or(u32::MAX);
        return format!("{}. Refresh to see the model count and the latest list.", count(known, "provider"));
    };
    let when = match (c.fetched_ms, c.source) {
        (Some(ms), _) => format!("updated {}", ago(ms, now)),
        (None, CatalogSource::Snapshot) => "built-in list".into(),
        (None, CatalogSource::Cache) => "saved list".into(),
        (None, CatalogSource::Live) => "just updated".into(),
    };
    format!("{}, {}, {when}", count(c.providers, "provider"), count(c.models, "model"))
}

/// The credit line of a gateway or search provider: what its active key's last check found.
fn credit_line(p: &ProviderState, now: Millis) -> Option<(bool, String)> {
    let slot = p.keys.active_slot()?;
    Some(match &slot.last_check {
        Some(c) => (c.ok, check_text(c, now)),
        None => (true, "Not checked yet. Test the key to see what is left.".into()),
    })
}

/// "Key accepted · $4.10 of credit left · checked 3 h ago".
fn check_text(c: &KeyCheck, now: Millis) -> String {
    let mut text = c.message.trim().to_string();
    if let Some(d) = c.detail.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        text.push_str(" · ");
        text.push_str(d);
    }
    text.push_str(&format!(" · checked {}", ago(c.checked_ms, now)));
    text
}

fn source_var(s: &KeySource) -> Option<&str> {
    match s {
        KeySource::Stored => None,
        KeySource::Env { var } | KeySource::ShellRc { var, .. } => Some(var),
    }
}

/// "the environment" / "~/.zshrc" for a key that is not stored by Malachite.
fn source_where(s: &KeySource) -> String {
    match s {
        KeySource::Stored => "Malachite".into(),
        KeySource::Env { .. } => "the environment".into(),
        KeySource::ShellRc { file, .. } => file.clone(),
    }
}

/// The slot that holds a detected key, if the daemon lists it among the slots.
fn slot_of<'a>(d: &DetectedKey, slots: &'a [KeySlot]) -> Option<&'a KeySlot> {
    slots.iter().find(|s| s.source == d.source || (s.source != KeySource::Stored && source_var(&s.source) == Some(d.var.as_str())))
}

/// The detected keys that are not saved yet: they are drawn as their own rows, not as slots.
fn unsaved(p: &ProviderState) -> Vec<&DetectedKey> { p.keys.detected.iter().filter(|d| !d.saved).collect() }

/// Slots the page lists: every one except those a detected, unsaved key stands for.
fn listed_slots(p: &ProviderState) -> Vec<&KeySlot> {
    let detected = unsaved(p);
    p.keys.slots.iter().filter(|s| !detected.iter().any(|d| slot_of(d, std::slice::from_ref(s)).is_some())).collect()
}

/// Only `https` addresses are ever opened from this page.
fn is_https(url: &str) -> bool { url.trim().get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) }

fn open_https(url: &str, cx: &mut App) {
    if is_https(url) {
        cx.open_url(url.trim());
    }
}

// ───────────────────────────── drawing ─────────────────────────────

fn tagged(selector: impl Into<String>, inner: impl IntoElement) -> Div {
    let selector: String = selector.into();
    div().flex_none().debug_selector(move || selector.clone()).child(inner)
}

fn id_of(parts: &[&str]) -> ElementId { ElementId::Name(SharedString::from(parts.join(":"))) }

impl Render for ProvidersPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.items_for(cx);
        self.sync(items);
        self.refresh_entries(cx);
        let follow = self.root.upgrade().and_then(|root| root.update(cx, |root, cx| root.follow_chat(cx)));
        let c = &cx.theme().colors;
        stack()
            .id("providers-body")
            .debug_selector(|| "settings-page:providers".into())
            .flex_1()
            .min_h_0()
            .px(px(self.inset))
            .pt(px(PAGE_VERTICAL))
            .pb(px(12.))
            .gap(px(20.))
            .on_key_down(cx.listener(|page, ev: &KeyDownEvent, window, cx| {
                let m = ev.keystroke.modifiers;
                if ev.keystroke.key == "tab" && !m.control && !m.alt && !m.platform && page.tab(m.shift, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(
                page_heading("Providers", "The accounts and API keys your agents work with.", cx)
                    .children(follow)
                    .child(self.dropdown(Pick::Add, "Add a provider…".into(), true, window, cx).w(px(190.))),
            )
            .child(
                div()
                    .id("keys-list")
                    .debug_selector(|| "keys:list".into())
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list(self.list.clone(), cx.processor(|page, ix, window, cx| page.item(ix, window, cx))).guard_scroll(&self.list, ("providers-list", cx.entity_id())).size_full())
                    .when(self.reveal.is_some(), |v| {
                        let page = cx.entity();
                        let laid_out = canvas(move |_, window, cx| window.defer(cx, move |_, cx| page.update(cx, |p, cx| p.reveal_opened(cx))), |_, _, _, _| {});
                        v.child(laid_out.absolute().size_0())
                    })
                    .child(div().absolute().top_0().bottom_0().left_0().right(px(-self.inset)).child(mlc_ui_kit::scroll::list_scrollbar(&self.list, c.scrollbar, &self.thumb))),
            )
    }
}

impl ProvidersPage {
    fn item(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.items.get(ix).cloned() else { return div().into_any_element() };
        let el = match item {
            Item::Heading(title) => self.heading(title, cx),
            Item::Note(text) => self.note(text, cx),
            Item::Empty => self.empty(cx),
            Item::Row(id) => self.provider(&id, window, cx),
            Item::Defaults => self.defaults(window, cx),
        };
        div().w_full().pb(px(8.)).child(el).into_any_element()
    }

    /// The button of a dropdown, with its list over the page while it is open. The caller sizes it.
    fn dropdown(&self, pick: Pick, label: SharedString, chosen: bool, window: &Window, cx: &Context<Self>) -> Div {
        let open = self.picking == Some(pick);
        let slug = pick.slug();
        let trigger = select_button(("providers-pick", pick.index()), label.clone(), !chosen, open, false, cx)
            .debug_selector(move || format!("providers:{slug}"))
            .aria_label(pick.title())
            .aria_value(label)
            .track_focus(&self.triggers[pick.index()])
            .w_full()
            .h(select_height(cx))
            .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                page.toggle_list(pick, window, cx)
            }))
            .on_key_down(cx.listener(move |page, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "down" && !ev.keystroke.modifiers.modified() && page.picking != Some(pick) {
                    cx.stop_propagation();
                    page.toggle_list(pick, window, cx);
                }
            }));
        let place = &self.places[pick.index()];
        let chrome = px(LIST_CHROME + if pick == Pick::Add { LIST_FOOT } else { 0. });
        let (above, height) = place.room(px(OPTION * self.entries.len().clamp(1, LIST_ROWS) as f32) + chrome, window);
        let list = open.then(|| self.entry_list(pick, height - chrome, window, cx).into_any_element());
        dropdown(place, trigger, above, list).flex_none()
    }

    fn entry_list(&self, pick: Pick, height: Pixels, window: &Window, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let count = self.entries.len();
        let entries = if count == 0 {
            let typed = !self.find.read(cx).is_empty();
            div()
                .id("providers-none")
                .debug_selector(|| "providers:none".into())
                .role(Role::Status)
                .h(px(OPTION))
                .px(px(10.))
                .py(px(8.))
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child(match pick {
                    _ if typed => "Nothing has that name.",
                    Pick::Favorite => "Every model is a favorite already, or none is known yet.",
                    _ => "There is nothing to choose from yet.",
                })
                .into_any_element()
        } else {
            uniform_list(
                ("providers-entries", pick.index()),
                count,
                cx.processor(move |page, range: std::ops::Range<usize>, _, cx| range.filter_map(|ix| page.entry_row(pick, ix, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.entry_scroll)
            .with_decoration(ListScrollbar::new(cx.entity_id(), &self.entry_scroll))
            .h(height.max(px(OPTION)))
            .w_full()
            .into_any_element()
        };
        select_panel(("providers-panel", pick.index()), cx)
            .debug_selector(|| "providers:list".into())
            .aria_label(pick.title())
            .track_focus(&self.panel)
            .capture_key_down(cx.listener(Self::list_keys))
            .on_mouse_down_out(cx.listener(move |page, ev: &MouseDownEvent, window, cx| {
                if !page.places[pick.index()].contains(ev.position) {
                    page.close_list(window, cx);
                }
            }))
            .w(px(LIST_W).min(window.viewport_size().width - px(16.)))
            .child(mlc_ui_kit::panel::search(&self.find, window, cx))
            .child(entries)
            .when(pick == Pick::Add, |panel| panel.child(self.catalog_foot(cx)))
    }

    fn entry_row(&self, pick: Pick, ix: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let entry = self.entries.get(ix)?;
        let name = match &entry.choice {
            Choice::Provider(id) => id.to_string(),
            Choice::Model(id) => id.clone(),
        };
        let selector = format!("providers:{}:{name}", pick.slug());
        // Only the default provider is a choice that stays; the other two lists add something.
        let chosen = (pick == Pick::Default).then(|| entry.choice == Choice::Provider(preferred_provider(self.store.read(cx))));
        let detail = Some(entry.detail.clone()).filter(|d| !d.is_empty());
        Some(
            select_option(("providers-entry", ix), entry.label.clone(), detail, chosen, self.cursor == ix, false, cx)
                .debug_selector(move || selector)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(self.entries.len())
                .on_mouse_move(cx.listener(move |page, _, _, cx| {
                    if page.cursor != ix {
                        page.cursor = ix;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    page.choose_at(ix, window, cx)
                }))
                .into_any_element(),
        )
    }

    /// Below the providers to add: how old the list is, and whether it offers those without chat models.
    fn catalog_foot(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let catalog = s.providers.catalog.as_ref();
        let error = self.refresh_error.clone().or_else(|| catalog.and_then(|c| c.error.clone().map(|e| format!("The last refresh failed: {e}").into())));
        let failed = error.is_some();
        let text = error.unwrap_or_else(|| catalog_line(catalog, s.providers.list.len(), now_ms()).into());
        stack()
            .flex_none()
            .h(px(LIST_FOOT - 4.))
            .justify_center()
            .gap(px(6.))
            .px(px(8.))
            .border_t_1()
            .border_color(c.border)
            .child(
                line()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("keys-catalog")
                            .debug_selector(|| "keys:catalog".into())
                            .role(if failed { Role::Alert } else { Role::Status })
                            .aria_label(text.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(t.metrics.text_xs)
                            .text_color(if failed { c.danger } else { c.text_muted })
                            .tooltip(Tooltip::text(text.clone()))
                            .child(text),
                    )
                    .child(tagged(
                        "keys:refresh-catalog",
                        Button::new("keys-refresh-catalog", if self.refreshing { "Refreshing…" } else { "Refresh catalog" })
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Xs)
                            .icon(ic::REFRESH)
                            .disabled(self.refreshing || !s.connection.is_connected())
                            .tooltip("Fetch OpenRouter's lists of providers and models now")
                            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| page.refresh_catalog(cx))),
                    )),
            )
            .child(tagged(
                "keys:non-chat",
                Switch::new("keys-non-chat", self.include_non_chat)
                    .label("Show providers without chat models")
                    .on_change(cx.listener(|page, on: &bool, _, cx| page.set_non_chat(*on, cx))),
            ))
    }

    fn heading(&self, title: SharedString, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        line()
            .id(ElementId::Name(format!("keys-heading-{title}").into()))
            .role(Role::Heading)
            .aria_label(title.clone())
            .min_h(px(32.))
            .pt(px(20.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(t.metrics.text_lg)
            .child(title)
            .into_any_element()
    }

    fn note(&self, text: SharedString, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        table(&t.colors)
            .child(
                line()
                    .id("keys-note")
                    .debug_selector(|| "keys:note".into())
                    .role(Role::Status)
                    .aria_label(text.clone())
                    .min_h(px(ROW_HEIGHT))
                    .px(px(ROW_INSET))
                    .gap(px(8.))
                    .text_size(t.metrics.text_sm)
                    .text_color(t.colors.text_muted)
                    .child(glyph(ic::INFO))
                    .child(div().flex_1().min_w_0().child(text)),
            )
            .into_any_element()
    }

    /// Nothing is connected: what most people start with, one click away.
    fn empty(&self, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let usual = [
            (ProviderId::OpenRouter, "OpenRouter", "One key for almost every model"),
            (ProviderId::OpenAi, "ChatGPT", "Sign in with the plan you have"),
            (ProviderId::ClaudeCode, "Claude Code", "Your Claude plan, through the claude program"),
            (ProviderId::from_slug(mlc_protocol::providers::GROK_CLI), "Grok", "Your Grok plan, through the grok program"),
        ];
        let choices = usual.into_iter().filter(|(id, ..)| state_of(s, id).is_some()).map(|(id, name, what)| {
            let slug = id.to_string();
            let mark = provider_mark(&id.mark_key(), name, px(24.), cx);
            control(id_of(&["providers-usual", &slug]), format!("Connect {name}. {what}").into(), false, false, cx)
                .debug_selector(move || format!("providers:usual:{slug}"))
                .w_full()
                .h(px(ROW_HEIGHT))
                .px(px(ROW_INSET))
                .gap(px(12.))
                .rounded_none()
                .border_t_1()
                .border_color(c.border)
                .text_color(c.text)
                .child(mark)
                .child(div().flex_none().child(name))
                .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_sm).font_weight(FontWeight::NORMAL).text_color(c.text_muted).child(what))
                .child(glyph(ic::PLUS).text_color(c.text_muted))
                .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.show(id.clone(), window, cx)))
        });
        table(c)
            .debug_selector(|| "providers:empty".into())
            .child(
                stack()
                    .px(px(ROW_INSET))
                    .py(px(16.))
                    .gap(px(4.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Nothing is connected yet"))
                    .child(
                        div()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .child("Agents need a provider to think with. Start with one of these, or find yours under “Add a provider…”."),
                    ),
            )
            .children(choices)
            .into_any_element()
    }

    /// What a new agent starts with, and the models that lead the picker.
    fn defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let chosen = preferred_provider(s);
        let preferred = state_of(s, &chosen).map_or_else(|| provider_label(&chosen), |p| p.name.clone());
        let mut chips = line().flex_wrap().gap(px(6.)).px(px(ROW_INSET)).pb(px(14.));
        for (n, id) in s.prefs.favorite_models.iter().enumerate() {
            let name = s.models.iter().find(|m| m.id == *id).map_or_else(|| id.clone(), |m| m.display_name.clone());
            let (model, selector) = (id.clone(), format!("settings:favorite:{id}"));
            chips = chips.child(
                control(id_of(&["favorite", id]), format!("Remove favorite {name}").into(), false, false, cx)
                    .h(px(28.))
                    .gap(px(6.))
                    .pl(px(9.))
                    .pr(px(7.))
                    .bg(c.hover)
                    .text_color(c.text)
                    .text_size(t.metrics.text_sm)
                    .debug_selector(move || selector)
                    .tooltip(Tooltip::with_meta("Remove from favorites", id.clone()))
                    .child(name)
                    .when(n < 9, |v| v.child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(keys::label(&format!("secondary-{}", n + 1)))))
                    .child(glyph(ic::CLOSE).text_size(px(12.)).text_color(c.text_muted))
                    .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        page.toggle_favorite(&model, cx)
                    })),
            );
        }
        let any = !s.prefs.favorite_models.is_empty();
        table(c)
            .track_focus(&self.defaults)
            .child(
                preference_row("Default provider", "Chosen for you when you make a new agent.", false, cx)
                    .child(self.dropdown(Pick::Default, preferred.into(), true, window, cx).w(px(TRIGGER_W)).max_w(gpui::relative(0.5))),
            )
            .child(
                preference_row("Favorite models", "First in the chat's model picker.", true, cx)
                    .child(self.dropdown(Pick::Favorite, "Add a favorite…".into(), false, window, cx).w(px(TRIGGER_W)).max_w(gpui::relative(0.5))),
            )
            .when(any, |v| v.child(chips))
            .into_any_element()
    }

    /// One provider: its row, and what it holds while it is open. The state it needs is made first, then the store
    /// is borrowed for drawing.
    fn provider(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let handle = self.toggle_handle(id, cx);
        let shell_handle = self.shells.entry(id.clone()).or_insert_with(|| cx.focus_handle().tab_stop(false)).clone();
        let open = self.open.contains(id);
        let mut account = None;
        let root = self.root.upgrade();
        if open {
            self.ensure_form(id, window, cx);
            let sign_in = self.sign_in_handle(id, cx);
            account = root.as_ref().and_then(|root| root.update(cx, |root, cx| root.account_panel(id, &sign_in, cx)));
        }
        let signing_in = root.is_some_and(|root| root.read(cx).is_signing_in(id));
        let store = self.store.clone();
        let s = store.read(cx);
        let Some(p) = state_of(s, id) else { return div().into_any_element() };
        let p = p.as_ref();
        let t = cx.theme();
        let c = &t.colors;
        let slug = id.to_string();
        let now = now_ms();

        let (tone, text) = standing(p, s.auth_for(id).map(|a| &a.state), signing_in, now);
        let default = preferred_provider(s) == *id;
        let name = p.name.clone();
        let label = format!("{name}, {text}{}", if default { ", default for new agents" } else { "" });
        let provider = id.clone();
        let (accent, hover) = (c.focus, c.hover);
        let header = line()
            .id(id_of(&["keys-row", &slug]))
            .debug_selector({
                let slug = slug.clone();
                move || format!("keys:row:{slug}")
            })
            .role(Role::Button)
            .aria_expanded(open)
            .aria_label(label)
            .track_focus(&handle)
            .cursor_pointer()
            .w_full()
            .min_h(px(ROW_HEIGHT))
            .px(px(ROW_INSET))
            .py(px(8.))
            .gap(px(12.))
            .rounded(px(9.))
            .border_1()
            .border_color(gpui::transparent_black())
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.border_color(accent))
            .child(provider_mark(&id.mark_key(), &p.name, px(28.), cx))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(name))
                    .child(
                        line()
                            .min_w_0()
                            .gap(px(6.))
                            .text_size(t.metrics.text_sm)
                            .child(glyph(tone.icon()).text_size(px(14.)).text_color(tone.color(c)))
                            .child(div().flex_1().min_w_0().truncate().text_color(if tone == Tone::Bad { c.danger } else { c.text_muted }).child(text)),
                    ),
            )
            .when(default, |h| h.child(tagged(format!("providers:is-default:{slug}"), Chip::new("Default"))))
            .child(glyph(if open { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT }).text_size(px(14.)).text_color(c.text_muted))
            .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.toggle(provider.clone(), window, cx)));

        let mut shell = table(c)
            .id(id_of(&["keys-provider", &slug]))
            .debug_selector({
                let slug = slug.clone();
                move || format!("keys:provider:{slug}")
            })
            .w_full()
            .track_focus(&shell_handle)
            .child(header);
        if open {
            shell = shell.child(self.body(p, id, account, now, cx));
        }
        let id = id.clone();
        shell
            .on_key_down(cx.listener(move |page, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() && page.escape(&id, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .into_any_element()
    }

    /// What an open provider holds, top to bottom: its account, how it is reached, the credit, the keys found outside
    /// Malachite, the stored keys, the add-a-key form and the address field.
    fn body(&self, p: &ProviderState, id: &ProviderId, account: Option<Div>, now: Millis, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let slug = id.to_string();
        let gateway = *id == ProviderId::OpenRouter;
        let mut body = stack().w_full().gap(px(10.)).px(px(ROW_INSET)).pb(px(16.)).pt(px(12.)).border_t_1().border_color(c.border).children(account);
        let muted = |text: SharedString| div().min_w_0().text_size(t.metrics.text_sm).text_color(c.text_muted).child(text);

        if program_signin(p) {
            return self.signin_body(p, body, cx);
        }
        if !p.id.uses_api_keys() || p.entry.is_none() {
            let text: SharedString = match id {
                ProviderId::OpenAi => "This is your ChatGPT plan. An OpenAI API key is a provider of its own: add “OpenAI”.".into(),
                ProviderId::ClaudeCode => "This is your own Claude plan. An Anthropic API key is a provider of its own: add “Anthropic”.".into(),
                _ => p.note.clone().unwrap_or_else(|| "An endpoint of your own.".into()).into(),
            };
            return body.child(muted(text));
        }
        if gateway {
            let models = p.models.map_or_else(|| "One key for the models of almost every provider.".to_string(), |n| format!("One key for {} of almost every provider.", count(n, "model")));
            body = body.child(muted(models.into()));
        }

        if gateway_only(p) {
            body = body
                .child(div().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_sm).child("Reached through OpenRouter"))
                .child(
                    div()
                        .min_w_0()
                        .text_size(t.metrics.text_sm)
                        .text_color(c.text_muted)
                        .child(format!("{} has no API of its own that Malachite knows. To use your own account with it, add its key as BYOK (bring your own key) on ", p.name))
                        .child(div().text_color(c.accent).child(BYOK_URL)),
                );
            // Without OpenRouter there is nothing to reach it through: lead there.
            let ready = self.items.iter().any(|i| *i == Item::Row(ProviderId::OpenRouter));
            body = body.when(!ready && state_of(self.store.read(cx), &ProviderId::OpenRouter).is_some(), |b| {
                b.child(line().child(tagged(
                    format!("providers:set-up-openrouter:{slug}"),
                    Button::new(id_of(&["providers-set-up-openrouter", &slug]), "Set up OpenRouter")
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(|page, _: &ClickEvent, window, cx| page.show(ProviderId::OpenRouter, window, cx))),
                )))
            });
        } else if let Some(note) = p.note.clone().filter(|_| !gateway) {
            body = body.child(muted(note.into()));
        }
        if (gateway || p.kind == ProviderKind::Search) && let Some((ok, text)) = credit_line(p, now) {
            body = body.child(
                line()
                    .id("keys-credit")
                    .debug_selector(|| "keys:credit".into())
                    .gap(px(6.))
                    .text_size(t.metrics.text_sm)
                    .text_color(if ok { c.text_muted } else { c.danger })
                    // A key that was never tested has no verdict: a neutral mark, not a success check.
                    .child(glyph(if !ok { ic::WARNING } else if p.keys.active_slot().is_some_and(|s| s.last_check.is_none()) { ic::INFO } else { ic::CHECK }).text_size(px(15.)))
                    .child(text),
            );
        }

        // Keys found outside Malachite.
        for d in unsaved(p) {
            body = body.child(self.detected_row(p, d, cx));
        }
        // Stored (and environment-backed) keys.
        for slot in listed_slots(p) {
            body = body.child(self.slot_row(p, slot, now, cx));
        }

        let busy_save = self.busy.contains(&Op::Save(id.clone()));
        if let Some(form) = self.forms.get(id).filter(|_| can_add_key(p)) {
            let stored = p.keys.slots.iter().any(|s| s.source == KeySource::Stored);
            let provider = id.clone();
            let add = line()
                .gap(px(8.))
                .child(tagged(format!("keys:label-input:{slug}"), form.label.clone()).w(px(160.)))
                .child(tagged(format!("keys:key-input:{slug}"), form.key.clone()).flex_1().min_w(px(120.)))
                .child(tagged(
                    format!("keys:save:{slug}"),
                    Button::new(id_of(&["keys-save", &slug]), if busy_save { "Saving…" } else { "Save" })
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Md)
                        .icon(ic::CHECK)
                        .disabled(busy_save)
                        .tooltip(if stored { "Store this key next to the others" } else { "Store this key" })
                        .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.save_key(provider.clone(), window, cx))),
                ));
            body = body.child(stack().gap(px(6.)).child(add).children(self.msg_line(id, &format!("keys:msg:{slug}"), cx)));
            let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned());
            let url = p.entry.as_ref().and_then(|e| e.key_url.clone());
            body = body.child(
                line()
                    .flex_wrap()
                    .gap(px(10.))
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_muted)
                    .when_some(var, |l, v| l.child(div().min_w_0().child(format!("Also read from {v} in your environment and shell files."))))
                    .when_some(url.filter(|u| is_https(u)), |l, u| {
                        l.child(tagged(
                            format!("keys:get-key:{slug}"),
                            Button::new(id_of(&["keys-get", &slug]), "Get a key")
                                .variant(ButtonVariant::Ghost)
                                .size(ButtonSize::Xs)
                                .icon(ic::EXTERNAL)
                                .tooltip("Opens the provider's page for API keys in your browser")
                                .on_click(move |_, _, cx| open_https(&u, cx)),
                        ))
                    }),
            );
            if let Some(url_input) = form.url.clone() {
                let provider = id.clone();
                let busy_url = self.busy.contains(&Op::Url(id.clone()));
                body = body.child(
                    stack()
                        .gap(px(4.))
                        .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).child("API address"))
                        .child(
                            line()
                                .gap(px(8.))
                                .child(tagged(format!("keys:url-input:{slug}"), url_input).flex_1().min_w(px(160.)))
                                .child(tagged(
                                    format!("keys:save-url:{slug}"),
                                    Button::new(id_of(&["keys-save-url", &slug]), if busy_url { "Saving…" } else { "Save address" })
                                        .variant(ButtonVariant::Outline)
                                        .size(ButtonSize::Md)
                                        .disabled(busy_url)
                                        .tooltip("Leave it empty to go back to the standard address")
                                        .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.save_url(provider.clone(), window, cx))),
                                )),
                        )
                        .child(muted("Point Firecrawl at your own server. A self-hosted one needs no key.".into()).text_size(t.metrics.text_xs)),
                );
            }
        } else if !can_add_key(p) && let Some(m) = self.msgs.get(id) {
            // Actions on keys of a provider that takes none (an old key, a detected one) still report here.
            body = body.child(self.msg_view(m, &format!("keys:msg:{slug}"), cx));
        }
        body
    }

    /// An open Google sign-in row: the sign-in line, the commands to copy, "Test sign-in" and its answer. No key
    /// field and no key words: this row signs in (gemini.md §6).
    fn signin_body(&self, p: &ProviderState, body: Div, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let slug = p.id.to_string();
        let Some((signed_in, text)) = signin_line(p) else { return body };
        let status = line()
            .id(id_of(&["keys-signin", &slug]))
            .debug_selector({
                let slug = slug.clone();
                move || format!("keys:signin:{slug}")
            })
            .role(Role::Status)
            .aria_label(SharedString::from(text.clone()))
            .items_start()
            .gap(px(6.))
            .text_size(t.metrics.text_sm)
            .text_color(if signed_in { c.success } else { c.text_muted })
            .child(glyph(if signed_in { ic::CHECK } else { ic::INFO }).text_size(px(15.)))
            .child(div().min_w_0().child(text));
        let mut buttons = line().flex_wrap().gap(px(8.));
        for command in copy_commands(p) {
            let signs_in = matches!(command, GOOGLE_SIGNIN_COMMAND | GROK_SIGNIN_COMMAND);
            let (label, tip) = if signs_in {
                ("Copy sign-in command", "Copies the command. Run it in a terminal; this page updates when the sign-in is there.")
            } else if command == GROK_INSTALL_COMMAND {
                ("Copy install command", "Copies the command. Run it in a terminal to install the program these agents run with.")
            } else {
                ("Copy install command", "Copies the command. Run it in a terminal to install Google's ADK for these agents.")
            };
            let provider = p.id.clone();
            let what = if signs_in { "signin" } else { "install" };
            buttons = buttons.child(tagged(
                format!("keys:copy-{what}:{slug}"),
                Button::new(id_of(&["keys-copy", what, &slug]), label)
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .icon(ic::COPY)
                    .tooltip(tip)
                    .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| page.copy_command(&provider, command, cx))),
            ));
        }
        let testable = signed_in && google_signin(p) && p.entry.as_ref().is_some_and(|e| !e.is_adk_backend());
        if testable {
            let busy = self.busy.contains(&Op::SignIn(p.id.clone()));
            let provider = p.id.clone();
            buttons = buttons.child(tagged(
                format!("keys:test-signin:{slug}"),
                Button::new(id_of(&["keys-test-signin", &slug]), if busy { "Testing…" } else { "Test sign-in" })
                    .variant(ButtonVariant::Ghost)
                    .size(ButtonSize::Sm)
                    .disabled(busy)
                    .tooltip("Asks Google whether the sign-in works for this project (a free call)")
                    .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| page.test_signin(provider.clone(), cx))),
            ));
        }
        // The last answer said the Vertex AI API is off: offer to turn it on (the owner's click only).
        let off = self.msgs.get(&p.id).filter(|m| !m.ok).and_then(|m| mlc_protocol::keys::disabled_api_in(&m.text));
        let fix = off.map(|(_, project)| {
            let busy = self.busy.contains(&Op::EnableApi(p.id.clone()));
            let provider = p.id.clone();
            tagged(
                format!("keys:enable-api:{slug}"),
                Button::new(id_of(&["keys-enable-api", &slug]), if busy { "Turning it on…" } else { "Turn it on" })
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .disabled(busy)
                    .tooltip(format!(
                        "Turns the Vertex AI API on in project {project} with your Google sign-in. Your account needs the Service Usage Admin role; Google may bill the project for what agents use."
                    ))
                    .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| page.enable_api(provider.clone(), cx))),
            )
        });
        body.child(status).child(buttons).children(self.msg_line(&p.id, &format!("keys:msg:{slug}"), cx)).children(fix)
    }

    fn msg_line(&self, id: &ProviderId, selector: &str, cx: &Context<Self>) -> Option<AnyElement> {
        self.msgs.get(id).map(|m| self.msg_view(m, selector, cx))
    }

    fn msg_view(&self, m: &Msg, selector: &str, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let selector = selector.to_string();
        line()
            .id(ElementId::Name(format!("{selector}-line").into()))
            .debug_selector(move || selector.clone())
            .role(if m.ok { Role::Status } else { Role::Alert })
            .aria_label(m.text.clone())
            .items_start()
            .gap(px(6.))
            .text_size(t.metrics.text_sm)
            .text_color(if m.ok { c.success } else { c.danger })
            .child(glyph(if m.ok { ic::CHECK } else { ic::WARNING }).text_size(px(15.)))
            .child(div().min_w_0().child(m.text.clone()))
            .into_any_element()
    }

    /// A key found in the environment or a shell file: "Use this key" (a switch, bound to what the daemon says),
    /// where it was found, Test (while it is switched on) and "Save to Malachite". A found key is not a sign-in and
    /// is only used while the switch is on; the providers in `AUTO_SHELL_KEYS` arrive with it on.
    fn detected_row(&self, p: &ProviderState, d: &DetectedKey, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let slug = p.id.to_string();
        let slot = if d.enabled { slot_of(d, &p.keys.slots) } else { None };
        let active = slot.is_some_and(|s| p.keys.active_slot().is_some_and(|a| a.id == s.id));
        let (provider, var) = (p.id.clone(), d.var.clone());
        let saving = self.busy.contains(&Op::Import(p.id.clone(), d.var.clone()));
        let using = slot.is_some_and(|s| self.busy.contains(&Op::Use(p.id.clone(), s.id.clone())));
        let switching = self.busy.contains(&Op::Detect(p.id.clone()));
        let outcome = slot.and_then(|s| self.outcomes.get(&(p.id.clone(), s.id.clone())));
        let page = cx.entity().downgrade();
        let switch = {
            let provider = p.id.clone();
            tagged(
                format!("keys:use-detected:{slug}:{}", d.var),
                Switch::new(id_of(&["keys-use-detected", &slug, &d.var]), d.enabled)
                    .label("Use this key")
                    .aria_label(format!("Use this key, found in {} ({})", source_where(&d.source), d.var))
                    .disabled(switching)
                    .on_change(move |on: &bool, _, cx| {
                        let on = *on;
                        let provider = provider.clone();
                        let _ = page.update(cx, |page, cx| page.set_detected(provider, on, cx));
                    }),
            )
        };
        // Switched on but another key leads: offer to make this one lead.
        let lead = slot.filter(|_| !active).map(|s| {
            let (provider, slot) = (p.id.clone(), s.id.clone());
            tagged(
                format!("keys:make-active:{slug}:{}", d.var),
                Button::new(id_of(&["keys-make-active", &slug, &d.var]), "Make active")
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .disabled(using)
                    .tooltip("Send requests with this key instead of the one in use")
                    .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.use_slot(provider.clone(), slot.clone(), window, cx))),
            )
        });
        let test_button = slot.map(|s| self.test_button(p, s, cx));
        let found = format!("Found in {}. Not a sign-in: it is only used while this switch is on.", source_where(&d.source));
        let name = format!("{} {}", d.var, d.hint);
        stack()
            .gap(px(4.))
            .child(
                line()
                    .id(id_of(&["keys-detected", &slug, &d.var]))
                    .debug_selector({
                        let sel = format!("keys:detected:{slug}:{}", d.var);
                        move || sel.clone()
                    })
                    .role(Role::Group)
                    .aria_label(format!("{name}. {found}"))
                    .flex_wrap()
                    .gap(px(8.))
                    .min_h(px(36.))
                    .child(glyph(ic::KEY).text_color(c.text_muted).text_size(px(16.)))
                    .child(div().flex_1().min_w(px(160.)).truncate().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).child(name))
                    .child(switch)
                    .when(active, |l| l.child(Chip::new("In use").color(c.success)))
                    .children(lead)
                    .children(test_button)
                    .child(tagged(
                        format!("keys:save-detected:{slug}:{}", d.var),
                        Button::new(id_of(&["keys-save-detected", &slug, &d.var]), if saving { "Saving…" } else { "Save to Malachite" })
                            .variant(ButtonVariant::Subtle)
                            .size(ButtonSize::Sm)
                            .disabled(saving)
                            .tooltip("Copy the key into Malachite, so it keeps working without that file")
                            .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.import(provider.clone(), var.clone(), window, cx))),
                    )),
            )
            .child(
                div()
                    .id(id_of(&["keys-detected-note", &slug, &d.var]))
                    .debug_selector({
                        let sel = format!("keys:detected-note:{slug}:{}", d.var);
                        move || sel.clone()
                    })
                    .pl(px(24.))
                    .min_w_0()
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_muted)
                    .child(found),
            )
            .children(self.detect_msgs.get(&p.id).map(|m| self.msg_view(m, &format!("keys:detect-msg:{slug}"), cx)))
            .children(slot.and_then(|s| self.check_view(p, s, outcome, cx)))
    }

    fn test_button(&self, p: &ProviderState, s: &KeySlot, cx: &Context<Self>) -> AnyElement {
        let slug = p.id.to_string();
        let (provider, slot) = (p.id.clone(), s.id.clone());
        let busy = self.busy.contains(&Op::Test(p.id.clone(), s.id.clone()));
        tagged(
            format!("keys:test:{slug}:{}", s.id),
            Button::new(id_of(&["keys-test", &slug, &s.id]), if busy { "Testing…" } else { "Test" })
                .variant(ButtonVariant::Outline)
                .size(ButtonSize::Sm)
                .disabled(busy)
                .tooltip("Ask the provider whether this key works (one small request)")
                .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.test(provider.clone(), slot.clone(), window, cx))),
        )
        .into_any_element()
    }

    /// One key: its name, where it comes from, its last four characters, and Use / Test / Remove.
    fn slot_row(&self, p: &ProviderState, s: &KeySlot, now: Millis, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let slug = p.id.to_string();
        let active = p.keys.active_slot().is_some_and(|a| a.id == s.id);
        let stored = s.source == KeySource::Stored;
        let confirming = self.confirm.as_ref() == Some(&(p.id.clone(), s.id.clone()));
        let outcome = self.outcomes.get(&(p.id.clone(), s.id.clone()));
        let _ = now;
        let tag = match &s.source {
            KeySource::Stored => None,
            KeySource::Env { var } => Some(format!("environment · {var}")),
            KeySource::ShellRc { var, file } => Some(format!("{file} · {var}")),
        };
        let (provider, slot) = (p.id.clone(), s.id.clone());
        let use_button = (!active).then(|| {
            let busy = self.busy.contains(&Op::Use(p.id.clone(), s.id.clone()));
            let (provider, slot) = (provider.clone(), slot.clone());
            tagged(
                format!("keys:use:{slug}:{}", s.id),
                Button::new(id_of(&["keys-use", &slug, &s.id]), "Use")
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .disabled(busy)
                    .tooltip("Make this the key requests use")
                    .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.use_slot(provider.clone(), slot.clone(), window, cx))),
            )
        });
        let removal = stored.then(|| {
            let busy = self.busy.contains(&Op::Remove(p.id.clone(), s.id.clone()));
            if confirming {
                let (provider, slot) = (provider.clone(), slot.clone());
                let cancel = provider.clone();
                line()
                    .gap(px(6.))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.danger).child("Remove this key?"))
                    .child(tagged(
                        format!("keys:remove-confirm:{slug}:{}", s.id),
                        Button::new(id_of(&["keys-remove-yes", &slug, &s.id]), "Remove")
                            .variant(ButtonVariant::Danger)
                            .size(ButtonSize::Sm)
                            .disabled(busy)
                            .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.remove(provider.clone(), slot.clone(), window, cx))),
                    ))
                    .child(
                        Button::new(id_of(&["keys-remove-no", &slug, &s.id]), "Keep")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| page.cancel_remove(&cancel, cx))),
                    )
                    .into_any_element()
            } else {
                let (provider, slot) = (provider.clone(), slot.clone());
                tagged(
                    format!("keys:remove:{slug}:{}", s.id),
                    Button::new(id_of(&["keys-remove", &slug, &s.id]), "Remove")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .icon(ic::TRASH)
                        .tooltip("Delete this key from Malachite")
                        .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.remove(provider.clone(), slot.clone(), window, cx))),
                )
                .into_any_element()
            }
        });
        let name = if s.label.trim().is_empty() { s.id.clone() } else { s.label.clone() };
        let aria = format!("{name}, {}{}", s.hint, if active { ", in use" } else { "" });
        stack()
            .gap(px(4.))
            .child(
                line()
                    .id(id_of(&["keys-slot", &slug, &s.id]))
                    .debug_selector({
                        let sel = format!("keys:slot:{slug}:{}", s.id);
                        move || sel.clone()
                    })
                    .role(Role::Group)
                    .aria_label(aria)
                    .flex_wrap()
                    .gap(px(8.))
                    .min_h(px(36.))
                    .child(glyph(ic::KEY).text_color(c.text_muted).text_size(px(16.)))
                    .child(div().min_w_0().max_w(px(220.)).truncate().font_weight(FontWeight::MEDIUM).child(name))
                    .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_sm).text_color(c.text_muted).child(s.hint.clone()))
                    .when(active, |l| l.child(Chip::new("In use").color(c.success)))
                    .when_some(tag, |l, tag| l.child(div().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(tag)))
                    .child(div().flex_1().min_w(px(8.)))
                    .children(use_button)
                    .child(self.test_button(p, s, cx))
                    .children(removal),
            )
            .children(self.check_view(p, s, outcome, cx))
    }

    /// The last check of a key, or the answer to a test that is not in the store (yet).
    fn check_view(&self, p: &ProviderState, s: &KeySlot, outcome: Option<&Outcome>, cx: &Context<Self>) -> Option<AnyElement> {
        let t = cx.theme();
        let c = &t.colors;
        let now = now_ms();
        let recorded = s.last_check.as_ref().map(|c| c.checked_ms);
        // A test that ended: its answer, until the store has a newer check of its own.
        let (ok, text) = match outcome.filter(|o| o.baseline == recorded) {
            Some(o) => (o.ok, o.text.to_string()),
            None => {
                let check = s.last_check.as_ref()?;
                (check.ok, check_text(check, now))
            }
        };
        let busy = self.busy.contains(&Op::Test(p.id.clone(), s.id.clone()));
        let sel = format!("keys:check:{}:{}", p.id, s.id);
        Some(
            line()
                .id(ElementId::Name(format!("{sel}-line").into()))
                .debug_selector(move || sel.clone())
                .role(if ok { Role::Status } else { Role::Alert })
                .aria_label(text.clone())
                .items_start()
                .gap(px(6.))
                .pl(px(24.))
                .text_size(t.metrics.text_sm)
                .text_color(if ok { c.text_muted } else { c.danger })
                .child(glyph(if ok { ic::CHECK } else { ic::WARNING }).text_size(px(15.)))
                .child(div().min_w_0().child(text))
                .when(busy, |l| l.child(Spinner::new("keys-testing")))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests;
