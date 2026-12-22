//! Settings → *Agents & context* → "Pragma" (docs/specs/pragma.md §2, §9 E): the model a swarm's agents run on
//! (`agents.pragma.model`: "Same as the agent", or a model that can call tools), how many run at once
//! (`agents.pragma.max_parallel`, 1..=16) and whether turning Pragma on asks first (`ui.pragma.ask`).
//!
//! * The section is its own entity ([`PragmaSection`]): it watches the store and re-renders alone. The store holds the
//!   values (`StoreState::pragma`); the section asks for them again when the page opens and follows them unless a write
//!   of its own is out.
//! * The slider's readout follows the thumb at once and is written when a press ends, or 300 ms after the last key.
//!   A write belongs to the store: closing the dialog within that time still saves.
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
use mlc_protocol::pragma::{MAX_MAX_PARALLEL, MIN_MAX_PARALLEL, PragmaSettings};
use mlc_protocol::reasoning::ModelPrice;
use mlc_protocol::{AuthState, ModelInfo, ProviderId};
use mlc_ui_kit::{InputEvent, ListScrollbar, Slider, Switch, TextInput, Tooltip, icons as ic};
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
const SAME: &str = "Same as the agent";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    /// The answer is on its way (the controls wait for it).
    Loading,
    Ready,
    /// The daemon did not answer: the values on hand are shown, with a note.
    Failed,
}

/// One of the three settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Model,
    Parallel,
    Ask,
}

impl Slot {
    fn refused(self) -> &'static str {
        match self {
            Slot::Model => "The agents' model was not changed.",
            Slot::Parallel => "The number of agents at once was not changed.",
            Slot::Ask => "Whether Pragma asks first was not changed.",
        }
    }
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
    writes: Rc<[Cell<u64>; 3]>,
    /// Writes not answered yet (the section does not follow the store meanwhile).
    in_flight: u32,
    /// One line under the card: why a value is shown unchanged.
    note: Option<SharedString>,
    open: bool,
    /// The highlighted entry of the open list.
    cursor: usize,
    trigger: FocusHandle,
    search: Entity<TextInput>,
    entries: Rc<Vec<Entry>>,
    entries_key: Option<(String, u64)>,
    list_scroll: UniformListScrollHandle,
    /// The store's `meta_revision` last seen (models, sign-ins, favorites, the connection).
    seen: u64,
    _subscriptions: [Subscription; 2],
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
        let subscriptions = [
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
                if p.follow(cx) || seen != p.seen {
                    p.seen = seen;
                    cx.notify();
                }
            }),
        ];
        let (shown, loaded, seen) = {
            let s = store.read(cx);
            (s.pragma.settings.clone(), s.pragma.loaded, s.meta_revision)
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
        section.reload(cx);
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

    /// Show what the store holds, unless a write of this section is still out. Says whether anything changed.
    fn follow(&mut self, cx: &App) -> bool {
        let held = &self.store.read(cx).pragma;
        if self.in_flight > 0 || !held.loaded || (self.load == Load::Ready && self.shown == held.settings) {
            return false;
        }
        self.shown = held.settings.clone();
        self.load = Load::Ready;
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
                    match slot {
                        Slot::Model => p.shown.model = held.model,
                        Slot::Parallel => p.shown.max_parallel = held.max_parallel,
                        Slot::Ask => p.shown.ask = held.ask,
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

    /// The slider moved (a drag, a click or a key): show it now, save later.
    fn moved(&mut self, value: f32, cx: &mut Context<Self>) {
        self.shown.max_parallel = (value.round() as u8).clamp(MIN_MAX_PARALLEL, MAX_MAX_PARALLEL);
        self.save(Slot::Parallel, Some(SAVE_AFTER), cx);
    }

    /// A press on the slider ended: save what it shows now, if that is new.
    fn released(&mut self, cx: &mut Context<Self>) {
        if self.in_flight > 0 || self.shown.max_parallel != self.store.read(cx).pragma.settings.max_parallel {
            self.save(Slot::Parallel, None, cx);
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
            .child(self.parallel_row(cx))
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
            .track_scroll(&self.list_scroll)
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

    fn parallel_row(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let n = self.shown.max_parallel;
        let readout = div()
            .id("pragma-readout")
            .debug_selector(|| "pragma:readout".into())
            .role(Role::Status)
            .aria_label(if n == 1 { "1 agent at once".to_string() } else { format!("{n} agents at once") })
            .flex_none()
            .text_size(px(30.))
            .line_height(px(34.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(n.to_string());
        let slider = div().debug_selector(|| "pragma:slider".into()).child(
            Slider::new("pragma-parallel")
                .value(f32::from(n))
                .range(f32::from(MIN_MAX_PARALLEL), f32::from(MAX_MAX_PARALLEL))
                .step(1.)
                .disabled(self.disabled())
                .aria_label("Agents at once")
                .on_change(cx.listener(|p, v: &f32, _, cx| p.moved(*v, cx)))
                .on_release(cx.listener(|p, _: &f32, _, cx| p.released(cx))),
        );
        stack()
            .gap(px(8.))
            .py(px(14.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(t.colors.border)
            .child(
                line()
                    .gap(px(16.))
                    .child(glyph(ic::PROCESS_TREE).text_size(px(20.)).text_color(t.colors.text_muted))
                    .child(words("Agents at once", "How many agents of one swarm work at the same time. The others wait for their turn.", cx))
                    .child(readout),
            )
            .child(slider)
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

fn words(title: &'static str, detail: &'static str, cx: &App) -> Div {
    let t = cx.theme();
    stack()
        .flex_1()
        .min_w_0()
        .gap(px(3.))
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(detail))
}

// ── pure parts ──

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
fn sentence(error: &str) -> String {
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
