//! The "API keys" page of Settings (docs/specs/providers.md §6, §10, §12), cmd-3.
//!
//! Every provider of the catalog in one searchable list. OpenRouter leads as a prominent card, then the search
//! providers (Brave Search, Firecrawl), then the providers that already have a key, then every other provider. Each
//! provider shows its mark, how it is reached (a chip), how many keys it has and, once expanded, its key slots (add,
//! name, choose the active one, test, remove) plus the keys found in the environment and in the user's shell files
//! ("Use it" / "Save to Malachite"). A key value is never displayed: the page holds one only while it sits in a
//! masked input, and the input is cleared as soon as the key is saved (or the row collapses).
//!
//! * The page is its own view ([`KeysPage`]) created through `window.use_keyed_state`: it needs state (inputs, which
//!   rows are open, what is running) that `Settings` has no field for, and a view re-renders only itself when a
//!   key request finishes. Everything it shows comes from `StoreState::providers`; everything it does is an
//!   `AppStore` provider action (`set_key`, `use_key`, `remove_key`, `test_key`, `import_keys`,
//!   `set_provider_base_url`, `refresh_catalog`, `refresh_providers`). Nothing here touches the network.
//! * The list is a GPUI `list` (virtualized, variable height): 135 providers scroll smoothly because only the rows
//!   in view, and a little around them, exist. An expanded row is taller than a collapsed one, which a
//!   `uniform_list` cannot do.
//! * Keyboard: Tab walks the controls, Enter in an input saves, Enter or Space on a row opens it, Escape closes the
//!   open row (or cancels a pending "Remove?") before it closes the dialog.
//! * Failures of an action are shown next to the field they belong to (the store returns the daemon's text); a
//!   test of a key shows the provider's answer next to that key.
//! * The Google sign-in rows (`ProviderEntry::credentials == "google_adc"`: `google-cloud`, `google-adk`;
//!   docs/specs/gemini.md §6) have their own section above the keyed providers. They take no key: an open one shows
//!   the sign-in line, "Copy sign-in command" (`agents-cli login -i`; Malachite runs no Google login itself, G21),
//!   "Test sign-in" while signed in, and for the ADK row a copy button for `mlc adk install` when the daemon asks
//!   for it.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Focusable, FontWeight, Hsla, KeyDownEvent, ListAlignment, ListState,
    Render, Role, SharedString, Subscription, Window, div, list, prelude::*, px,
};
use mlc_protocol::keys::KeyCheck;
use mlc_protocol::providers::ProviderKind;
use mlc_protocol::{CatalogSource, CatalogStatus, DetectedKey, KeyId, KeySlot, KeySource, Millis, ProviderId, ProviderState, Reach, now_ms};
use mlc_ui_kit::provider_mark::provider_mark;
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, Chip, InputEvent, ListScrollExt as _, Spinner, Switch, TextInput, icons as ic};
use mlc_ui_state::AppStore;
use mlc_ui_theme::{ActiveTheme as _, Colors};

use super::MalachiteRoot;
use super::settings::{PAGE_VERTICAL, Settings, glyph, line, stack};

/// What the user reads when the connected mlcd does not know the key requests.
const UPDATE_MLCD: &str = "Update mlcd to manage keys.";
/// The height an unmeasured row is assumed to have (a collapsed row), so the scroll range is right from the start.
const ROW_HEIGHT: f32 = 56.;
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

impl MalachiteRoot {
    pub(super) fn keys_view(&self, _d: &Settings, inset: f32, _cx: &Context<Self>) -> AnyElement {
        KeysHost { store: self.store.clone(), inset }.into_any_element()
    }
}

/// Creates the page view on first use and keeps it while the page is on screen; leaving the page drops it
/// (and with it every input).
#[derive(IntoElement)]
struct KeysHost {
    store: Entity<AppStore>,
    inset: f32,
}

