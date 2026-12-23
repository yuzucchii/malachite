//! Settings → *Agents & context* → "Pragma" (docs/specs/pragma.md §2, docs/specs/pragma-engine.md §10.1): the model a
//! swarm's agents run on (`agents.pragma.model`: "Same as the agent", or a model that can call tools), how many run at once
//! (`max_parallel`) and in one workflow (`max_agents`), what a workflow may cost on API keys (`budget_usd`), the looks of a
//! review (`review_rounds`), the builds at once (`builds`) and whether turning Pragma on asks first (`ui.pragma.ask`).
//!
//! * The section is its own entity ([`PragmaSection`]): it watches the store and re-renders alone. The store holds the
//!   values (`StoreState::pragma`); the section asks for them again when the page opens and follows them unless a write
//!   of its own is out.
//! * A slider's readout follows the thumb at once and is written when a press ends, or 300 ms after the last key; the
//!   budget a second after the last key, on Return and when the field is left. Deleting passes amounts nobody means ("50"
//!   and "5" of "500"): what it leaves counts on Return or when the field is left. A write belongs to the store: closing the
//!   dialog within that time still saves.
//! * A refused write puts the control back and says why in one line (`pragma:note`).
//! * An mlcd without `pragma.v1` has no section ([`MalachiteRoot::pragma_section`]).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, Role, ScrollStrategy, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, UniformListScrollHandle, Window, div, px, relative, uniform_list,
};
use mlc_protocol::capability::HelperModel;
use mlc_protocol::pragma::{
    DEFAULT_BUDGET_USD, MAX_BUDGET_USD, MAX_BUILDS, MAX_MAX_AGENTS, MAX_MAX_PARALLEL, MIN_MAX_AGENTS, MIN_MAX_PARALLEL, PragmaSettings,
};
use mlc_protocol::workflow::MAX_ROUNDS;
use mlc_protocol::reasoning::ModelPrice;
use mlc_protocol::{AuthState, ModelInfo, ProviderId};
use mlc_ui_kit::{
    Button, ButtonSize, InputEvent, ListScrollbar, Slider, Switch, TextInput, Tooltip, UniformListScrollExt as _, icons as ic,
};
use mlc_ui_nav::provider_label;
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme as _;

use super::super::MalachiteRoot;
use super::{ROW_INSET, Settings, glyph, line, stack, table};

/// An entry of the model list, how many show before it scrolls, and the width of its button (as on the Models page).
const OPTION: f32 = 36.;
const LIST_ROWS: usize = 8;
const TRIGGER_W: f32 = 340.;
/// How long after the last key on the slider the value is saved.
const SAVE_AFTER: Duration = Duration::from_millis(300);
/// How long after the last key in the budget field the amount is saved: "1", "12", "120" is one amount.
const TYPED_AFTER: Duration = Duration::from_secs(1);
const SAME: &str = "Same as the agent";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    /// The answer is on its way (the controls wait for it).
    Loading,
    Ready,
    /// The daemon did not answer: the values on hand are shown, with a note.
    Failed,
}

/// One of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Model,
    Parallel,
    Agents,
    Budget,
    Rounds,
    Builds,
    Ask,
}

const SLOTS: usize = 7;

impl Slot {
    fn refused(self) -> &'static str {
        match self {
            Slot::Model => "The agents' model was not changed.",
            Slot::Parallel => "The number of agents at once was not changed.",
            Slot::Agents => "The number of agents in one workflow was not changed.",
            Slot::Budget => "The budget was not changed.",
            Slot::Rounds => "The review rounds were not changed.",
            Slot::Builds => "The number of builds at once was not changed.",
            Slot::Ask => "Whether Pragma asks first was not changed.",
        }
    }

    /// Take this one value from `from`.
    fn copy(self, to: &mut PragmaSettings, from: &PragmaSettings) {
        match self {
            Slot::Model => to.model = from.model.clone(),
            Slot::Parallel => to.max_parallel = from.max_parallel,
            Slot::Agents => to.max_agents = from.max_agents,
            Slot::Budget => to.budget_micro_usd = from.budget_micro_usd,
            Slot::Rounds => to.review_rounds = from.review_rounds,
            Slot::Builds => to.builds = from.builds,
            Slot::Ask => to.ask = from.ask,
        }
    }

    /// What a slider of this value writes for `v` (0 builds: automatic).
    fn slide(self, to: &mut PragmaSettings, v: f32) {
        let v = v.round().max(0.);
        match self {
            Slot::Parallel => to.max_parallel = (v as u8).clamp(MIN_MAX_PARALLEL, MAX_MAX_PARALLEL),
            Slot::Agents => to.max_agents = (v as u16).clamp(MIN_MAX_AGENTS, MAX_MAX_AGENTS),
            Slot::Rounds => to.review_rounds = (v as u8).min(MAX_ROUNDS),
            Slot::Builds => to.builds = (v >= 1.).then_some((v as u8).min(MAX_BUILDS)),
            Slot::Model | Slot::Budget | Slot::Ask => {}
        }
    }
}

