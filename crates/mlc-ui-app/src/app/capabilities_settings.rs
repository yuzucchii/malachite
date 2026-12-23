//! Settings → *Models* (cmd-7): what every model can do and who does it (docs/specs/capabilities.md §1, §6).
//!
//! * **Helpers**: the vision helper, the image maker and the audio helper (Automatic, which says what it picked; Off;
//!   or one of the models that see, make images or hear natively on their own route, cheapest first, searchable
//!   because OpenRouter alone lists hundreds) and PDF text (Extract text | Off). Each says in one sentence what it
//!   does and where the files go. The image maker is `helpers.image_maker` (docs/specs/autonomy.md §8.4): the page
//!   reads and writes it itself (the store keeps only the vision and audio helpers) and asks for the services again
//!   after a write, so "Automatic: …" names the model the daemon uses.
//! * **Web search**: which search provider agents without their own search use, or that a key is missing, with a
//!   button to the API keys page.
//! * **Every model**: the store's models, favorites first, with the picker's capability filters, a search and one
//!   compact badge per capability in fixed columns (the legend says what the three looks mean). Rows are virtualised.
//!
//! The page is its own entity ([`ModelsPage`]): it watches the store (`capability_revision`, `meta_revision`) and
//! re-renders alone. It asks for the settings when it opens (`AppStore::capability_settings`) and writes through
//! `set_vision_helper` / `set_audio_helper` / `set_file_text`. A refused write puts the control back and says why
//! in one line (`models:note`). An mlcd without `capabilities.v1` does not use helpers: the controls are off and
//! the page says to update it; the badges are then the store's estimate and say so.

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, Role, ScrollStrategy, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle, Window, div, px, relative,
    uniform_list,
};
use mlc_protocol::capability::{Capability, HelperChoice, HelperModel, ResolvedCapabilities};
use mlc_protocol::reasoning::ModelPrice;
use mlc_protocol::tuning::settings::IMAGE_MAKER;
use mlc_protocol::{ModelInfo, ProviderId, Request, Response};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, CapBadge, CapLegend, InputEvent, ListScrollbar, ScrollExt as _, TabItem, Tabs, TabsVariant, TextInput, Tooltip, UniformListScrollExt as _, cap_glyph, icons as ic};
use mlc_ui_nav::provider_label;
use mlc_ui_state::{AppStore, CapChip, CapFilter, CapabilitySettings, StoreEvent, matches_capability_word};
use mlc_ui_theme::ActiveTheme as _;

use super::super::MalachiteRoot;
use super::{Act, PAGE_VERTICAL, Page, ROW_INSET, SECTION_GAP, Settings, glyph, line, page_heading, stack, table};

/// A model row of the table.
const ROW: f32 = 46.;
/// Rows the table shows before it scrolls.
const TABLE_ROWS: usize = 9;
/// An entry of a helper's list.
const OPTION: f32 = 36.;
/// Entries a helper's list shows before it scrolls.
const LIST_ROWS: usize = 8;
/// Width of a helper's button.
const TRIGGER_W: f32 = 340.;
/// Space between two capability columns.
const BADGE_GAP: f32 = 4.;

/// One of the three helper models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Helper {
    Vision,
    Audio,
    /// `helpers.image_maker`: makes images for agents that can't (§8.4).
    Image,
}

impl Helper {
    /// In the order shown: the image maker sits next to the vision helper.
    const ALL: [Helper; 3] = [Helper::Vision, Helper::Image, Helper::Audio];

    fn index(self) -> usize {
        match self {
            Helper::Vision => 0,
            Helper::Audio => 1,
            Helper::Image => 2,
        }
    }

    /// For selectors: `models:vision`, `models:audio:off`.
    fn slug(self) -> &'static str {
        match self {
            Helper::Vision => "vision",
            Helper::Audio => "audio",
            Helper::Image => "image-maker",
        }
    }

    /// What a helper must do natively on its own route.
    fn capability(self) -> Capability {
        match self {
            Helper::Vision => Capability::ImageIn,
            Helper::Audio => Capability::AudioIn,
            Helper::Image => Capability::ImageOut,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Helper::Vision => "Vision helper",
            Helper::Audio => "Audio helper",
            Helper::Image => "Image maker",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Helper::Vision => ic::IMAGE,
            Helper::Audio => ic::EAR,
            Helper::Image => ic::PAINT_BRUSH,
        }
    }

    /// What it does, in one sentence, and where the files go.
    fn sentence(self) -> &'static str {
        match self {
            Helper::Vision => "Describes images in words for agents whose model cannot see them. The images are sent to this model's provider.",
            Helper::Audio => "Writes down what is said in audio for agents whose model cannot hear it. The audio is sent to this model's provider.",
            Helper::Image => "Makes the images agents ask for when their own model cannot. The prompt and any reference images are sent to this model's provider.",
        }
    }

    /// "see images" / "hear audio".
    fn can(self) -> &'static str {
        match self {
            Helper::Vision => "see images",
            Helper::Audio => "hear audio",
            Helper::Image => "make images",
        }
    }

    fn off_detail(self) -> &'static str {
        match self {
            Helper::Vision => "Agents that cannot see an image are told nobody can look at it",
            Helper::Audio => "Agents that cannot hear audio are told nobody can listen to it",
            Helper::Image => "Agents whose model cannot make images are told nobody can",
        }
    }

    /// The store's helpers (not the image maker, which the page keeps itself: [`ImageMaker`]).
    fn choice(self, s: &CapabilitySettings) -> &HelperChoice {
        match self {
            Helper::Vision => &s.vision,
            Helper::Audio | Helper::Image => &s.audio,
        }
    }

    fn choice_mut(self, s: &mut CapabilitySettings) -> &mut HelperChoice {
        match self {
            Helper::Vision => &mut s.vision,
            Helper::Audio | Helper::Image => &mut s.audio,
        }
    }

    /// What Automatic picked, as the store last heard it (vision and audio).
    fn auto_pick(self, s: &CapabilitySettings) -> Option<&HelperModel> {
        match self {
            Helper::Vision => s.auto_vision.as_ref(),
            Helper::Audio | Helper::Image => s.auto_audio.as_ref(),
        }
    }

    /// Automatic was just chosen and mlcd has not said yet what it picks (vision and audio).
    fn auto_pending(self, s: &CapabilitySettings) -> bool { s.auto_pick_pending(self == Helper::Vision) }

    /// The helper the daemon uses now (`HarnessServices`).
    fn in_use(self, h: &mlc_protocol::capability::HarnessServices) -> Option<&HelperModel> {
        match self {
            Helper::Vision => h.vision_helper.as_ref(),
            Helper::Audio => h.audio_helper.as_ref(),
            Helper::Image => h.image_maker.as_ref(),
        }
    }
}

/// The write slot of PDF text (the helpers use 0, 1 and 2).
const FILE_TEXT_SLOT: usize = 3;