impl RenderOnce for KeysHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let store = self.store.clone();
        let page = window.use_keyed_state("keys-page", cx, move |window, cx| KeysPage::new(store, window, cx));
        page.update(cx, |p, _| p.inset = self.inset);
        page
    }
}

// ───────────────────────────── what the list holds ─────────────────────────────

/// One entry of the list. Equality decides whether the list has to be rebuilt.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    Heading { title: SharedString, hint: Option<SharedString> },
    /// A provider drawn as an always-open card (OpenRouter, the search providers).
    Card(ProviderId),
    /// A provider drawn as a row that opens.
    Row(ProviderId),
    /// A message in place of the list (loading, unsupported, no match).
    Note(SharedString),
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

/// What the page shows of the store, compared on every store change (which also happens for streamed tokens).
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

pub(super) struct KeysPage {
    store: Entity<AppStore>,
    pub(super) inset: f32,
    /// The providers state last rendered; a store change that leaves it alone does not re-render the page.
    seen: Seen,
    search: Entity<TextInput>,
    list: ListState,
    thumb: mlc_ui_kit::scroll::ThumbDrag,
    items: Vec<Item>,
    query: String,
    open: HashSet<ProviderId>,
    toggles: HashMap<ProviderId, FocusHandle>,
    /// One handle per provider that holds the focus of everything inside it (not a tab stop): tells which list entry
    /// the keyboard is in, so Tab can carry on into entries the virtualized list has not drawn.
    shells: HashMap<ProviderId, FocusHandle>,
    forms: HashMap<ProviderId, Form>,
    msgs: HashMap<ProviderId, Msg>,
    /// What the daemon answered to the "Use this key" switch, shown beside it.
    detect_msgs: HashMap<ProviderId, Msg>,
    outcomes: HashMap<(ProviderId, KeyId), Outcome>,
    busy: HashSet<Op>,
    /// The slot whose "Remove" waits for a second click.
    confirm: Option<(ProviderId, KeyId)>,
    include_non_chat: bool,
    refreshing: bool,
    /// Why the catalog or the list could not be refreshed.
    refresh_error: Option<SharedString>,
    /// Why the first load failed (shown while nothing is loaded).
    load_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

#[cfg(test)]
thread_local! {
    /// The page the test is looking at (a keyed state has no other handle).
    pub(super) static LAST_PAGE: std::cell::RefCell<Option<gpui::WeakEntity<KeysPage>>> = const { std::cell::RefCell::new(None) };
}

impl KeysPage {
    fn new(store: Entity<AppStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TextInput::single_line(cx).field("Search providers").placeholder("Search providers by name"));
        let (seen, include_non_chat) = {
            let s = store.read(cx);
            (Seen::of(s), s.providers.include_non_chat)
        };
        let subscriptions = vec![
            cx.observe(&store, |this, store, cx| {
                let s = store.read(cx);
                if this.seen.differs(s) {
                    this.seen = Seen::of(s);
                    cx.notify();
                }
            }),
            cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Changed) {
                    cx.notify();
                }
            }),
        ];
        let mut page = KeysPage {
            store,
            inset: 28.,
            seen,
            search,
            list: ListState::new(0, ListAlignment::Top, px(OVERDRAW)),
            thumb: Default::default(),
            items: Vec::new(),
            query: String::new(),
            open: HashSet::new(),
            toggles: HashMap::new(),
            shells: HashMap::new(),
            forms: HashMap::new(),
            msgs: HashMap::new(),
            detect_msgs: HashMap::new(),
            outcomes: HashMap::new(),
            busy: HashSet::new(),
            confirm: None,
            include_non_chat,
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
        let include = self.include_non_chat;
        let task = self.store.update(cx, |s, cx| s.refresh_providers(include, cx));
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

    fn items_for(&self, query: &str, cx: &App) -> Vec<Item> {
        let s = self.store.read(cx);
        if !s.can_manage_keys() {
            return vec![Item::Note(UPDATE_MLCD.into())];
        }
        if !s.providers.loaded {
            let text = match &self.load_error {
                Some(e) => format!("Could not load providers: {e}"),
                None if s.connection.is_connected() => "Loading providers…".to_string(),
                None => "Not connected to mlcd. The providers appear once it is back.".to_string(),
            };
            return vec![Item::Note(text.into())];
        }
        let mut gateway = None;
        let (mut search, mut google, mut keyed, mut rest) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for p in s.providers.list.iter().filter(|p| matches_query(p, query)) {
            match (&p.id, p.kind) {
                (ProviderId::OpenRouter, _) => gateway = Some(Item::Card(p.id.clone())),
                (_, ProviderKind::Search) => search.push(Item::Card(p.id.clone())),
                // Above the two Google key rows, which stay where their keys put them (gemini.md §6).
                _ if google_signin(p) => google.push(Item::Row(p.id.clone())),
                _ if p.keys.has_key() => keyed.push(Item::Row(p.id.clone())),
                _ => rest.push(Item::Row(p.id.clone())),
            }
        }
        let mut items: Vec<Item> = gateway.into_iter().collect();
        let section = |items: &mut Vec<Item>, title: String, hint: Option<&str>, rows: Vec<Item>| {
            if !rows.is_empty() {
                items.push(Item::Heading { title: title.into(), hint: hint.map(|h| h.to_string().into()) });
                items.extend(rows);
            }
        };
        section(&mut items, "Web search".into(), Some("Agents search and read the web with these."), search);
        // The sign-in itself first, the ADK agents that use it after.
        google.sort_by_key(|i| !matches!(i, Item::Row(id) if s.provider(id).is_some_and(|p| p.entry.as_ref().is_some_and(|e| !e.is_adk_backend()))));
        section(&mut items, "Google sign-in".into(), Some("Gemini with your Google account, no key needed."), google);
        let n = keyed.len();
        section(&mut items, format!("With a key ({n})"), None, keyed);
        let n = rest.len();
        section(&mut items, format!("All providers ({n})"), None, rest);
        if items.is_empty() {
            let text = if query.is_empty() { "No providers.".to_string() } else { format!("No provider matches “{query}”.") };
            items.push(Item::Note(text.into()));
        }
        items
    }

    /// Tell the list what it now holds. A change of the entries starts the measuring over, keeping the scroll
    /// position unless the search text changed (then the top is where the first match is).
    fn sync(&mut self, items: Vec<Item>, query: String) {
        if items == self.items {
            return;
        }
        let top = self.list.logical_scroll_top();
        let keep = query == self.query && top.item_ix < items.len();
        self.list.reset_with_uniform_height(items.len(), px(ROW_HEIGHT));
        if keep {
            self.list.scroll_to(top);
        }
        self.items = items;
        self.query = query;
    }

    /// The row of `id` changed height: measure it again (the scroll position stays).
    fn remeasure(&self, id: &ProviderId) {
        if let Some(ix) = self.items.iter().position(|i| matches!(i, Item::Row(p) | Item::Card(p) if p == id)) {
            self.list.remeasure_items(ix..ix + 1);
        }
    }

    // ───────────────────────────── opening and closing ─────────────────────────────

    /// The keyboard anchor of a provider: its header. A row's header is a tab stop; a card's only holds the focus
    /// that would otherwise be lost when a control it was on is replaced.
    fn toggle_handle(&mut self, id: &ProviderId, tab_stop: bool, cx: &mut Context<Self>) -> FocusHandle {
        self.toggles.entry(id.clone()).or_insert_with(|| cx.focus_handle().tab_stop(tab_stop)).clone()
    }

    /// Put the keyboard on the provider's header before a control it is on goes away (a button that turns into a
    /// question or a chip): a focus that vanishes would leave Escape with nobody to hear it.
    fn park(&self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(h) = self.toggles.get(id) {
            window.focus(h, cx);
        }
    }

    fn prep(&self, id: &ProviderId, cx: &App) -> Option<Prep> {
        let s = self.store.read(cx);
        let p = s.provider(id)?;
        Some(Prep {
            name: p.name.clone(),
            can_key: can_add_key(p),
            url: url_field(p),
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
        // A provider without a key is opened to add one: the cursor goes where the key is pasted.
        if let (Some(form), Some(prep)) = (self.forms.get(&id), self.prep(&id, cx))
            && prep.can_key
            && !prep.has_keys
        {
            window.focus(&form.key.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// Close a row: its inputs go (a half-typed key with them) and the keyboard returns to the row.
    fn collapse(&mut self, id: &ProviderId, window: &mut Window, cx: &mut Context<Self>) {
        self.open.remove(id);
        self.forms.remove(id);
        self.msgs.remove(id);
        if self.confirm.as_ref().is_some_and(|(p, _)| p == id) {
            self.confirm = None;
        }
        if let Some(h) = self.toggles.get(id) {
            window.focus(h, cx);
        }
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
        if self.open.contains(id) {
            self.collapse(id, window, cx);
            return true;
        }
        false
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
            Item::Row(id) | Item::Card(id) => self.shells.get(id).is_some_and(|h| h.contains_focused(window, cx)),
            _ => false,
        })
    }

    fn has_stop(&self, ix: usize) -> bool { matches!(self.items.get(ix), Some(Item::Row(_) | Item::Card(_))) }

    /// Tab / Shift-Tab inside the list. GPUI walks only the controls that are drawn, and the list draws the rows in
    /// view and a little around them, so on its own Tab would wrap after the last drawn row. When it would leave
    /// the list (or go the wrong way), carry on into the next entry: scroll to it, and focus it once it is drawn.
    /// Returns whether the key was handled; when it was not, focus is where it was.
    fn tab(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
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
        let (card, id) = match self.items.get(ix) {
            Some(Item::Row(id)) => (false, id.clone()),
            Some(Item::Card(id)) => (true, id.clone()),
            _ => return,
        };
        // The entry may not be drawn yet, so its handle may not exist: make it now; the row adopts it when it is drawn.
        let h = self.toggle_handle(&id, !card, cx);
        window.focus(&h, cx);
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
        self.refresh_error = None;
        let task = self.store.update(cx, |s, cx| s.refresh_providers(on, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| {
                page.refresh_error = result.err().map(SharedString::from);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

// ───────────────────────────── plain helpers (unit tested) ─────────────────────────────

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

/// What a Google sign-in row says about itself: `(signed in, text)`. Signed in: "Signed in as you@x · project p".
/// Otherwise the daemon's note (signed out with the command to run, no project, an expired sign-in).
pub(super) fn signin_line(p: &ProviderState) -> Option<(bool, String)> {
    if !google_signin(p) {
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
    Some((false, note.map_or_else(|| format!("Not signed in. Run `{GOOGLE_SIGNIN_COMMAND}` in a terminal, then come back."), str::to_string)))
}

/// The commands an open Google sign-in row offers to copy. The `google-cloud` row always offers the sign-in (to sign
/// in, or again as someone else); the ADK row offers `mlc adk install` when its note asks for it, else the sign-in
/// while it is not signed in.
pub(super) fn copy_commands(p: &ProviderState) -> Vec<&'static str> {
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

fn reach_label(r: Reach) -> &'static str {
    match r {
        Reach::Direct => "Own key",
        Reach::Gateway => "Via OpenRouter",
        Reach::Subscription => "Sign-in",
        Reach::Cli => "CLI",
        Reach::Custom => "Custom",
        Reach::Unavailable => "Not configured",
    }
}

/// What the chip of a provider says. A key that only sits in a shell file or the environment is not "your key in
/// Malachite": say where it comes from instead of "Own key".
fn reach_chip(p: &ProviderState) -> &'static str {
    if p.reach == Reach::Direct && !p.keys.slots.is_empty() && p.keys.slots.iter().all(|s| s.source != KeySource::Stored) {
        return if p.keys.slots.iter().all(|s| matches!(s.source, KeySource::Env { .. })) { "From environment" } else { "From shell file" };
    }
    reach_label(p.reach)
}

fn reach_color(r: Reach, c: &Colors) -> Option<Hsla> {
    match r {
        Reach::Direct => Some(c.success),
        Reach::Gateway => Some(c.info),
        Reach::Subscription | Reach::Cli | Reach::Custom => Some(c.accent),
        Reach::Unavailable => None,
    }
}

/// The right-hand count of a row: its keys, or for a Google sign-in row whether it is signed in.
/// A note up to this long fits the header of its provider.
const HEADER_NOTE: usize = 80;

fn count_text(p: &ProviderState) -> String {
    match signin_line(p) {
        Some((true, _)) => "Signed in".into(),
        Some((false, _)) => "Signed out".into(),
        None => key_count(p.keys.slots.len()),
    }
}

fn key_count(n: usize) -> String {
    match n {
        0 => "No key".into(),
        1 => "1 key".into(),
        n => format!("{n} keys"),
    }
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

impl Render for KeysPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).text().trim().to_lowercase();
        let items = self.items_for(&query, cx);
        self.sync(items, query);
        let t = cx.theme();
        let c = &t.colors;
        let now = now_ms();
        let _ = window;
        let (catalog, connected, known) = {
            let s = self.store.read(cx);
            (s.providers.catalog.clone(), s.connection.is_connected(), s.providers.list.len())
        };
        let refresh_error = self.refresh_error.clone().or_else(|| catalog.as_ref().and_then(|c| c.error.clone().map(|e| format!("The last refresh failed: {e}").into())));
        let controls = line()
            .flex_none()
            .flex_wrap()
            .gap(px(12.))
            .child(
                div()
                    .id("keys-catalog")
                    .debug_selector(|| "keys:catalog".into())
                    .flex_1()
                    .min_w(px(220.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(catalog_line(catalog.as_ref(), known, now)),
            )
            .child(tagged(
                "keys:non-chat",
                Switch::new("keys-non-chat", self.include_non_chat)
                    .label("Show providers without chat models")
                    .on_change(cx.listener(|page, on: &bool, _, cx| page.set_non_chat(*on, cx))),
            ))
            .child(tagged(
                "keys:refresh-catalog",
                Button::new("keys-refresh-catalog", if self.refreshing { "Refreshing…" } else { "Refresh catalog" })
                    .variant(ButtonVariant::Outline)
                    .size(ButtonSize::Sm)
                    .icon(ic::REFRESH)
                    .disabled(self.refreshing || !connected)
                    .tooltip("Fetch OpenRouter's lists of providers and models now")
                    .on_click(cx.listener(|page, _: &ClickEvent, _, cx| page.refresh_catalog(cx))),
            ));
        stack()
            .id("keys-body")
            .debug_selector(|| "settings-page:keys".into())
            .flex_1()
            .min_h_0()
            .px(px(self.inset))
            .pt(px(PAGE_VERTICAL))
            .pb(px(12.))
            .gap(px(12.))
            .on_key_down(cx.listener(|page, ev: &KeyDownEvent, window, cx| {
                let m = ev.keystroke.modifiers;
                if ev.keystroke.key == "tab" && !m.control && !m.alt && !m.platform && page.tab(m.shift, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(
                stack()
                    .flex_none()
                    .gap(px(6.))
                    .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::SEMIBOLD).child("API keys"))
                    .child(
                        div()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .child("One OpenRouter key reaches every model. Add a provider's own key to use it directly, and a search key for web search."),
                    ),
            )
            .child(controls)
            .when_some(refresh_error, |v, e| {
                v.child(
                    div()
                        .id("keys-refresh-error")
                        .role(Role::Alert)
                        .aria_label(e.clone())
                        .flex_none()
                        .text_size(t.metrics.text_sm)
                        .text_color(c.danger)
                        .child(mlc_ui_kit::select::words("text", e)),
                )
            })
            .child(tagged("keys:search", div().w_full().child(self.search.clone())).w_full())
            .child(
                div()
                    .id("keys-list")
                    .debug_selector(|| "keys:list".into())
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(list(self.list.clone(), cx.processor(|page, ix, window, cx| page.item(ix, window, cx))).guard_scroll(&self.list, ("providers-list", cx.entity_id())).size_full())
                    .child(div().absolute().top_0().bottom_0().left_0().right(px(-self.inset)).child(mlc_ui_kit::scroll::list_scrollbar(&self.list, c.scrollbar, &self.thumb))),
            )
    }
}

impl KeysPage {
    fn item(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.items.get(ix).cloned() else { return div().into_any_element() };
        let el = match item {
            Item::Heading { title, hint } => self.heading(title, hint, cx),
            Item::Note(text) => self.note(text, cx),
            Item::Card(id) => self.provider(&id, true, window, cx),
            Item::Row(id) => self.provider(&id, false, window, cx),
        };
        div().w_full().pb(px(8.)).child(el).into_any_element()
    }

    fn heading(&self, title: SharedString, hint: Option<SharedString>, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        line()
            .id(ElementId::Name(format!("keys-heading-{title}").into()))
            .role(Role::Heading)
            .aria_label(title.clone())
            .h(px(32.))
            .pt(px(10.))
            .gap(px(8.))
            .child(div().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
            .when_some(hint, |h, hint| h.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(hint)))
            .into_any_element()
    }

    fn note(&self, text: SharedString, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        line()
            .id("keys-note")
            .debug_selector(|| "keys:note".into())
            .role(Role::Status)
            .aria_label(text.clone())
            .min_h(px(ROW_HEIGHT))
            .px(px(16.))
            .gap(px(8.))
            .rounded(px(12.))
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .child(glyph(ic::INFO))
            .child(text)
            .into_any_element()
    }

    /// One provider: a card (always open) or a row (opens). The state it needs is made first, then the store
    /// is borrowed for drawing.
    fn provider(&mut self, id: &ProviderId, card: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let handle = self.toggle_handle(id, !card, cx);
        let shell_handle = self.shells.entry(id.clone()).or_insert_with(|| cx.focus_handle().tab_stop(false)).clone();
        let open = card || self.open.contains(id);
        if open {
            self.ensure_form(id, window, cx);
        }
        let store = self.store.clone();
        let s = store.read(cx);
        let Some(p) = s.provider(id) else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        let prominent = *id == ProviderId::OpenRouter;
        let slug = id.to_string();
        let now = now_ms();

        let sub: SharedString = if prominent {
            match p.models {
                Some(n) => format!("One key for {} from every provider it lists.", count(n, "model")).into(),
                None => "One key for every provider it lists.".into(),
            }
        } else if let Some((_, text)) = signin_line(p) {
            text.into()
        } else {
            match (&p.note, p.models) {
                (Some(n), _) => n.clone().into(),
                (None, Some(n)) => count(n, "model").into(),
                // Not the headquarters ("US"): that says nothing about keys or models. The variable a key is read from does.
                (None, None) => p.entry.as_ref().and_then(|e| e.key_env.first()).map(|v| format!("Key variable {v}")).unwrap_or_default().into(),
            }
        };
        let mark = provider_mark(&id.mark_key(), &p.name, px(if prominent { 36. } else { 28. }), cx);
        let chip = {
            let chip = Chip::new(reach_chip(p));
            match reach_color(p.reach, c) {
                Some(color) => chip.color(color),
                None => chip,
            }
        };
        let header_inner = line()
            .w_full()
            .min_h(px(ROW_HEIGHT))
            .px(px(14.))
            .py(px(8.))
            .gap(px(12.))
            .child(mark)
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(if prominent { t.metrics.text_lg } else { t.metrics.text_base })
                            .child(p.name.clone()),
                    )
                    .child(div().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(sub)),
            )
            // "No key" next to "Not configured" says the same twice.
            .when(count_text(p) != key_count(0), |h| h.child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child(count_text(p))))
            .child(chip);
        let label = format!("{}, {}, {}", p.name, reach_chip(p), count_text(p));
        let (accent, selected) = (c.focus, c.selected);
        let header: AnyElement = if card {
            div()
                .id(id_of(&["keys-card", &slug]))
                .debug_selector({
                    let slug = slug.clone();
                    move || format!("keys:row:{slug}")
                })
                .role(Role::Group)
                .aria_label(label)
                .track_focus(&handle)
                .child(header_inner)
                .into_any_element()
        } else {
            let provider = id.clone();
            let chevron = if open { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT };
            div()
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
                .border_1()
                .border_color(gpui::transparent_black())
                .hover(move |s| s.bg(selected.opacity(0.5)))
                .focus_visible(move |s| s.border_color(accent))
                .child(header_inner.child(div().flex_none().w(px(16.)).font_family(ic::FONT).text_size(px(14.)).text_color(c.text_muted).child(chevron)))
                .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| page.toggle(provider.clone(), window, cx)))
                .into_any_element()
        };

        let mut shell = stack()
            .id(id_of(&["keys-provider", &slug]))
            .debug_selector({
                let slug = slug.clone();
                move || format!("keys:provider:{slug}")
            })
            .w_full()
            .rounded(px(12.))
            .border_1()
            .border_color(if prominent { c.accent.opacity(0.5) } else { c.border })
            .bg(c.surface)
            .overflow_hidden()
            .track_focus(&shell_handle)
            .child(header);
        if open {
            shell = shell.child(self.body(p, id, prominent, now, cx));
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

    /// What an open provider holds, top to bottom: how it is reached, the credit, the keys found outside
    /// Malachite, the stored keys, the add-a-key form and the address field.
    fn body(&self, p: &ProviderState, id: &ProviderId, prominent: bool, now: Millis, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let slug = id.to_string();
        let mut body = stack().w_full().gap(px(10.)).px(px(14.)).pb(px(14.)).pt(px(10.)).border_t_1().border_color(c.border);
        let muted = |text: SharedString| div().min_w_0().text_size(t.metrics.text_sm).text_color(c.text_muted).child(text);

        if google_signin(p) {
            return self.signin_body(p, body, cx);
        }
        if !p.id.uses_api_keys() || p.entry.is_none() {
            let text = p.note.clone().unwrap_or_default();
            return body
                .child(muted(text.into()))
                .child(muted("This one signs in or runs on your machine. It has no API key; sign-in is managed under Providers.".into()));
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
        } else if let Some(note) = p.note.clone().filter(|n| !prominent && (signin_line(p).is_some() || n.chars().count() > HEADER_NOTE)) {
            // A short one is whole in the header already.
            body = body.child(muted(note.into()));
        }
        if prominent && let Some((ok, text)) = credit_line(p, now) {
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
            let (label, tip) = if command == GOOGLE_SIGNIN_COMMAND {
                ("Copy sign-in command", "Copies the command. Run it in a terminal; this page updates when the sign-in is there.")
            } else {
                ("Copy install command", "Copies the command. Run it in a terminal to install Google's ADK for these agents.")
            };
            let provider = p.id.clone();
            let what = if command == GOOGLE_SIGNIN_COMMAND { "signin" } else { "install" };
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
        let testable = signed_in && p.entry.as_ref().is_some_and(|e| !e.is_adk_backend());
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