/// A row with a slider: its words and its range.
struct Dial {
    slot: Slot,
    /// Element ids and selectors: `pragma:slider`, `pragma:agents:slider`, …
    key: &'static str,
    icon: &'static str,
    title: &'static str,
    detail: SharedString,
    value: f32,
    range: (f32, f32),
    step: f32,
    readout: SharedString,
}

/// One entry of the model list.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    /// A copy of the orchestrator's own model.
    Same,
    Model { provider: ProviderId, id: String, name: SharedString, detail: SharedString },
}

impl Entry {
    fn is(&self, model: Option<&HelperModel>) -> bool {
        match (self, model) {
            (Entry::Same, None) => true,
            (Entry::Model { provider, id, .. }, Some(m)) => *provider == m.provider && *id == m.model,
            _ => false,
        }
    }
}

/// Settings → Agents & context → Pragma.
pub(super) struct PragmaSection {
    store: Entity<AppStore>,
    load: Load,
    /// Counts loads, so an old answer is ignored.
    loads: u64,
    /// What the controls show.
    shown: PragmaSettings,
    /// Writes per [`Slot`]: a delayed one runs, and a refused one puts its control back, only while it is the latest.
    writes: Rc<[Cell<u64>; SLOTS]>,
    /// Writes not answered yet (the section does not follow the store meanwhile).
    in_flight: u32,
    /// One line under the card: why a value is shown unchanged.
    note: Option<SharedString>,
    /// The amount of the budget; what it says is no amount while `misread`.
    budget: Entity<TextInput>,
    misread: bool,
    /// What the field said last.
    budget_text: String,
    /// The amount shown is what deleting left: it is written when the field is left.
    unsaved: bool,
    open: bool,
    /// The highlighted entry of the open list.
    cursor: usize,
    trigger: FocusHandle,
    search: Entity<TextInput>,
    entries: Rc<Vec<Entry>>,
    entries_key: Option<(String, u64)>,
    list_scroll: UniformListScrollHandle,
    /// What "Automatic" is for the builds at once, once sub-zero said what this Mac is.
    automatic_builds: Option<u8>,
    /// The store's `meta_revision` last seen (models, sign-ins, favorites, the connection).
    seen: u64,
    _subscriptions: [Subscription; 4],
}

impl MalachiteRoot {
    /// The Agents & context page was opened (or switched to): make the section, or ask the daemon again.
    pub(super) fn pragma_opened(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_ref() else { return };
        if let Some(section) = d.pragma.clone() {
            section.update(cx, |p, cx| p.reload(cx));
            return;
        }
        let store = self.store.clone();
        let section = cx.new(|cx| PragmaSection::new(store, w, cx));
        if let Some(d) = self.settings.as_mut() {
            d.pragma = Some(section);
        }
    }

    /// The section, for an mlcd that knows Pragma.
    pub(in super::super) fn pragma_section(&self, d: &Settings, cx: &App) -> Option<AnyElement> {
        let section = d.pragma.clone().filter(|_| self.store.read(cx).can_pragma())?;
        Some(section.into_any_element())
    }
}