/// `helpers.image_maker` as the page holds it (the store does not keep it).
#[derive(Clone, Debug, Default, PartialEq)]
struct ImageMaker {
    shown: HelperChoice,
    saved: HelperChoice,
    /// The daemon answered (`GetSetting`).
    known: bool,
    /// Automatic was just written and the services on hand still name the model used before.
    pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    /// The answer is on its way (the controls wait for it).
    Loading,
    Ready,
    /// The daemon did not answer: the defaults are shown, with a note.
    Failed,
}

/// One entry of a helper's list.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Auto,
    Off,
    Model { provider: ProviderId, id: String, name: SharedString, detail: SharedString },
}

impl Entry {
    fn choice(&self) -> HelperChoice {
        match self {
            Entry::Auto => HelperChoice::Auto,
            Entry::Off => HelperChoice::Off,
            Entry::Model { provider, id, .. } => HelperChoice::Model(HelperModel::new(provider.clone(), id.clone())),
        }
    }

    /// For selectors: `auto`, `off`, `<provider>/<model id>`.
    fn key(&self) -> String {
        match self {
            Entry::Auto => "auto".into(),
            Entry::Off => "off".into(),
            Entry::Model { provider, id, .. } => model_key(provider, id),
        }
    }

    fn is(&self, choice: &HelperChoice) -> bool {
        match (self, choice) {
            (Entry::Auto, HelperChoice::Auto) | (Entry::Off, HelperChoice::Off) => true,
            (Entry::Model { provider, id, .. }, HelperChoice::Model(m)) => *provider == m.provider && *id == m.model,
            _ => false,
        }
    }
}

/// `<provider>/<model id>`: how selectors name a model (`openai/gpt-5`, `custom:mock/echo`).
fn model_key(provider: &ProviderId, id: &str) -> String { format!("{provider}/{id}") }

/// The open Models page and its subscription (kept in the dialog's `Settings`).
pub(super) struct Models {
    page: Entity<ModelsPage>,
    _events: Subscription,
}

/// What the page asks of the dialog.
pub(super) enum ModelsEvent {
    /// Show Settings → API keys & search.
    OpenKeys,
}

/// Settings → Models.
pub(super) struct ModelsPage {
    store: Entity<AppStore>,
    load: Load,
    /// Counts loads, so an old answer is ignored.
    loads: u64,
    /// What the controls show.
    shown: CapabilitySettings,
    /// What the daemon holds (what a control goes back to when a write is refused).
    saved: CapabilitySettings,
    /// `helpers.image_maker`.
    image: ImageMaker,
    /// Writes per control (vision, audio, image maker, PDF text): only the latest write's refusal puts a control back.
    writes: [u64; 4],
    /// Writes not answered yet (the page does not follow the store meanwhile).
    in_flight: u32,
    /// One line under the helpers: why a value is shown unchanged.
    note: Option<SharedString>,
    /// The helper whose list is open.
    open: Option<Helper>,
    /// The highlighted entry of the open list.
    cursor: usize,
    triggers: [FocusHandle; 3],
    /// The open list's search.
    search: Entity<TextInput>,
    entries: Rc<Vec<Entry>>,
    entries_key: Option<(Helper, String, u64, u64)>,
    list_scroll: UniformListScrollHandle,
    /// The table's search and filters.
    query: Entity<TextInput>,
    filters: Vec<CapFilter>,
    /// Indexes into the store's models, in table order.
    rows: Rc<Vec<usize>>,
    rows_key: Option<(String, Vec<CapFilter>, u64, u64)>,
    table_scroll: UniformListScrollHandle,
    /// `(capability_revision, meta_revision)` last seen.
    seen: (u64, u64),
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelsEvent> for ModelsPage {}

impl MalachiteRoot {
    /// The Models page was opened (or switched to, or refreshed): make it, or ask the daemon again.
    pub(super) fn models_opened(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        if let Some(m) = &d.models {
            m.page.update(cx, |p, cx| p.reload(cx));
            return;
        }
        let store = self.store.clone();
        let page = cx.new(|cx| ModelsPage::new(store, w, cx));
        let events = cx.subscribe_in(&page, w, |root, _, ev: &ModelsEvent, w, cx| match ev {
            ModelsEvent::OpenKeys => root.settings_action(Act::Page(Page::Keys), w, cx),
        });
        if let Some(d) = self.settings.as_mut() {
            d.models = Some(Models { page, _events: events });
        }
    }

    pub(super) fn models_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        stack()
            .debug_selector(|| "settings-page:models".into())
            .flex_1()
            .min_h_0()
            .scroll_y("models-body")
            .px(px(inset))
            .py(px(PAGE_VERTICAL))
            .gap(px(SECTION_GAP))
            .child(page_heading("Models", "What each model does itself, and what Malachite does for the models that cannot.", cx))
            .children(d.models.as_ref().map(|m| m.page.clone()))
            .into_any_element()
    }
}

impl ModelsPage {
    fn new(store: Entity<AppStore>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            TextInput::single_line(cx).field("Search the helper's models").placeholder("Search models").bordered(false).clear_on_submit(false)
        });
        let query = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search the models")
                .placeholder("Search by name, provider or what it does")
                .bordered(false)
                .clear_on_submit(false)
        });
        let subscriptions = vec![
            cx.subscribe_in(&search, w, |p, _, ev: &InputEvent, w, cx| match ev {
                InputEvent::Changed => {
                    p.cursor = 0;
                    p.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                InputEvent::Submit(_) => p.choose_at(p.cursor, w, cx),
            }),
            cx.subscribe(&query, |p, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Changed) {
                    p.table_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            }),
            cx.observe(&store, |p, store, cx| p.store_changed(&store, cx)),
            cx.subscribe(&store, |p, _, ev: &StoreEvent, cx| {
                if matches!(ev, StoreEvent::SettingChanged(key) if key == IMAGE_MAKER) {
                    p.read_image_maker(cx);
                }
            }),
        ];
        let (seen, known) = {
            let s = store.read(cx);
            ((s.capability_revision(), s.meta_revision), s.known_capability_settings().cloned())
        };
        let mut page = Self {
            store,
            // What the store last heard is shown at once; the daemon is asked again below.
            load: if known.is_some() { Load::Ready } else { Load::Loading },
            loads: 0,
            shown: known.clone().unwrap_or_default(),
            saved: known.unwrap_or_default(),
            image: ImageMaker::default(),
            writes: [0; 4],
            in_flight: 0,
            note: None,
            open: None,
            cursor: 0,
            triggers: [cx.focus_handle().tab_stop(true), cx.focus_handle().tab_stop(true), cx.focus_handle().tab_stop(true)],
            search,
            entries: Rc::default(),
            entries_key: None,
            list_scroll: UniformListScrollHandle::new(),
            query,
            filters: Vec::new(),
            rows: Rc::default(),
            rows_key: None,
            table_scroll: UniformListScrollHandle::new(),
            seen,
            _subscriptions: subscriptions,
        };
        page.reload(cx);
        page
    }

    /// Ask the daemon for the helper settings (and what Automatic picked). The values shown stay until it answers.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loads += 1;
        let load = self.loads;
        self.note = None;
        let task = self.store.update(cx, |s, cx| s.capability_settings(cx));
        self.read_image_maker(cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |p, cx| {
                if p.loads != load {
                    return;
                }
                match result {
                    Ok(settings) => {
                        if p.in_flight == 0 {
                            p.shown = settings.clone();
                        }
                        p.saved = settings;
                        p.load = Load::Ready;
                    }
                    Err(e) => {
                        if p.load == Load::Loading {
                            p.load = Load::Failed;
                        }
                        // An older mlcd is already explained by the line above the helpers.
                        if !p.outdated(cx) {
                            let shown = if p.load == Load::Failed { "The defaults are shown." } else { "The last known values are shown." };
                            p.note = Some(format!("Could not read the helper settings. {} {shown}", sentence(&e)).into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The page keeps the image maker itself: it asks with the page, and when somebody wrote it.
    fn read_image_maker(&mut self, cx: &mut Context<Self>) {
        let call = self.store.read(cx).source().call(Request::GetSetting { key: IMAGE_MAKER.into() });
        let writes = self.writes[Helper::Image.index()];
        cx.spawn(async move |this, cx| {
            // An mlcd that does not know the key answers nothing (Automatic); an error leaves what is shown.
            let Ok(Response::Setting(v)) = call.await else { return };
            let _ = this.update(cx, |p, cx| {
                // Written here while it was read: that is newer.
                if p.writes[Helper::Image.index()] != writes {
                    return;
                }
                let choice = HelperChoice::from_setting(v.as_ref());
                if p.in_flight == 0 {
                    p.image.shown = choice.clone();
                }
                p.image.saved = choice;
                p.image.known = true;
                cx.notify();
            });
        })
        .detach();
    }

    /// The store moved: follow its helper settings (another window or `mlc helpers` may have changed them) unless
    /// a write of this page is still out, and redraw when models, favorites or capabilities changed.
    fn store_changed(&mut self, store: &Entity<AppStore>, cx: &mut Context<Self>) {
        let s = store.read(cx);
        let seen = (s.capability_revision(), s.meta_revision);
        if seen == self.seen {
            return;
        }
        if seen.0 != self.seen.0 {
            self.image.pending = false;
        }
        self.seen = seen;
        if self.in_flight == 0
            && self.load == Load::Ready
            && let Some(known) = s.known_capability_settings()
            && *known != self.saved
        {
            self.saved = known.clone();
            self.shown = known.clone();
        }
        cx.notify();
    }

    /// The daemon does not use helpers: an mlcd without `capabilities.v1`.
    fn outdated(&self, cx: &App) -> bool { self.store.read(cx).capabilities_estimated() }

    fn disabled(&self, cx: &App) -> bool { self.load == Load::Loading || self.outdated(cx) }

    // ── writes ──

    fn write_helper(&mut self, h: Helper, choice: HelperChoice, cx: &mut Context<Self>) {
        if *self.shown_choice(h) == choice {
            return;
        }
        if h == Helper::Image {
            return self.write_image_maker(choice, cx);
        }
        *h.choice_mut(&mut self.shown) = choice.clone();
        let task = self.store.update(cx, |s, cx| match h {
            Helper::Vision => s.set_vision_helper(choice.clone(), cx),
            Helper::Audio | Helper::Image => s.set_audio_helper(choice.clone(), cx),
        });
        let what = match h {
            Helper::Vision => "The vision helper was not changed.",
            Helper::Audio | Helper::Image => "The audio helper was not changed.",
        };
        self.track(h.index(), task, what, cx, move |p, ok| {
            if ok {
                *h.choice_mut(&mut p.saved) = choice;
            } else {
                *h.choice_mut(&mut p.shown) = h.choice(&p.saved).clone();
            }
        });
    }

    /// Write `helpers.image_maker` (quietly: a refusal is the page's note), then ask for the services again so
    /// "Automatic: …" and the warnings follow what the daemon uses.
    fn write_image_maker(&mut self, choice: HelperChoice, cx: &mut Context<Self>) {
        self.image.shown = choice.clone();
        let value = serde_json::to_value(&choice).unwrap_or(serde_json::Value::Null);
        let call = self.store.read(cx).source().call(Request::SetSetting { key: IMAGE_MAKER.into(), value });
        let store = self.store.clone();
        let task = cx.spawn(async move |_, cx| {
            let result = call.await.map(|_| ());
            if result.is_ok() {
                store.update(cx, |s, cx| s.refresh_harness_services(cx));
            }
            result
        });
        self.track(Helper::Image.index(), task, "The image maker was not changed.", cx, move |p, ok| {
            if ok {
                p.image.pending = choice.is_auto();
                p.image.saved = choice;
                p.image.known = true;
            } else {
                p.image.shown = p.image.saved.clone();
            }
        });
    }

    // ── what a helper shows (the image maker is kept by the page, the others by the store) ──

    fn shown_choice(&self, h: Helper) -> &HelperChoice { if h == Helper::Image { &self.image.shown } else { h.choice(&self.shown) } }

    /// The choice the daemon holds as last heard (`None`: not known yet).
    fn known_choice(&self, h: Helper, cx: &App) -> Option<HelperChoice> {
        if h == Helper::Image {
            return self.image.known.then(|| self.image.saved.clone());
        }
        self.store.read(cx).known_capability_settings().map(|k| h.choice(k).clone())
    }

    /// What Automatic picked while the known choice is Automatic.
    fn auto_pick_of(&self, h: Helper, cx: &App) -> Option<HelperModel> {
        let s = self.store.read(cx);
        if h == Helper::Image {
            if !self.image.known || !self.image.saved.is_auto() || self.image.pending || !self.services_known(cx) {
                return None;
            }
            return s.harness_services().and_then(|sv| sv.image_maker.clone());
        }
        s.known_capability_settings().filter(|k| h.choice(k).is_auto()).and_then(|k| h.auto_pick(k)).cloned()
    }

    /// Automatic was just chosen and mlcd has not said yet what it picks.
    fn auto_pending_of(&self, h: Helper, cx: &App) -> bool {
        if h == Helper::Image {
            return self.image.pending;
        }
        self.store.read(cx).known_capability_settings().is_some_and(|k| h.auto_pending(k))
    }

    fn write_file_text(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.shown.file_text == on {
            return;
        }
        self.shown.file_text = on;
        let task = self.store.update(cx, |s, cx| s.set_file_text(on, cx));
        self.track(FILE_TEXT_SLOT, task, "PDF text was not changed.", cx, move |p, ok| {
            if ok {
                p.saved.file_text = on;
            } else {
                p.shown.file_text = p.saved.file_text;
            }
        });
    }

    /// Wait for a write; `apply(page, saved)` keeps the value or puts the control back. Only the latest write of a
    /// control puts it back and says why (an older refusal is followed by a newer write).
    fn track(&mut self, slot: usize, task: Task<Result<(), String>>, what: &'static str, cx: &mut Context<Self>, apply: impl FnOnce(&mut Self, bool) + 'static) {
        self.note = None;
        self.writes[slot] += 1;
        let mine = self.writes[slot];
        self.in_flight += 1;
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |p, cx| {
                p.in_flight = p.in_flight.saturating_sub(1);
                match result {
                    Ok(()) => apply(p, true),
                    Err(e) if p.writes[slot] == mine => {
                        apply(p, false);
                        p.note = Some(format!("{what} {} It is shown as it was.", sentence(&e)).into());
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ── the helper lists ──

    fn toggle_list(&mut self, h: Helper, w: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(h) {
            return self.close_list(w, cx);
        }
        if self.disabled(cx) {
            return;
        }
        self.open = Some(h);
        self.search.update(cx, |i, cx| i.clear(cx));
        self.entries_key = None;
        self.refresh_entries(cx);
        let current = self.shown_choice(h).clone();
        self.cursor = self.entries.iter().position(|e| e.is(&current)).unwrap_or(0);
        self.list_scroll.scroll_to_item(self.cursor, ScrollStrategy::Center);
        let focus = self.search.read(cx).focus_handle(cx);
        w.focus(&focus, cx);
        cx.notify();
    }

    fn close_list(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(h) = self.open.take() {
            w.focus(&self.triggers[h.index()], cx);
        }
        cx.notify();
    }

    fn choose_at(&mut self, ix: usize, w: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.open else { return };
        self.refresh_entries(cx);
        let Some(entry) = self.entries.get(ix).cloned() else { return };
        self.close_list(w, cx);
        self.write_helper(h, entry.choice(), cx);
    }

    /// Arrows, page keys and Escape in the open list (Enter comes from the search field).
    fn list_keys(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.modified() {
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
                return self.close_list(w, cx);
            }
            _ => return,
        }
        self.list_scroll.scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    /// Rebuild the open list when the search, the models or the capabilities changed.
    fn refresh_entries(&mut self, cx: &mut Context<Self>) {
        let Some(h) = self.open else { return };
        let query = self.search.read(cx).text().trim().to_lowercase();
        let s = self.store.read(cx);
        let key = (h, query, s.capability_revision(), s.meta_revision);
        if self.entries_key.as_ref() == Some(&key) {
            return;
        }
        let terms: Vec<&str> = key.1.split_whitespace().collect();
        let mut entries = Vec::new();
        if terms.is_empty() {
            entries.extend([Entry::Auto, Entry::Off]);
        }
        for m in helper_models(&s.models, h.capability(), |m| s.resolve_local(m)) {
            if !terms.iter().all(|t| matches_model(m, t)) {
                continue;
            }
            let mut detail = provider_label(&m.provider);
            if let Some(price) = m.caps.price.as_ref().and_then(price_text) {
                detail = format!("{detail} · {price}");
            }
            entries.push(Entry::Model { provider: m.provider.clone(), id: m.id.clone(), name: m.display_name.clone().into(), detail: detail.into() });
        }
        self.cursor = self.cursor.min(entries.len().saturating_sub(1));
        self.entries = Rc::new(entries);
        self.entries_key = Some(key);
    }

    // ── the table ──

    fn toggle_filter(&mut self, f: CapFilter, cx: &mut Context<Self>) {
        if let Some(i) = self.filters.iter().position(|x| *x == f) {
            self.filters.remove(i);
        } else {
            self.filters.push(f);
            self.filters.sort();
        }
        self.table_scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn clear_filters(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.filters.clear();
        self.query.update(cx, |i, cx| i.clear(cx));
        let focus = self.query.read(cx).focus_handle(cx);
        w.focus(&focus, cx);
        cx.notify();
    }

    fn refresh_rows(&mut self, cx: &mut Context<Self>) {
        let query = self.query.read(cx).text().trim().to_lowercase();
        let s = self.store.read(cx);
        let key = (query, self.filters.clone(), s.capability_revision(), s.meta_revision);
        if self.rows_key.as_ref() == Some(&key) {
            return;
        }
        let terms: Vec<&str> = key.0.split_whitespace().collect();
        self.rows = Rc::new(table_rows(&s.models, &s.prefs.favorite_models, &self.filters, &terms, |m| s.resolve_local(m)));
        self.rows_key = Some(key);
    }

    fn toggle_favorite(&mut self, id: String, cx: &mut Context<Self>) { self.store.update(cx, |s, cx| s.toggle_favorite_model(&id, cx)); }
}

impl Render for ModelsPage {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_entries(cx);
        self.refresh_rows(cx);
        let t = cx.theme();
        let note = self.note.clone().map(|text| {
            line()
                .id("models-note")
                .debug_selector(|| "models:note".into())
                .role(Role::Alert)
                .aria_label(text.clone())
                .gap(px(8.))
                .text_size(t.metrics.text_sm)
                .text_color(t.colors.warning)
                .child(glyph(ic::WARNING))
                .child(div().flex_1().min_w_0().child(text))
        });
        stack()
            .w_full()
            .flex_none()
            .gap(px(SECTION_GAP))
            .child(section("Helpers", self.helpers_card(w, cx), cx).children(note))
            .child(section("Web search", self.web_card(cx), cx))
            .child(section("Every model", self.table_card(w, cx), cx))
    }
}

// ── rendering ──

impl ModelsPage {
    fn helpers_card(&self, w: &Window, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let mut card = table(c);
        let outdated = self.outdated(cx);
        if outdated {
            card = card.child(
                line()
                    .id("models-outdated")
                    .debug_selector(|| "models:outdated".into())
                    .role(Role::Status)
                    .gap(px(8.))
                    .px(px(ROW_INSET))
                    .py(px(12.))
                    .border_b_1()
                    .border_color(c.border)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.warning)
                    .child(glyph(ic::INFO))
                    .child(div().flex_1().min_w_0().child("This mlcd does not use helpers yet. Update mlcd to choose them.")),
            );
        }
        for (i, h) in Helper::ALL.into_iter().enumerate() {
            card = card.child(self.helper_row(h, i > 0, cx));
            if self.open == Some(h) {
                card = card.child(self.helper_list(h, w, cx));
            }
        }
        card.child(self.file_text_row(cx))
    }

    /// What a helper's button says.
    fn choice_label(&self, h: Helper, cx: &App) -> String {
        let s = self.store.read(cx);
        match self.shown_choice(h) {
            HelperChoice::Auto => {
                let known_auto = self.known_choice(h, cx).is_some_and(|k| k.is_auto());
                match self.auto_pick_of(h, cx) {
                    Some(m) => format!("Automatic: {}", m.name()),
                    // Plain "Automatic" until mlcd says what it picks (not the model chosen before, nor "none").
                    None if self.services_known(cx) && known_auto && !self.auto_pending_of(h, cx) => "Automatic: no model can do it now".into(),
                    None => "Automatic".into(),
                }
            }
            HelperChoice::Off => "Off".into(),
            HelperChoice::Model(m) => helper_name(&s.models, m),
        }
    }

    /// The daemon said what it provides (not the store's estimate).
    fn services_known(&self, cx: &App) -> bool {
        let s = self.store.read(cx);
        s.harness_services().is_some() && !s.capabilities_estimated()
    }

    /// A line under a helper when what is chosen does not work now.
    fn helper_warning(&self, h: Helper, cx: &App) -> Option<String> {
        if self.load != Load::Ready || self.in_flight > 0 || !self.services_known(cx) {
            return None;
        }
        let s = self.store.read(cx);
        let known = self.known_choice(h, cx)?;
        let choice = self.shown_choice(h);
        if *choice != known {
            return None;
        }
        let services = s.harness_services()?;
        match choice {
            HelperChoice::Auto if self.auto_pick_of(h, cx).is_none() && !self.auto_pending_of(h, cx) => {
                Some(format!("No model you can use now can {} itself. Add a key for one under API keys & search, or choose Off.", h.can()))
            }
            HelperChoice::Model(m) if h.in_use(services).is_none() => {
                Some(format!("{} cannot be used now: sign in or add a key for {}.", helper_name(&s.models, m), provider_label(&m.provider)))
            }
            _ => None,
        }
    }

    fn helper_row(&self, h: Helper, border: bool, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let disabled = self.disabled(cx);
        let open = self.open == Some(h);
        let label = if self.load == Load::Loading { "Loading…".to_string() } else { self.choice_label(h, cx) };
        let slug = h.slug();
        let hover_border = c.text_muted;
        let accent = c.accent;
        let trigger = div()
            .id(("models-helper", h.index()))
            .debug_selector(move || format!("models:{slug}"))
            .role(Role::ComboBox)
            .aria_label(h.title())
            .aria_value(label.clone())
            .aria_expanded(open)
            .aria_disabled(disabled)
            .track_focus(&self.triggers[h.index()])
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .w(px(TRIGGER_W))
            .max_w(relative(0.5))
            .h(px(34.))
            .px(px(11.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if open { c.accent } else { c.border })
            .bg(c.hover)
            .focus_visible(move |s| s.border_color(accent))
            .when(disabled, |d| d.opacity(0.55).cursor_not_allowed())
            .when(!disabled, |d| {
                d.cursor_pointer()
                    .when(!open, |d| d.hover(move |s| s.border_color(hover_border)))
                    .on_click(cx.listener(move |p, _, w, cx| {
                        cx.stop_propagation();
                        p.toggle_list(h, w, cx)
                    }))
                    .on_key_down(cx.listener(move |p, ev: &KeyDownEvent, w, cx| {
                        if ev.keystroke.key == "down" && !ev.keystroke.modifiers.modified() && p.open != Some(h) {
                            cx.stop_propagation();
                            p.toggle_list(h, w, cx);
                        }
                    }))
            })
            .tooltip(Tooltip::text(label.clone()))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(glyph(if open { ic::CARET_UP } else { ic::CHEVRON_DOWN }).text_size(px(14.)).text_color(c.text_muted));
        let warning = self.helper_warning(h, cx).map(|text| {
            line()
                .id(("models-helper-warning", h.index()))
                .debug_selector(move || format!("models:{slug}:warning"))
                .role(Role::Status)
                .aria_label(text.clone())
                .gap(px(6.))
                .text_size(t.metrics.text_sm)
                .text_color(c.warning)
                .child(glyph(ic::WARNING).text_size(px(14.)))
                .child(div().flex_1().min_w_0().child(text))
        });
        line()
            .min_h(px(72.))
            .gap(px(16.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .when(border, |r| r.border_t_1().border_color(c.border))
            .child(glyph(h.icon()).text_size(px(20.)).text_color(c.text_muted))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child(h.title()))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(h.sentence()))
                    .children(warning),
            )
            .child(trigger)
    }

    fn helper_list(&self, h: Helper, w: &Window, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let slug = h.slug();
        let count = self.entries.len();
        let models = self.entries.iter().filter(|e| matches!(e, Entry::Model { .. })).count();
        let search = mlc_ui_kit::panel::search(&self.search, w, cx);
        let list = if count == 0 {
            div()
                .id(("models-options-empty", h.index()))
                .debug_selector(move || format!("models:{slug}:empty"))
                .px(px(10.))
                .py(px(12.))
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child(format!("No model that can {} matches this search.", h.can()))
                .into_any_element()
        } else {
            uniform_list(
                ("models-options", h.index()),
                count,
                cx.processor(move |p, range: std::ops::Range<usize>, _, cx| range.filter_map(|ix| p.option_row(h, ix, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.list_scroll)
            .with_decoration(ListScrollbar::new(cx.entity_id(), &self.list_scroll))
            .h(px(OPTION * count.min(LIST_ROWS) as f32))
            .w_full()
            .into_any_element()
        };
        stack()
            .id(("models-list", h.index()))
            .debug_selector(move || format!("models:{slug}:list"))
            .role(Role::ListBox)
            .aria_label(format!("{}: {models} models can {}", h.title(), h.can()))
            .capture_key_down(cx.listener(Self::list_keys))
            .mx(px(ROW_INSET))
            .mb(px(12.))
            .p(px(4.))
            .gap(px(4.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface)
            .child(search)
            .child(list)
    }

    fn option_row(&self, h: Helper, ix: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let entry = self.entries.get(ix)?;
        let t = cx.theme();
        let c = &t.colors;
        let selected = entry.is(self.shown_choice(h));
        let (label, detail): (SharedString, Option<SharedString>) = match entry {
            Entry::Auto => {
                let pick = self.auto_pick_of(h, cx).map(|m| m.name().to_string());
                ("Automatic".into(), Some(pick.unwrap_or_else(|| format!("The cheapest model you can use that can {}", h.can())).into()))
            }
            Entry::Off => ("Off".into(), Some(h.off_detail().into())),
            Entry::Model { name, detail, .. } => (name.clone(), Some(detail.clone())),
        };
        let selector = format!("models:{}:{}", h.slug(), entry.key());
        let hover = c.hover;
        Some(
            div()
                .id(("models-option", ix))
                .debug_selector(move || selector)
                .role(Role::ListBoxOption)
                .aria_label(label.clone())
                .aria_selected(selected)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(self.entries.len())
                .when_some(detail.clone(), |d, detail| d.aria_description(detail))
                .flex()
                .flex_none()
                .w_full()
                .items_center()
                .gap(px(8.))
                .h(px(OPTION))
                .px(px(8.))
                .rounded(t.metrics.radius_sm + px(2.))
                .cursor_pointer()
                .when(self.cursor == ix, |d| d.bg(c.accent_subtle))
                .hover(move |s| s.bg(hover))
                .child(div().flex_none().w(px(16.)).child(glyph(if selected { ic::CHECK } else { "" }).text_size(px(15.)).text_color(c.accent)))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when_some(detail, |d, detail| {
                    d.child(div().flex_shrink(1.).min_w_0().max_w(relative(0.55)).truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(detail))
                })
                .on_click(cx.listener(move |p, _, w, cx| {
                    cx.stop_propagation();
                    p.choose_at(ix, w, cx)
                }))
                .into_any_element(),
        )
    }

    fn file_text_row(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let disabled = self.disabled(cx);
        let on = self.shown.file_text;
        let tabs = Tabs::new("models-file-text")
            .label("PDF text")
            .variant(TabsVariant::Segmented)
            .full_width()
            .item(TabItem::new("Extract text"))
            .item(TabItem::new("Off"))
            .selected(if on { 0 } else { 1 })
            .when(!disabled, |tabs| tabs.on_select(cx.listener(|p, ix: &usize, _, cx| p.write_file_text(*ix == 0, cx))));
        line()
            .min_h(px(72.))
            .gap(px(16.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(c.border)
            .child(glyph(ic::FILE).text_size(px(20.)).text_color(c.text_muted))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child("PDF text"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(if on {
                        "Turns PDFs and office documents into text on this Mac for agents whose model cannot read them. Nothing is uploaded for it."
                    } else {
                        "Off: agents whose model cannot read PDFs are told nobody can. Nothing is uploaded for it."
                    })),
            )
            .child(
                div()
                    .id("models-file-text-control")
                    .debug_selector(|| "models:file-text".into())
                    .flex_none()
                    .w(px(TRIGGER_W))
                    .max_w(relative(0.5))
                    .when(disabled, |d| d.opacity(0.55))
                    .child(tabs),
            )
    }

    fn web_card(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let services = s.harness_services();
        let estimated = s.capabilities_estimated();
        let (icon, tone, text, button) = match services.map(|h| h.web_search.as_deref().map(str::trim).filter(|n| !n.is_empty())) {
            None => (ic::WEB, c.text_muted, "Checking which web search agents use…".to_string(), "API keys"),
            Some(Some(name)) => (ic::WEB, c.text, format!("Agents without their own web search use {name}."), "API keys"),
            Some(None) => (ic::WARNING, c.warning, "No search key: add a Brave Search or Firecrawl key.".to_string(), "Add a key"),
        };
        let mut detail = match services {
            Some(h) if h.web_fetch => "Reading web pages needs no key. Models that search the web themselves keep doing it.".to_string(),
            Some(_) => "Reading web pages is off. Models that search the web themselves keep doing it.".to_string(),
            None => String::new(),
        };
        if estimated && services.is_some() {
            detail.push_str(" Estimated: this mlcd does not say what it provides.");
        }
        let card = line()
            .id("models-web")
            .debug_selector(|| "models:web".into())
            .role(Role::Status)
            .aria_label(text.clone())
            .min_h(px(64.))
            .gap(px(16.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .child(glyph(icon).text_size(px(20.)).text_color(if tone == c.text { c.text_muted } else { tone }))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).text_color(tone).child(text))
                    .when(!detail.is_empty(), |d| d.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(detail))),
            )
            .child(
                div().flex_none().debug_selector(|| "models:open-keys".into()).child(
                    Button::new("models-open-keys", button)
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .icon(ic::KEY)
                        .tooltip("Open API keys & search")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ModelsEvent::OpenKeys))),
                ),
            );
        table(c).child(card)
    }

    fn table_card(&self, w: &Window, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let total = s.models.len();
        let shown = self.rows.len();
        let searching = !self.filters.is_empty() || !self.query.read(cx).text().trim().is_empty();
        let count = if searching { format!("{shown} of {total} models") } else if total == 1 { "1 model".into() } else { format!("{total} models") };
        let chip_h = t.metrics.text_xs + px(10.);

        let chips = CapFilter::ALL.into_iter().enumerate().map(|(i, f)| {
            let on = self.filters.contains(&f);
            let slug = f.slug();
            let hover = c.hover;
            let accent = c.accent;
            div()
                .id(("models-filter", i))
                .debug_selector(move || format!("models:filter:{slug}"))
                .role(Role::CheckBox)
                .aria_label(f.label())
                .aria_toggled(on.into())
                .aria_description(f.hint())
                .focusable()
                .tab_stop(true)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.))
                .h(chip_h + px(4.))
                .px(px(9.))
                .rounded(t.metrics.radius_sm)
                .border_1()
                .border_color(if on { c.accent } else { c.border })
                .bg(if on { c.accent_subtle } else { c.elevated })
                .text_color(if on { c.text } else { c.text_muted })
                .text_size(t.metrics.text_xs)
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .focus_visible(move |s| s.border_color(accent))
                .when_some(f.capability(), |d, cap| d.child(glyph(cap_glyph(cap.slug())).text_size(px(13.))))
                .child(f.label())
                .tooltip(Tooltip::text(f.hint()))
                .on_click(cx.listener(move |p, _, _, cx| {
                    cx.stop_propagation();
                    p.toggle_filter(f, cx)
                }))
        });
        let toolbar = stack()
            .gap(px(10.))
            .px(px(ROW_INSET))
            .py(px(12.))
            .child(
                line()
                    .gap(px(12.))
                    .child(div().flex_1().min_w_0().debug_selector(|| "models:search".into()).child(mlc_ui_kit::panel::search(&self.query, w, cx)))
                    .child(
                        div()
                            .id("models-count")
                            .debug_selector(|| "models:count".into())
                            .role(Role::Status)
                            .aria_label(count.clone())
                            .flex_none()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .child(count),
                    ),
            )
            .child(line().flex_wrap().gap(px(6.)).children(chips).when(searching, |l| {
                l.child(div().flex_none().debug_selector(|| "models:clear".into()).child(
                    Button::new("models-clear", "Clear")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .icon(ic::CLOSE)
                        .tooltip("Show every model")
                        .on_click(cx.listener(|p, _, w, cx| p.clear_filters(w, cx))),
                ))
            }));

        let header = line()
            .h(px(30.))
            .px(px(ROW_INSET))
            .gap(px(12.))
            .border_t_1()
            .border_b_1()
            .border_color(c.border)
            .bg(c.code_bg)
            .text_size(t.metrics.text_xs)
            .font_weight(FontWeight::MEDIUM)
            .text_color(c.text_muted)
            .child(div().flex_none().w(px(24.)))
            .child(div().flex_1().min_w_0().child("Model"))
            .child(line().flex_none().gap(px(BADGE_GAP)).children(Capability::ALL.into_iter().enumerate().map(|(i, cap)| {
                div()
                    .id(("models-column", i))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .w(chip_h)
                    .child(glyph(cap_glyph(cap.slug())).text_size(px(13.)))
                    .tooltip(Tooltip::text(cap.label()))
            })));

        let body = if shown == 0 {
            stack()
                .id("models-empty")
                .debug_selector(|| "models:empty".into())
                .items_center()
                .gap(px(6.))
                .py(px(24.))
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child(if total == 0 { "No models yet: sign in or add a key for a provider." } else { "No model matches this search and these filters." })
                .into_any_element()
        } else {
            uniform_list("models-table", shown, cx.processor(|p, range: std::ops::Range<usize>, _, cx| range.filter_map(|ix| p.model_row(ix, cx)).collect::<Vec<_>>()))
                .guard_scroll(&self.table_scroll)
                .with_decoration(ListScrollbar::new(cx.entity_id(), &self.table_scroll))
                .h(px(ROW * shown.min(TABLE_ROWS) as f32))
                .w_full()
                .into_any_element()
        };
        let legend = line()
            .flex_wrap()
            .gap(px(12.))
            .px(px(ROW_INSET))
            .py(px(10.))
            .border_t_1()
            .border_color(c.border)
            .child(CapLegend::new())
            .when(s.capabilities_estimated(), |l| {
                l.child(
                    div()
                        .debug_selector(|| "models:estimated".into())
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_muted)
                        .child("Estimated: this mlcd does not say what it provides, so the badges are worked out here."),
                )
            });
        table(c)
            .id("models-table-card")
            .role(Role::Table)
            .aria_label(format!("Models and what they can do: {count}", count = self.rows.len()))
            .child(toolbar)
            .child(header)
            .child(body)
            .child(legend)
    }

    fn model_row(&self, ix: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let s = self.store.read(cx);
        let m = s.models.get(*self.rows.get(ix)?)?;
        let t = cx.theme();
        let c = &t.colors;
        let chips = s.chips_for(m);
        let favorite = s.prefs.favorite_models.contains(&m.id);
        let key = model_key(&m.provider, &m.id);
        let mut sub = format!("{} · {}", provider_label(&m.provider), m.id);
        if let Some(price) = m.caps.price.as_ref().and_then(price_text) {
            sub = format!("{sub} · {price}");
        }
        let chip_h = t.metrics.text_xs + px(10.);
        let badges = Capability::ALL.into_iter().map(|cap| match chips.iter().find(|ch| ch.cap == cap) {
            Some(chip) => badge(chip).into_any_element(),
            None => div().flex_none().w(chip_h).into_any_element(),
        });
        let id = m.id.clone();
        let name = m.display_name.clone();
        let star_key = key.clone();
        let star = div()
            .id(("models-favorite", ix))
            .debug_selector(move || format!("models:favorite:{star_key}"))
            .role(Role::CheckBox)
            .aria_label(format!("Favorite: {name}"))
            .aria_toggled(favorite.into())
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(24.))
            .h(px(24.))
            .rounded(t.metrics.radius_sm)
            .cursor_pointer()
            .hover(|s| s.opacity(0.8))
            .child(glyph(ic::STAR).text_size(px(15.)).text_color(if favorite { c.warning } else { c.text_faint }))
            .tooltip(Tooltip::text(if favorite { "Remove from favorites" } else { "Add to favorites" }))
            .on_click(cx.listener(move |p, _, _, cx| {
                cx.stop_propagation();
                p.toggle_favorite(id.clone(), cx)
            }));
        Some(
            line()
                .id(("models-row", ix))
                .debug_selector(move || format!("models:row:{key}"))
                .role(Role::Row)
                .aria_label(format!("{}: {}", m.display_name, mlc_ui_state::summary(&s.resolve_local(m))))
                .w_full()
                .h(px(ROW))
                .px(px(ROW_INSET))
                .gap(px(12.))
                .when(ix > 0, |r| r.border_t_1().border_color(c.border))
                .child(star)
                .child(
                    stack()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(m.display_name.clone()))
                        .child(div().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(sub)),
                )
                .child(line().flex_none().gap(px(BADGE_GAP)).children(badges))
                .into_any_element(),
        )
    }
}

/// A compact badge for one capability of a model.
fn badge(chip: &CapChip) -> CapBadge {
    let state = match chip.state {
        mlc_ui_state::CapState::Native => mlc_ui_kit::CapState::Native,
        mlc_ui_state::CapState::Provided => mlc_ui_kit::CapState::Provided,
        mlc_ui_state::CapState::Unavailable => mlc_ui_kit::CapState::Unavailable,
    };
    let mut b = CapBadge::new(chip.slug, state).compact(true).label(chip.label);
    if let Some(tool) = &chip.tool {
        b = b.tool(tool.clone());
    }
    if let Some(note) = &chip.note {
        b = b.note(note.clone());
    }
    b
}

fn section(title: &'static str, content: impl IntoElement, cx: &App) -> Div {
    let t = cx.theme();
    stack()
        .flex_none()
        .gap(px(8.))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
        .child(content)
}

// ── pure parts ──

/// "Update mlcd to choose helpers" → "Update mlcd to choose helpers.": capitalised, ending with a stop.
fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return "Something went wrong.".into(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// A price per million tokens: `$3`, `$0.15`, `$0.075`.
fn usd(v: f64) -> String {
    if !v.is_finite() || v < 0. {
        return "?".into();
    }
    let text = if v < 0.1 {
        format!("{v:.3}")
    } else if v < 10. {
        format!("{v:.2}")
    } else {
        format!("{v:.0}")
    };
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text };
    format!("${text}")
}

/// "Free", or "$0.30 / $2.50 per M" (input / output per million tokens); `None` when a price is unknown.
fn price_text(p: &ModelPrice) -> Option<String> {
    if p.is_free() {
        return Some("Free".into());
    }
    Some(format!("{} / {} per M", usd(p.input?), usd(p.output?)))
}

/// Sort key for "cheapest first": input price, then output price; a model without a price goes last.
fn cost(m: &ModelInfo) -> (f64, f64) {
    let known = |v: Option<f64>| v.filter(|v| v.is_finite() && *v >= 0.).unwrap_or(f64::INFINITY);
    let p = m.caps.price.as_ref();
    (known(p.and_then(|p| p.input)), known(p.and_then(|p| p.output)))
}

/// The models that can be a helper for `cap`: the capability is native on their own route and they answer in text.
/// Cheapest first (input, then output price), then by name; each model once.
fn helper_models(models: &[ModelInfo], cap: Capability, resolve: impl Fn(&ModelInfo) -> ResolvedCapabilities) -> Vec<&ModelInfo> {
    let mut seen = std::collections::HashSet::new();
    let mut list: Vec<&ModelInfo> = models
        .iter()
        .filter(|m| cap == Capability::ImageOut || m.caps.output_modalities.is_empty() || m.caps.output_modalities.iter().any(|o| o == "text"))
        .filter(|m| resolve(m).is_native(cap))
        .filter(|m| seen.insert((m.provider.clone(), m.id.clone())))
        .collect();
    list.sort_by(|a, b| {
        let (ca, cb) = (cost(a), cost(b));
        ca.0.total_cmp(&cb.0).then(ca.1.total_cmp(&cb.1)).then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
    });
    list
}

/// One lowercase search term found in the model's name, id or provider.
fn matches_model(m: &ModelInfo, term: &str) -> bool {
    m.display_name.to_lowercase().contains(term) || m.id.to_lowercase().contains(term) || provider_label(&m.provider).to_lowercase().contains(term)
}

/// The table: indexes into `models`, favorites first (in the order they were starred), then the others in the
/// store's order. A model shows when it matches every filter and every search term (its name, id, provider, or a
/// capability word such as "vision" or "pdf" for what it does itself).
fn table_rows(models: &[ModelInfo], favorites: &[String], filters: &[CapFilter], terms: &[&str], resolve: impl Fn(&ModelInfo) -> ResolvedCapabilities) -> Vec<usize> {
    let keep: Vec<usize> = models
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            if filters.is_empty() && terms.is_empty() {
                return true;
            }
            let r = resolve(m);
            CapFilter::matches_all(filters, m, &r) && terms.iter().all(|t| matches_model(m, t) || matches_capability_word(&r, t))
        })
        .map(|(i, _)| i)
        .collect();
    let rank = |i: &usize| favorites.iter().position(|f| *f == models[*i].id).unwrap_or(usize::MAX);
    let mut rows = keep;
    rows.sort_by_key(|i| (rank(i), *i));
    rows
}

/// How a chosen helper is named: "GPT-5 (OpenAI)", "Claude Sonnet (Claude Code)", or the setting's own label / id
/// when the model is not listed now.
fn helper_name(models: &[ModelInfo], m: &HelperModel) -> String {
    match models.iter().find(|x| x.provider == m.provider && x.id == m.model) {
        Some(x) if x.display_name.trim_end().ends_with(')') => x.display_name.clone(),
        Some(x) => format!("{} ({})", x.display_name, provider_label(&x.provider)),
        None if !m.label.trim().is_empty() => m.label.clone(),
        None => format!("{} ({})", m.model, provider_label(&m.provider)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::capability::{HarnessServices, resolve};
    use mlc_protocol::reasoning::ModelCaps;

    fn model(provider: ProviderId, id: &str, input: &[&str], price: Option<(f64, f64)>) -> ModelInfo {
        ModelInfo {
            provider,
            id: id.into(),
            display_name: id.to_uppercase(),
            context_window: 0,
            supports_reasoning: false,
            caps: ModelCaps {
                tools: Some(true),
                input_modalities: input.iter().map(|s| s.to_string()).collect(),
                output_modalities: vec!["text".into()],
                price: price.map(|(i, o)| ModelPrice { input: Some(i), output: Some(o), cache_read: None }),
                ..ModelCaps::default()
            },
        }
    }

    fn local(m: &ModelInfo) -> ResolvedCapabilities { resolve(&m.provider, &m.caps, &HarnessServices::default()) }

    #[test]
    fn helpers_are_the_models_that_see_or_hear_themselves_cheapest_first() {
        let or = || ProviderId::OpenRouter;
        let mut image_maker = model(or(), "paints", &["text", "image"], Some((0.01, 0.01)));
        image_maker.caps.output_modalities = vec!["image".into()];
        let models = vec![
            model(or(), "pricey", &["text", "image"], Some((5., 15.))),
            model(or(), "text-only", &["text"], Some((0., 0.))),
            model(or(), "unpriced", &["text", "image", "audio"], None),
            model(or(), "cheap", &["text", "image", "audio"], Some((0.1, 0.4))),
            model(or(), "cheap-out", &["text", "image"], Some((0.1, 0.2))),
            image_maker,
        ];
        let ids = |cap| helper_models(&models, cap, local).iter().map(|m| m.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids(Capability::ImageIn), ["cheap-out", "cheap", "pricey", "unpriced"], "text-only and image-only models are no helpers");
        assert_eq!(ids(Capability::AudioIn), ["cheap", "unpriced"]);
    }

    #[test]
    fn the_table_puts_favorites_first_and_narrows_by_filter_and_words() {
        let models = vec![
            model(ProviderId::OpenAi, "gpt", &["text", "image", "file"], Some((1., 8.))),
            model(ProviderId::Xai, "grok", &["text"], Some((0., 0.))),
            model(ProviderId::OpenRouter, "seer", &["text", "image"], None),
        ];
        let favorites = vec!["seer".to_string()];
        assert_eq!(table_rows(&models, &favorites, &[], &[], local), [2, 0, 1]);
        assert_eq!(table_rows(&models, &favorites, &[CapFilter::Vision], &[], local), [2, 0]);
        assert_eq!(table_rows(&models, &favorites, &[CapFilter::Vision, CapFilter::Files], &[], local), [0]);
        assert_eq!(table_rows(&models, &[], &[CapFilter::Free], &[], local), [1]);
        assert_eq!(table_rows(&models, &[], &[], &["pdf"], local), [0], "a capability word finds what a model does itself");
        assert_eq!(table_rows(&models, &[], &[], &["openai"], local), [0], "the provider's name");
        assert!(table_rows(&models, &[], &[CapFilter::Audio], &[], local).is_empty());
    }

    #[test]
    fn prices_and_messages_read_well() {
        assert_eq!(price_text(&ModelPrice { input: Some(0.3), output: Some(2.5), cache_read: None }).as_deref(), Some("$0.3 / $2.5 per M"));
        assert_eq!(price_text(&ModelPrice { input: Some(0.075), output: Some(15.), cache_read: None }).as_deref(), Some("$0.075 / $15 per M"));
        assert_eq!(price_text(&ModelPrice { input: Some(0.), output: Some(0.), cache_read: None }).as_deref(), Some("Free"));
        assert_eq!(price_text(&ModelPrice { input: None, output: Some(1.), cache_read: None }), None);
        assert_eq!(sentence("update mlcd to choose helpers"), "Update mlcd to choose helpers.");
        assert_eq!(sentence("Grok 4 cannot see images itself: choose a model that can"), "Grok 4 cannot see images itself: choose a model that can.");
        assert_eq!(sentence("  "), "Something went wrong.");
    }

    #[test]
    fn a_chosen_helper_is_named_with_its_provider() {
        let models = vec![model(ProviderId::OpenAi, "gpt-5", &["text", "image"], None)];
        assert_eq!(helper_name(&models, &HelperModel::new(ProviderId::OpenAi, "gpt-5")), "GPT-5 (OpenAI)");
        assert_eq!(helper_name(&models, &HelperModel::new(ProviderId::Xai, "gone").with_label("Gone (xAI)")), "Gone (xAI)");
        assert_eq!(helper_name(&[], &HelperModel::new(ProviderId::Xai, "gone")), "gone (xAI)");
    }
}