impl PragmaSection {
    fn new(store: Entity<AppStore>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| TextInput::single_line(cx).field("Search the agents' models").placeholder("Search models").bordered(false).clear_on_submit(false));
        let budget = cx.new(|cx| TextInput::single_line(cx).field("Budget per workflow in dollars").placeholder("50").clear_on_submit(false));
        let budget_focus = budget.read(cx).focus_handle(cx);
        let subscriptions = [
            cx.subscribe_in(&budget, w, |p, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::Changed => p.typed(cx),
                InputEvent::Submit(_) => p.left_budget(cx),
            }),
            cx.on_blur(&budget_focus, w, |p, _, cx| p.left_budget(cx)),
            cx.subscribe_in(&search, w, |p, _, ev: &InputEvent, w, cx| match ev {
                InputEvent::Changed => {
                    p.cursor = 0;
                    p.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                InputEvent::Submit(_) => p.choose_at(p.cursor, w, cx),
            }),
            cx.observe(&store, |p, _, cx| {
                let seen = p.store.read(cx).meta_revision;
                let builds = p.store.read(cx).automatic_builds();
                if p.follow(cx) || seen != p.seen || builds != p.automatic_builds {
                    p.automatic_builds = builds;
                    p.seen = seen;
                    cx.notify();
                }
            }),
        ];
        let (shown, loaded, seen, automatic_builds) = {
            let s = store.read(cx);
            (s.pragma.settings.clone(), s.pragma.loaded, s.meta_revision, s.automatic_builds())
        };
        let mut section = Self {
            store,
            // What the store last heard is shown at once; the daemon is asked again below.
            load: if loaded { Load::Ready } else { Load::Loading },
            loads: 0,
            shown,
            writes: Rc::default(),
            in_flight: 0,
            note: None,
            budget,
            misread: false,
            budget_text: String::new(),
            unsaved: false,
            automatic_builds,
            open: false,
            cursor: 0,
            trigger: cx.focus_handle().tab_stop(true),
            search,
            entries: Rc::default(),
            entries_key: None,
            list_scroll: UniformListScrollHandle::new(),
            seen,
            _subscriptions: subscriptions,
        };
        section.show_budget(cx);
        section.reload(cx);
        cx.on_release(|p, cx| {
            if p.unsaved {
                p.store.update(cx, |s, cx| s.set_pragma_budget(p.shown.budget_micro_usd, cx)).detach();
            }
        })
        .detach();
        section
    }

    /// Ask the daemon for the settings. The values shown stay until it answers.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loads += 1;
        let load = self.loads;
        self.note = None;
        let task = self.store.update(cx, |s, cx| s.refresh_pragma_settings(cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |p, cx| {
                if p.loads != load {
                    return;
                }
                match result {
                    Ok(_) => {
                        p.follow(cx);
                    }
                    Err(e) => {
                        let shown = if p.load == Load::Ready { "The last known values are shown." } else { "The defaults are shown." };
                        if p.load == Load::Loading {
                            p.load = Load::Failed;
                        }
                        p.note = Some(format!("Could not read the Pragma settings. {} {shown}", sentence(&e)).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Show what the store holds, unless a write of this section is still out or to come. Says whether anything changed.
    fn follow(&mut self, cx: &mut Context<Self>) -> bool {
        let held = &self.store.read(cx).pragma;
        if self.in_flight > 0 || self.unsaved || !held.loaded || (self.load == Load::Ready && self.shown == held.settings) {
            return false;
        }
        self.shown = held.settings.clone();
        self.load = Load::Ready;
        self.show_budget(cx);
        true
    }

    fn disabled(&self) -> bool { self.load == Load::Loading }

    // ── writes ──

    /// Write what `slot` shows now, after `delay` unless it changed again meanwhile. The store does it, also when the
    /// dialog was closed in the meantime.
    fn save(&mut self, slot: Slot, delay: Option<Duration>, cx: &mut Context<Self>) {
        self.note = None;
        self.in_flight += 1;
        let writes = self.writes.clone();
        if slot == Slot::Budget {
            self.unsaved = false;
        }
        let mine = writes[slot as usize].get() + 1;
        writes[slot as usize].set(mine);
        let (store, value) = (self.store.clone(), self.shown.clone());
        cx.spawn(async move |this, cx| {
            if let Some(delay) = delay {
                cx.background_executor().timer(delay).await;
            }
            let result = if writes[slot as usize].get() == mine {
                let task = store.update(cx, |s, cx| match slot {
                    Slot::Model => s.set_pragma_model(value.model, cx),
                    Slot::Parallel => s.set_pragma_parallel(value.max_parallel, cx),
                    Slot::Agents => s.set_pragma_max_agents(value.max_agents, cx),
                    Slot::Budget => s.set_pragma_budget(value.budget_micro_usd, cx),
                    Slot::Rounds => s.set_pragma_review_rounds(value.review_rounds, cx),
                    Slot::Builds => s.set_pragma_builds(value.builds, cx),
                    Slot::Ask => s.set_pragma_ask(value.ask, cx),
                });
                task.await
            } else {
                Ok(())
            };
            let _ = this.update(cx, |p, cx| {
                p.in_flight = p.in_flight.saturating_sub(1);
                // Only the latest write puts the control back: an older refusal is followed by a newer write.
                if let Err(e) = result
                    && writes[slot as usize].get() == mine
                {
                    let held = p.store.read(cx).pragma.settings.clone();
                    slot.copy(&mut p.shown, &held);
                    if slot == Slot::Budget {
                        p.show_budget(cx);
                    }
                    p.note = Some(format!("{} {} It is shown as it was.", slot.refused(), sentence(&e)).into());
                }
                p.follow(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A slider moved (a drag, a click or a key): show it now, save later.
    fn moved(&mut self, slot: Slot, value: f32, cx: &mut Context<Self>) {
        slot.slide(&mut self.shown, value);
        self.save(slot, Some(SAVE_AFTER), cx);
    }

    /// A press on a slider ended or the budget field was left: save what is shown now, if that is new.
    fn settled(&mut self, slot: Slot, cx: &mut Context<Self>) {
        let mut held = self.store.read(cx).pragma.settings.clone();
        slot.copy(&mut held, &self.shown);
        if self.in_flight > 0 || held != self.store.read(cx).pragma.settings {
            self.save(slot, None, cx);
        }
    }

    // ── the budget ──

    /// Make the field say what is shown.
    fn show_budget(&mut self, cx: &mut Context<Self>) {
        self.misread = false;
        if let Some(b) = self.shown.budget_micro_usd
            && dollars(self.budget.read(cx).text()) != Some(b)
        {
            self.budget.update(cx, |i, cx| i.set_text(amount(b), cx));
        }
    }

    fn typed(&mut self, cx: &mut Context<Self>) {
        let text = self.budget.read(cx).text().to_string();
        let deleted = only_deleted(&self.budget_text, &text);
        let read = dollars(&text);
        self.budget_text = text;
        self.misread = read.is_none();
        cx.notify();
        if self.disabled() || self.shown.budget_micro_usd.is_none() || read == self.shown.budget_micro_usd {
            return;
        }
        if read.is_some() && !deleted {
            self.shown.budget_micro_usd = read;
            return self.save(Slot::Budget, Some(TYPED_AFTER), cx);
        }
        // An amount still to be written was on the way here. Where nothing can be read, what the daemon holds counts.
        let writes = &self.writes[Slot::Budget as usize];
        writes.set(writes.get() + 1);
        self.unsaved = read.is_some();
        self.shown.budget_micro_usd = read.or(self.store.read(cx).pragma.settings.budget_micro_usd);
    }

    fn left_budget(&mut self, cx: &mut Context<Self>) {
        self.unsaved = false;
        // What is no amount is not kept in the field as if it counted.
        self.show_budget(cx);
        if self.shown.budget_micro_usd.is_some() {
            self.settled(Slot::Budget, cx);
        }
        cx.notify();
    }

    fn limit_budget(&mut self, limited: bool, w: &mut Window, cx: &mut Context<Self>) {
        self.shown.budget_micro_usd = limited.then_some(DEFAULT_BUDGET_USD * 1_000_000);
        self.show_budget(cx);
        self.save(Slot::Budget, None, cx);
        if limited {
            self.budget.update(cx, |i, cx| {
                i.focus(w, cx);
                i.select_all_text(cx);
            });
        }
    }

    fn set_ask(&mut self, ask: bool, cx: &mut Context<Self>) {
        self.shown.ask = ask;
        self.save(Slot::Ask, None, cx);
    }

    // ── the model list ──

    fn toggle_list(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            return self.close_list(w, cx);
        }
        if self.disabled() {
            return;
        }
        self.open = true;
        self.search.update(cx, |i, cx| i.clear(cx));
        self.entries_key = None;
        self.refresh_entries(cx);
        self.cursor = self.entries.iter().position(|e| e.is(self.shown.model.as_ref())).unwrap_or(0);
        self.list_scroll.scroll_to_item(self.cursor, ScrollStrategy::Center);
        let focus = self.search.read(cx).focus_handle(cx);
        w.focus(&focus, cx);
        cx.notify();
    }

    fn close_list(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        w.focus(&self.trigger, cx);
        cx.notify();
    }

    fn choose_at(&mut self, ix: usize, w: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.refresh_entries(cx);
        let Some(entry) = self.entries.get(ix).cloned() else { return };
        self.close_list(w, cx);
        if entry.is(self.shown.model.as_ref()) {
            return;
        }
        self.shown.model = match entry {
            Entry::Same => None,
            Entry::Model { provider, id, .. } => Some(HelperModel::new(provider, id)),
        };
        self.save(Slot::Model, None, cx);
    }

    /// Arrows, page keys and Escape in the open list (Enter comes from the search field).
    fn list_keys(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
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
                return self.close_list(w, cx);
            }
            _ => return,
        }
        self.list_scroll.scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        cx.stop_propagation();
        cx.notify();
    }

    /// Rebuild the open list when the search or the models changed.
    fn refresh_entries(&mut self, cx: &App) {
        if !self.open {
            return;
        }
        let s = self.store.read(cx);
        let key = (self.search.read(cx).text().trim().to_lowercase(), s.meta_revision);
        if self.entries_key.as_ref() == Some(&key) {
            return;
        }
        let terms: Vec<&str> = key.0.split_whitespace().collect();
        let mut entries = Vec::new();
        if terms.is_empty() {
            entries.push(Entry::Same);
        }
        entries.extend(worker_models(&s.models, &s.prefs.favorite_models).into_iter().filter(|m| terms.iter().all(|t| matches_model(m, t))).map(|m| {
            let mut detail = provider_label(&m.provider);
            if let Some(price) = m.caps.price.as_ref().and_then(price_text) {
                detail = format!("{detail} · {price}");
            }
            Entry::Model { provider: m.provider.clone(), id: m.id.clone(), name: m.display_name.clone().into(), detail: detail.into() }
        }));
        self.cursor = self.cursor.min(entries.len().saturating_sub(1));
        self.entries = Rc::new(entries);
        self.entries_key = Some(key);
    }

    /// Why the chosen model does not work now (mlcd then refuses the swarm; it never takes another model).
    fn model_warning(&self, cx: &App) -> Option<String> {
        let m = self.shown.model.as_ref().filter(|_| self.load == Load::Ready)?;
        let s = self.store.read(cx);
        let (name, provider) = (model_name(&s.models, m), provider_label(&m.provider));
        let listed = s.models.iter().find(|x| x.provider == m.provider && x.id == m.model);
        if matches!(s.auth_for(&m.provider).map(|a| &a.state), Some(AuthState::SignedOut | AuthState::Error { .. })) {
            Some(format!("{name} cannot be used now: sign in or add a key for {provider}. Until then no swarm starts."))
        } else if listed.is_some_and(|x| x.caps.tools == Some(false)) {
            Some(format!("{name} cannot call tools, so no swarm starts. Choose another model."))
        } else if listed.is_none() && !s.models.is_empty() {
            Some(format!("{name} is not in the list of models now. If {provider} does not have it, no swarm starts."))
        } else {
            None
        }
    }
}

// ── rendering ──

impl Render for PragmaSection {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_entries(cx);
        let t = cx.theme();
        let c = &t.colors;
        let card = table(c)
            .child(self.model_row(cx))
            .when(self.open, |card| card.child(self.model_list(w, cx)))
            .children(self.dials().into_iter().map(|d| self.dial_row(d, cx)))
            .child(self.budget_row(cx))
            .child(self.ask_row(cx))
            .child(
                div()
                    .debug_selector(|| "pragma:effort".into())
                    .px(px(ROW_INSET))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(c.border)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child("The agent on Pragma chooses how hard each of its agents thinks."),
            );
        let note = self.note.clone().map(|text| {
            line()
                .id("pragma-note")
                .debug_selector(|| "pragma:note".into())
                .role(Role::Alert)
                .aria_label(text.clone())
                .gap(px(8.))
                .text_size(t.metrics.text_sm)
                .text_color(c.warning)
                .child(glyph(ic::WARNING))
                .child(div().flex_1().min_w_0().child(text))
        });
        stack()
            .id("pragma-section")
            .debug_selector(|| "agents:pragma".into())
            .w_full()
            .flex_none()
            .gap(px(8.))
            .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("Pragma"))
            .child(card)
            .children(note)
    }
}

impl PragmaSection {
    fn model_row(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let (disabled, open) = (self.disabled(), self.open);
        let label: SharedString = match &self.shown.model {
            _ if self.load == Load::Loading => "Loading…".into(),
            None => SAME.into(),
            Some(m) => model_name(&self.store.read(cx).models, m).into(),
        };
        let (hover_border, accent) = (c.text_muted, c.accent);
        let trigger = div()
            .id("pragma-model")
            .debug_selector(|| "pragma:model".into())
            .role(Role::ComboBox)
            .aria_label("Agents' model")
            .aria_value(label.clone())
            .aria_expanded(open)
            .aria_disabled(disabled)
            .track_focus(&self.trigger)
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
                    .on_click(cx.listener(|p, _, w, cx| {
                        cx.stop_propagation();
                        p.toggle_list(w, cx)
                    }))
                    .on_key_down(cx.listener(|p, ev: &KeyDownEvent, w, cx| {
                        if ev.keystroke.key == "down" && !ev.keystroke.modifiers.modified() && !p.open {
                            cx.stop_propagation();
                            p.toggle_list(w, cx);
                        }
                    }))
            })
            .tooltip(Tooltip::text(label.clone()))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(glyph(if open { ic::CARET_UP } else { ic::CHEVRON_DOWN }).text_size(px(14.)).text_color(c.text_muted));
        let warning = self.model_warning(cx).map(|text| {
            line()
                .id("pragma-model-warning")
                .debug_selector(|| "pragma:model:warning".into())
                .role(Role::Status)
                .aria_label(text.clone())
                .gap(px(6.))
                .text_size(t.metrics.text_sm)
                .text_color(c.warning)
                .child(glyph(ic::WARNING).text_size(px(14.)))
                .child(div().flex_1().min_w_0().child(text))
        });
        row(false, ic::AGENT, cx).child(words("Agents' model", "The model every agent of a swarm runs on.", cx).children(warning)).child(trigger)
    }

    fn model_list(&self, w: &Window, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let count = self.entries.len();
        let list = if count == 0 {
            div()
                .id("pragma-options-empty")
                .debug_selector(|| "pragma:model:empty".into())
                .px(px(10.))
                .py(px(12.))
                .text_size(t.metrics.text_sm)
                .text_color(c.text_muted)
                .child("No model that can call tools matches this search.")
                .into_any_element()
        } else {
            uniform_list(
                "pragma-options",
                count,
                cx.processor(|p, range: std::ops::Range<usize>, _, cx| range.filter_map(|ix| p.option_row(ix, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.list_scroll)
            .with_decoration(ListScrollbar::new(cx.entity_id(), &self.list_scroll))
            .h(px(OPTION * count.min(LIST_ROWS) as f32))
            .w_full()
            .into_any_element()
        };
        stack()
            .id("pragma-list")
            .debug_selector(|| "pragma:model:list".into())
            .role(Role::ListBox)
            .aria_label("Agents' model")
            .capture_key_down(cx.listener(Self::list_keys))
            .mx(px(ROW_INSET))
            .mb(px(12.))
            .p(px(4.))
            .gap(px(4.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface)
            .child(mlc_ui_kit::panel::search(&self.search, w, cx))
            .child(list)
    }

    fn option_row(&self, ix: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let entry = self.entries.get(ix)?;
        let t = cx.theme();
        let c = &t.colors;
        let selected = entry.is(self.shown.model.as_ref());
        let (label, detail, selector): (SharedString, SharedString, String) = match entry {
            Entry::Same => (SAME.into(), "Copies of the model of the agent that is on Pragma".into(), "pragma:model:same".into()),
            Entry::Model { provider, id, name, detail } => (name.clone(), detail.clone(), format!("pragma:model:{provider}/{id}")),
        };
        let hover = c.hover;
        Some(
            div()
                .id(("pragma-option", ix))
                .debug_selector(move || selector)
                .role(Role::ListBoxOption)
                .aria_label(label.clone())
                .aria_selected(selected)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(self.entries.len())
                .aria_description(detail.clone())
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
                .child(div().flex_shrink(1.).min_w_0().max_w(relative(0.55)).truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(detail))
                .on_click(cx.listener(move |p, _, w, cx| {
                    cx.stop_propagation();
                    p.choose_at(ix, w, cx)
                }))
                .into_any_element(),
        )
    }

    fn dials(&self) -> [Dial; 4] {
        let v = &self.shown;
        let builds = match (v.builds, self.automatic_builds) {
            (Some(n), _) => n.to_string(),
            (None, Some(n)) => format!("Automatic: {n} on this Mac"),
            (None, None) => "Automatic".into(),
        };
        [
            Dial {
                slot: Slot::Parallel,
                key: "pragma",
                icon: ic::PROCESS_TREE,
                title: "Agents at once",
                detail: "At most. Fewer run when this Mac has no memory for more, and the workflow says so.".into(),
                value: f32::from(v.max_parallel),
                range: (f32::from(MIN_MAX_PARALLEL), f32::from(MAX_MAX_PARALLEL)),
                step: 1.,
                readout: v.max_parallel.to_string().into(),
            },
            Dial {
                slot: Slot::Agents,
                key: "pragma:agents",
                icon: ic::AGENT,
                title: "Agents in one workflow",
                detail: "In all, from its start to its end: also those that check the work and those that try a task again.".into(),
                value: f32::from(v.max_agents),
                range: (f32::from(MIN_MAX_AGENTS), f32::from(MAX_MAX_AGENTS)),
                step: 10.,
                readout: v.max_agents.to_string().into(),
            },
            Dial {
                slot: Slot::Rounds,
                key: "pragma:reviews",
                icon: ic::SHIELD,
                title: "Review rounds",
                detail: if v.review_rounds == 0 {
                    "Off: nobody checks the work of a swarm.".into()
                } else {
                    "How often fresh agents may look at the work, and at what was repaired after the last look.".into()
                },
                value: f32::from(v.review_rounds),
                range: (0., f32::from(MAX_ROUNDS)),
                step: 1.,
                readout: if v.review_rounds == 0 { "Off".into() } else { v.review_rounds.to_string().into() },
            },
            Dial {
                slot: Slot::Builds,
                key: "pragma:builds",
                icon: ic::WRENCH,
                title: "Builds at once",
                detail: "Builds and test runs of a swarm's agents. The others wait for their turn.".into(),
                value: v.builds.map_or(0., f32::from),
                range: (0., f32::from(MAX_BUILDS)),
                step: 1.,
                readout: builds.into(),
            },
        ]
    }

    fn dial_row(&self, d: Dial, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let Dial { slot, key, icon, title, detail, value, range, step, readout } = d;
        let number = readout.chars().all(|c| c.is_ascii_digit());
        let readout = div()
            .id(SharedString::from(format!("{key}:readout")))
            .debug_selector(move || format!("{key}:readout"))
            .role(Role::Status)
            .aria_label(format!("{title}: {readout}"))
            .flex_none()
            .line_height(px(34.))
            .font_weight(FontWeight::SEMIBOLD)
            .map(|r| if number { r.text_size(px(30.)) } else { r.text_size(t.metrics.text_lg) })
            .child(readout);
        let slider = div().debug_selector(move || format!("{key}:slider")).child(
            Slider::new(SharedString::from(format!("{key}-dial")))
                .value(value)
                .range(range.0, range.1)
                .step(step)
                .disabled(self.disabled())
                .aria_label(title)
                .on_change(cx.listener(move |p, v: &f32, _, cx| p.moved(slot, *v, cx)))
                .on_release(cx.listener(move |p, _: &f32, _, cx| p.settled(slot, cx))),
        );
        stack()
            .gap(px(8.))
            .py(px(14.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(t.colors.border)
            .child(line().gap(px(16.)).child(glyph(icon).text_size(px(20.)).text_color(t.colors.text_muted)).child(words(title, detail, cx)).child(readout))
            .child(slider)
    }

    fn budget_row(&self, cx: &Context<Self>) -> Div {
        const TITLE: &str = "Budget per workflow";
        let t = cx.theme();
        let c = &t.colors;
        let disabled = self.disabled();
        let limited = self.shown.budget_micro_usd.is_some();
        let hint = (limited && self.misread).then(|| {
            div()
                .id("pragma-budget-hint")
                .debug_selector(|| "pragma:budget:hint".into())
                .role(Role::Status)
                .text_size(t.metrics.text_sm)
                .text_color(c.warning)
                .child("Type an amount above $0, like 25.")
        });
        let button = if limited { "No limit" } else { "Set a limit" };
        row(true, ic::USAGE, cx)
            .child(words(TITLE, "Counts what API keys cost, not your plan. A workflow that reaches it pauses and asks you.", cx).children(hint))
            .child(
                line()
                    .flex_none()
                    .gap(px(8.))
                    .map(|l| {
                        if limited {
                            l.child(div().text_color(c.text_muted).child("$"))
                                .child(div().w(px(92.)).debug_selector(|| "pragma:budget:amount".into()).child(self.budget.clone()))
                        } else {
                            l.child(div().debug_selector(|| "pragma:budget:none".into()).font_weight(FontWeight::SEMIBOLD).child("No limit"))
                        }
                    })
                    .child(
                        div().debug_selector(|| "pragma:budget:limit".into()).child(
                            Button::subtle("pragma-budget-limit", button)
                                .size(ButtonSize::Sm)
                                .disabled(disabled)
                                .on_click(cx.listener(move |p, _, w, cx| p.limit_budget(!limited, w, cx))),
                        ),
                    ),
            )
    }

    fn ask_row(&self, cx: &Context<Self>) -> Div {
        const TITLE: &str = "Ask before turning Pragma on";
        row(true, ic::WARNING, cx).child(words(TITLE, "Shows what a swarm can use before an agent goes to Pragma.", cx)).child(
            div().flex_none().debug_selector(|| "pragma:ask".into()).child(
                Switch::new("pragma-ask", self.shown.ask)
                    .aria_label(TITLE)
                    .disabled(self.disabled())
                    .on_change(cx.listener(|p, on: &bool, _, cx| p.set_ask(*on, cx))),
            ),
        )
    }
}

fn row(border: bool, icon: &'static str, cx: &App) -> Div {
    let c = &cx.theme().colors;
    line()
        .min_h(px(72.))
        .gap(px(16.))
        .py(px(12.))
        .px(px(ROW_INSET))
        .when(border, |r| r.border_t_1().border_color(c.border))
        .child(glyph(icon).text_size(px(20.)).text_color(c.text_muted))
}

fn words(title: &'static str, detail: impl Into<SharedString>, cx: &App) -> Div {
    let t = cx.theme();
    stack()
        .flex_1()
        .min_w_0()
        .gap(px(3.))
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(detail.into()))
}

// ── pure parts ──

/// Whether `new` is `old` without some characters in one place.
fn only_deleted(old: &str, new: &str) -> bool {
    let before = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    let after = old.bytes().rev().zip(new.bytes().rev()).take_while(|(a, b)| a == b).count();
    new.len() < old.len() && before + after >= new.len()
}

/// An amount in dollars as micro-dollars: "50", "$1,000", "12.5". `None`: not an amount the daemon takes.
fn dollars(text: &str) -> Option<u64> {
    let text = text.trim().trim_start_matches('$').replace([',', ' '], "");
    let n: f64 = text.parse().ok()?;
    let micro = (n * 1e6).round();
    (n.is_finite() && n <= MAX_BUDGET_USD && micro >= 1.).then_some(micro as u64)
}

/// "50", "12.50", "0.005".
fn amount(micro_usd: u64) -> String {
    let (whole, part) = (micro_usd / 1_000_000, micro_usd % 1_000_000);
    if part == 0 {
        return whole.to_string();
    }
    let part = format!("{part:06}");
    let part = part.trim_end_matches('0');
    format!("{whole}.{part:0<2}")
}

/// The models a swarm's agents can run on: not known to lack tools, and answering in text. Favorites first (in the
/// order they were starred), then the store's order; each model once.
fn worker_models<'a>(models: &'a [ModelInfo], favorites: &[String]) -> Vec<&'a ModelInfo> {
    let mut seen = std::collections::HashSet::new();
    let mut list: Vec<&ModelInfo> = models
        .iter()
        .filter(|m| m.caps.tools != Some(false))
        .filter(|m| m.caps.output_modalities.is_empty() || m.caps.output_modalities.iter().any(|o| o == "text"))
        .filter(|m| seen.insert((&m.provider, &m.id)))
        .collect();
    list.sort_by_key(|m| favorites.iter().position(|f| *f == m.id).unwrap_or(usize::MAX));
    list
}

/// One lowercase search term found in the model's name, id or provider.
fn matches_model(m: &ModelInfo, term: &str) -> bool {
    m.display_name.to_lowercase().contains(term) || m.id.to_lowercase().contains(term) || provider_label(&m.provider).to_lowercase().contains(term)
}

/// "GPT-5 (OpenAI)", or the id with its provider when the model is not listed now.
fn model_name(models: &[ModelInfo], m: &HelperModel) -> String {
    let name = models.iter().find(|x| x.provider == m.provider && x.id == m.model).map_or(m.name(), |x| x.display_name.trim_end());
    if name.ends_with(')') { name.to_string() } else { format!("{name} ({})", provider_label(&m.provider)) }
}

/// "Free", or "$0.3 / $2.5 per M" (input / output per million tokens); `None` when a price is unknown.
fn price_text(p: &ModelPrice) -> Option<String> {
    let usd = |v: Option<f64>| {
        let v = v.filter(|v| v.is_finite() && *v >= 0.)?;
        let text = if v < 0.1 { format!("{v:.3}") } else { format!("{v:.2}") };
        Some(format!("${}", text.trim_end_matches('0').trim_end_matches('.')))
    };
    if p.is_free() { Some("Free".into()) } else { Some(format!("{} / {} per M", usd(p.input)?, usd(p.output)?)) }
}

/// An error for people: without the `Code: ` prefix, capitalised, ending with a stop.
pub(super) fn sentence(error: &str) -> String {
    const CODES: [&str; 6] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "Unavailable: ", "Internal: "];
    let text = CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error).trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return "Something went wrong.".into() };
    let mut out: String = first.to_uppercase().chain(chars).collect();
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_amount_is_read_as_people_write_it() {
        for (text, micro) in [("50", 50_000_000), (" $1,000 ", 1_000_000_000), ("12.5", 12_500_000), ("0.005", 5_000), ("100000", 100_000_000_000)] {
            assert_eq!(dollars(text), Some(micro), "{text}");
            assert_eq!(dollars(&amount(micro)), Some(micro), "{text} comes back as {}", amount(micro));
        }
        assert_eq!((amount(12_500_000), amount(5_000)), ("12.50".into(), "0.005".into()));
        for text in ["", "$", "0", "-5", "lots", "inf", "NaN", "100001", "0.0000001"] {
            assert_eq!(dollars(text), None, "{text}");
        }
    }
}
