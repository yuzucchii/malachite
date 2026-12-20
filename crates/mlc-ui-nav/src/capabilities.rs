//! What a model can do, where an agent is made or changed and on its card (docs/specs/capabilities.md §1).
//!
//! * [`CapabilitiesBlock`] sits right after the tuning controls of the "New agent" and "Edit agent" dialogs. Folded
//!   (the default) it is one summary line ("Native: images, tools · Malachite: web search (Brave Search) ·
//!   Unavailable: audio"); open, it lists the capabilities in three groups (Native, Malachite, Unavailable), each
//!   with one line saying who does it or what would turn it on. It shows the store's estimate of a listed model at
//!   once, then asks mlcd ([`AppStore::resolve_model`]) once the model has stopped changing for
//!   [`CapabilitiesBlock::DEBOUNCE`]. An answer for a model that is no longer chosen is dropped.
//! * [`AgentCaps`] is the compact line of badges in an agent card's details ([`AppStore::resolve_for_agent`], the
//!   store's estimate until mlcd answers). Its selector is `agent-caps-<id>`.
//!
//! Both are asked again when what Malachite provides changes ([`AppStore::capability_revision`]) and after a
//! reconnect. An mlcd without `capabilities.v1` gets the store's estimate, captioned "estimated".

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, FontWeight, HighlightStyle, Hsla, IntoElement, Role, SharedString, StyledText, Subscription, Window,
    div, prelude::*, px,
};
use mlc_protocol::capability::{Capability, HelperModel, Resolution, ResolvedCap, ResolvedCapabilities, fixes};
use mlc_protocol::reasoning::ModelCaps;
use mlc_protocol::{AgentId, AgentInfo, ModelInfo, ProviderId};
use mlc_ui_kit::{Button, ButtonSize, CapBadge, Tooltip, icons};
use mlc_ui_state::{AgentCapabilities, AppStore, CapChip, CapState, chips, summary};
use mlc_ui_theme::ActiveTheme;

/// The kit's look of a state (the same three, one to one).
pub(crate) fn kit_state(s: CapState) -> mlc_ui_kit::CapState {
    match s {
        CapState::Native => mlc_ui_kit::CapState::Native,
        CapState::Provided => mlc_ui_kit::CapState::Provided,
        CapState::Unavailable => mlc_ui_kit::CapState::Unavailable,
    }
}

/// A backend tool name ("Read", "WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

/// The tool a badge names in its sentence: Malachite's for a provided one, the backend's own for a native one.
fn badge_tool(item: &ResolvedCap) -> Option<&str> {
    match &item.resolution {
        Resolution::Malachite { tool, .. } => Some(tool.as_str()),
        Resolution::Native { via: Some(v) } if is_tool_name(v.trim()) => Some(v.trim()),
        _ => None,
    }
}

/// The badge of one capability, with its sentence and note for the tooltip and screen readers.
fn badge(item: &ResolvedCap, chip: &CapChip) -> CapBadge {
    let mut b = CapBadge::new(chip.slug, kit_state(chip.state)).label(chip.label);
    if let Some(tool) = badge_tool(item) {
        b = b.tool(tool.to_string());
    }
    if let Some(note) = &chip.note {
        b = b.note(note.clone());
    }
    b
}

/// What a row of the open block says after the capability's name: who does it ("Uses its own Read tool",
/// "web_search · Brave Search", "read_file · Gemini 3.5 Flash (Google Vertex) (vision helper)") or what would turn it
/// on ("Choose a vision helper in Settings → Models"). Empty for a native one with nothing to add: its group says it.
pub fn row_reason(chip: &CapChip) -> String {
    let note = chip.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
    match chip.state {
        CapState::Native => note.unwrap_or_default().to_string(),
        CapState::Provided => match (chip.tool.as_deref().map(str::trim).filter(|t| !t.is_empty()), note) {
            (Some(tool), Some(note)) => format!("{tool} · {note}"),
            (Some(tool), None) => tool.to_string(),
            (None, Some(note)) => note.to_string(),
            (None, None) => String::new(),
        },
        CapState::Unavailable => note.unwrap_or("No setting adds it").to_string(),
    }
}

/// The ranges of the state words in a [`summary`] line ("Native:", "Malachite:", "Unavailable:"), to colour them.
fn summary_marks(text: &str) -> Vec<(Range<usize>, CapState)> {
    let mut out = Vec::new();
    let mut start = 0;
    for part in text.split(" · ") {
        for state in CapState::ALL {
            let word = state.word();
            if part.starts_with(word) && part[word.len()..].starts_with(':') {
                out.push((start..start + word.len() + 1, state));
                break;
            }
        }
        start += part.len() + " · ".len();
    }
    out
}

/// The colour a state's words take: the kit's, except that "Unavailable" stays readable.
fn state_color(state: CapState, cx: &App) -> Hsla {
    match state {
        CapState::Unavailable => cx.theme().colors.text_muted,
        s => kit_state(s).color(cx),
    }
}

/// The "estimated" caption next to an answer mlcd did not give.
fn estimated_caption(daemon_cannot: bool, id: &'static str, cx: &App) -> AnyElement {
    let t = cx.theme();
    let why: SharedString = if daemon_cannot {
        "This mlcd cannot say what an agent can do: worked out here from the model's facts. Update mlcd for the exact answer."
    } else {
        "mlcd did not answer: worked out here from the model's facts."
    }
    .into();
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .px(px(6.))
        .rounded(t.metrics.radius_sm)
        .border_1()
        .border_color(t.colors.border)
        .text_size(t.metrics.text_xs)
        .text_color(t.colors.text_muted)
        .child("estimated")
        .tooltip(Tooltip::text(why))
        .into_any_element()
}

/// The model the block asks about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Target {
    provider: ProviderId,
    model: String,
}

/// What an answer depends on: when any of it changes, mlcd is asked again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Question {
    target: Target,
    revision: u64,
    estimated: bool,
}

/// The answer on screen and the model it is about.
#[derive(Clone, Debug)]
struct Shown {
    target: Target,
    caps: AgentCapabilities,
    /// mlcd answered (or, when it cannot, the store's estimate after asking). False: the instant estimate.
    settled: bool,
}

/// Answers kept per model while the services do not change, so going back to a model shows it at once.
const CACHE_MAX: usize = 32;

/// What makes images through a spawned image model when the dialog's "May spawn agents" says No.
pub const SPAWN_CHOICE_FIX: &str = "Set May spawn agents under Tuning to Automatic or Yes";

/// The Capabilities block of the spawn and edit dialogs. The dialogs hand it the chosen model
/// ([`Self::set_target`]); it keeps the answer.
pub struct CapabilitiesBlock {
    /// The agent being edited: mlcd resolves for its route (disallowed backend tools, spawning, the browser).
    agent: Option<AgentId>,
    target: Option<Target>,
    /// What the store lists about the model (its facts), for the instant estimate. `None`: not listed.
    caps: Option<ModelCaps>,
    shown: Option<Shown>,
    /// The question whose answer is shown or on its way; `None`: ask at the next chance.
    asked: Option<Question>,
    /// Bumped per question: a timer or an answer of an older one is dropped.
    ask: u64,
    loading: bool,
    cache: HashMap<Target, AgentCapabilities>,
    /// The services revision and estimate flag the cache belongs to.
    cache_for: (u64, bool),
    /// mlcd is away: what is shown stays, and the question is asked again once it is back.
    offline: bool,
    open: bool,
    /// The dialog's "May spawn agents" (`None`: Automatic). mlcd answers for the saved agent; this is the choice
    /// that will be saved.
    spawn: Option<bool>,
    /// The edited agent is saved with spawning off, at the top level (its children's depth limits do not apply).
    saved_no_spawn: bool,
    /// The image model a spawned agent would use, while spawning is on in Settings.
    spawn_maker: Option<HelperModel>,
    _watch: Subscription,
}

impl CapabilitiesBlock {
    /// How long the model must stay the same before mlcd is asked (typing a model id asks once, at the end).
    pub const DEBOUNCE: Duration = Duration::from_millis(250);

    /// A folded block with no model yet. `agent`: the agent the edit dialog changes.
    pub fn new(agent: Option<AgentId>, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        // What Malachite provides, the estimate flag and the connection come from the store.
        let watch = cx.observe(&store, |this, _, cx| this.refresh(cx));
        Self {
            agent,
            target: None,
            caps: None,
            shown: None,
            asked: None,
            ask: 0,
            loading: false,
            cache: HashMap::new(),
            cache_for: (u64::MAX, false),
            offline: false,
            open: false,
            spawn: None,
            saved_no_spawn: false,
            spawn_maker: None,
            _watch: watch,
        }
    }

    /// The dialog's "May spawn agents" choice (`None`: Automatic). Making images goes through a spawned image model,
    /// so the answer follows it before it is saved.
    pub fn set_spawn(&mut self, choice: Option<bool>, cx: &mut Context<Self>) {
        if self.spawn != choice {
            self.spawn = choice;
            cx.notify();
        }
    }

    /// `caps` as the dialog's spawn choice would make them: mlcd resolved image making for the saved agent (or a
    /// new one with Automatic). Nothing else depends on the choice.
    fn with_spawn_choice<'a>(&self, caps: &'a AgentCapabilities) -> Cow<'a, AgentCapabilities> {
        let Some(item) = caps.get(Capability::ImageOut) else { return Cow::Borrowed(caps) };
        let no = self.spawn == Some(false);
        let resolution = match &item.resolution {
            // "No" stops it, or is what stops it while Settings allows spawning: the choice above is the fix.
            Resolution::Malachite { tool, .. } if tool == "spawn_agent" && no => Resolution::Unavailable { fix: Some(SPAWN_CHOICE_FIX.into()) },
            Resolution::Unavailable { fix: Some(fix) } if fix == fixes::ALLOW_SPAWNING && no && self.spawn_maker.is_some() => {
                Resolution::Unavailable { fix: Some(SPAWN_CHOICE_FIX.into()) }
            }
            // Saved with spawning off, now Automatic or Yes: as a top-level agent with spawning on would.
            Resolution::Unavailable { fix: Some(fix) } if fix == fixes::ALLOW_SPAWNING && !no && self.saved_no_spawn => match &self.spawn_maker {
                Some(m) => Resolution::Malachite { tool: "spawn_agent".into(), via: Some(m.name().to_string()) },
                None => return Cow::Borrowed(caps),
            },
            _ => return Cow::Borrowed(caps),
        };
        let mut caps = caps.clone();
        if let Some(item) = caps.caps.items.iter_mut().find(|i| i.cap == Capability::ImageOut) {
            item.resolution = resolution;
        }
        Cow::Owned(caps)
    }

    /// The chosen provider and model, and what the store lists about it. Cheap when nothing changed (the dialogs
    /// call it on every store change).
    pub fn set_target(&mut self, provider: Option<ProviderId>, model: &str, caps: Option<ModelCaps>, cx: &mut Context<Self>) {
        let model = model.trim();
        let target = provider.filter(|_| !model.is_empty()).map(|provider| Target { provider, model: model.to_string() });
        if target == self.target && caps == self.caps {
            return;
        }
        let moved = target != self.target;
        self.target = target;
        self.caps = caps;
        if moved || !self.shown.as_ref().is_some_and(|s| s.settled) {
            // A new model, or new facts about one mlcd has not answered for yet: the estimate follows now.
            self.asked = None;
        }
        self.refresh(cx);
        cx.notify();
    }

    /// The answer for the chosen model: mlcd's, the store's estimate on its way to it, or `None` before either; with
    /// the dialog's spawn choice applied ([`Self::set_spawn`]).
    pub fn answer(&self) -> Option<Cow<'_, AgentCapabilities>> { self.current().map(|s| self.with_spawn_choice(&s.caps)) }

    /// mlcd answered for the chosen model (or cannot, and the estimate is final).
    pub fn is_settled(&self) -> bool { self.current().is_some_and(|s| s.settled) }

    /// A question to mlcd is waiting for its delay or for the answer.
    pub fn is_loading(&self) -> bool { self.loading }

    /// The groups are shown (else the summary line).
    pub fn is_open(&self) -> bool { self.open }

    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }

    /// The summary line as shown; `None` without an answer.
    pub fn summary(&self) -> Option<String> { self.answer().map(|a| summary(&a)) }

    /// One capability as the open block shows it: its state and its one line of reason.
    pub fn row(&self, cap: Capability) -> Option<(CapState, String)> {
        let chip = CapChip::of(self.answer()?.get(cap)?);
        Some((chip.state, row_reason(&chip)))
    }

    fn current(&self) -> Option<&Shown> { self.shown.as_ref().filter(|s| Some(&s.target) == self.target.as_ref()) }

    /// Show what is known now and ask mlcd when what the answer depends on changed. Cheap when nothing did (the
    /// store notifies often).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.follow_spawning(cx);
        let Some(target) = self.target.as_ref() else {
            if self.shown.take().is_some() || self.loading {
                self.loading = false;
                self.asked = None;
                self.ask = self.ask.wrapping_add(1);
                cx.notify();
            }
            return;
        };
        let store = AppStore::global(cx);
        let s = store.read(cx);
        let (revision, estimated) = (s.capability_revision(), s.capabilities_estimated());
        let connected = s.connection.is_connected();
        if connected == self.offline {
            // mlcd went away (what is shown stays; an answer on its way is dropped) or came back (ask again).
            self.offline = !connected;
            self.asked = None;
        }
        if self.asked.as_ref().is_some_and(|q| q.target == *target && q.revision == revision && q.estimated == estimated) {
            return;
        }
        let target = target.clone();
        let question = Question { target: target.clone(), revision, estimated };
        if self.cache_for != (revision, estimated) {
            self.cache.clear();
            self.cache_for = (revision, estimated);
        }
        if let Some(hit) = self.cache.get(&target) {
            self.shown = Some(Shown { target, caps: hit.clone(), settled: true });
            self.asked = Some(question);
            self.loading = false;
            self.ask = self.ask.wrapping_add(1);
            cx.notify();
            return;
        }
        // mlcd's answer for this model stays until the next one comes (no flicker when the services change). Else
        // the store's estimate of a listed model, at once; an unlisted one waits for mlcd.
        if !self.current().is_some_and(|c| c.settled) {
            let estimate = self.caps.as_ref().map(|caps| {
                let info = ModelInfo {
                    provider: target.provider.clone(),
                    id: target.model.clone(),
                    display_name: target.model.clone(),
                    context_window: 0,
                    supports_reasoning: false,
                    caps: caps.clone(),
                };
                AgentCapabilities { caps: s.resolve_local(&info), estimated: true }
            });
            match estimate {
                Some(caps) => self.shown = Some(Shown { target: target.clone(), caps, settled: false }),
                None if self.current().is_none() => self.shown = None,
                None => {}
            }
        }
        self.asked = Some(question);
        self.ask = self.ask.wrapping_add(1);
        if !connected {
            self.loading = false;
            cx.notify();
            return;
        }
        self.loading = true;
        let ask = self.ask;
        let agent = self.agent;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Self::DEBOUNCE).await;
            let task = this
                .update(cx, |this, cx| {
                    (this.ask == ask).then(|| {
                        let (provider, model) = (target.provider.clone(), target.model.clone());
                        AppStore::global(cx).update(cx, |s, cx| s.resolve_model(provider, model, agent, cx))
                    })
                })
                .ok()
                .flatten();
            let Some(task) = task else { return };
            let answer = task.await;
            let _ = this.update(cx, |this, cx| this.answered(ask, target, answer, cx));
        })
        .detach();
        cx.notify();
    }

    /// Keep what the spawn choice depends on: the edited agent's saved switch, and Settings' spawning and image model.
    fn follow_spawning(&mut self, cx: &mut Context<Self>) {
        let s = AppStore::global(cx).read(cx);
        let saved_no_spawn = self.agent.and_then(|id| s.agents.get(&id)).is_some_and(|a| a.spec.tuning.spawn == Some(false) && a.meta.depth == 0);
        let spawn_maker = s.harness_services().filter(|h| h.spawn).and_then(|h| h.image_maker.clone());
        if (saved_no_spawn, &spawn_maker) != (self.saved_no_spawn, &self.spawn_maker) {
            self.saved_no_spawn = saved_no_spawn;
            self.spawn_maker = spawn_maker;
            cx.notify();
        }
    }

    fn answered(&mut self, ask: u64, target: Target, answer: Option<AgentCapabilities>, cx: &mut Context<Self>) {
        if self.ask != ask || self.target.as_ref() != Some(&target) {
            return;
        }
        self.loading = false;
        match answer {
            Some(caps) => {
                if self.cache.len() >= CACHE_MAX {
                    self.cache.clear();
                }
                self.cache.insert(target.clone(), caps.clone());
                self.shown = Some(Shown { target, caps, settled: true });
            }
            // The agent is gone (the editor says so): what is shown stays.
            None => {
                if let Some(s) = self.shown.as_mut().filter(|s| s.target == target) {
                    s.settled = true;
                }
            }
        }
        cx.notify();
    }

    /// The summary line, its state words in their colours.
    fn summary_line(&self, caps: &ResolvedCapabilities, cx: &App) -> AnyElement {
        let t = cx.theme();
        let text = summary(caps);
        let marks = summary_marks(&text)
            .into_iter()
            .map(|(range, state)| (range, HighlightStyle { color: Some(state_color(state, cx)), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() }));
        let styled = StyledText::new(text.clone()).with_highlights(marks);
        div()
            .id("nav-caps-summary")
            .debug_selector(|| "nav-caps-summary".into())
            .min_w_0()
            .text_size(t.metrics.text_sm)
            .line_height(px(20.))
            .text_color(t.colors.text)
            .line_clamp(2)
            .tooltip(Tooltip::text(text))
            .child(styled)
            .into_any_element()
    }

    /// The open block: Native, Malachite and Unavailable, one row per capability.
    fn groups(&self, caps: &ResolvedCapabilities, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let all: Vec<(&ResolvedCap, CapChip)> = Capability::ALL.into_iter().filter_map(|cap| caps.get(cap)).map(|i| (i, CapChip::of(i))).collect();
        let groups = CapState::ALL.into_iter().filter_map(|state| {
            let rows: Vec<&(&ResolvedCap, CapChip)> = all.iter().filter(|(_, chip)| chip.state == state).collect();
            if rows.is_empty() {
                return None;
            }
            let color = state_color(state, cx);
            let heading = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .min_w_0()
                .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(color).child(state.word()))
                .child(div().flex_none().text_color(c.text_faint).child(rows.len().to_string()))
                .child(div().min_w_0().truncate().text_color(c.text_muted).child(kit_state(state).meaning()));
            let items = rows.into_iter().map(|(item, chip)| {
                let slug = chip.slug;
                let reason = row_reason(chip);
                div()
                    .id(SharedString::from(format!("nav-caps-row-{slug}")))
                    .debug_selector(move || format!("nav-caps-{slug}"))
                    .role(Role::ListItem)
                    .aria_label(chip.detail.clone())
                    .tooltip(Tooltip::text(chip.detail.clone()))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(22.))
                    .min_w_0()
                    .child(badge(item, chip).compact(true).size(px(16.)).tooltip(false))
                    .child(div().flex_none().w(px(124.)).truncate().text_color(c.text).child(chip.label))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(c.text_muted)
                            .debug_selector(move || format!("nav-caps-{slug}-{}", state.slug()))
                            .child(reason),
                    )
            });
            Some(
                div()
                    .id(SharedString::from(format!("nav-caps-group-{}", state.slug())))
                    .debug_selector(move || format!("nav-caps-group-{}", state.slug()))
                    .role(Role::List)
                    .aria_label(format!("{}: {}", state.word(), kit_state(state).meaning()))
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(2.))
                    .child(heading)
                    .children(items),
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .min_w_0()
            .text_size(t.metrics.text_xs)
            .children(groups)
            .into_any_element()
    }

    /// Placeholders while mlcd is asked about a model the store does not list.
    fn skeleton(cx: &App) -> AnyElement {
        let t = cx.theme();
        let fill = t.colors.border;
        div()
            .id("nav-caps-loading")
            .debug_selector(|| "nav-caps-loading".into())
            .role(Role::Status)
            .aria_label("Checking what this model can do")
            .tooltip(Tooltip::text("Checking what this model can do…"))
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(20.))
            .children((0..6).map(|_| div().flex_none().size(px(14.)).rounded(t.metrics.radius_sm).bg(fill)))
            .child(div().flex_none().ml(px(4.)).h(px(8.)).w(px(140.)).rounded_full().bg(fill))
            .into_any_element()
    }
}

impl Render for CapabilitiesBlock {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let daemon_cannot = AppStore::global(cx).read(cx).capabilities_estimated();
        let current = self.current().map(|s| Shown { target: s.target.clone(), caps: self.with_spawn_choice(&s.caps).into_owned(), settled: s.settled });
        let has_items = current.as_ref().is_some_and(|s| !s.caps.items.is_empty());
        let open = self.open && has_items;
        let estimated = current
            .as_ref()
            .filter(|s| s.caps.estimated && (s.settled || self.offline))
            .map(|_| estimated_caption(daemon_cannot, "nav-caps-estimated", cx));
        let quiet = |text: &'static str, selector: &'static str| {
            div()
                .id(selector)
                .debug_selector(move || selector.into())
                .min_w_0()
                .text_size(t.metrics.text_sm)
                .line_height(px(20.))
                .text_color(c.text_muted)
                .child(text)
                .into_any_element()
        };
        let body = match &current {
            _ if self.target.is_none() => quiet("Choose a model to see what it can do", "nav-caps-empty"),
            None if self.offline => quiet("Not known while mlcd is away", "nav-caps-unknown"),
            None if self.loading || self.asked.is_none() => Self::skeleton(cx),
            None => quiet("Not known: mlcd did not say", "nav-caps-unknown"),
            Some(s) if s.caps.items.is_empty() => quiet("Nothing is known about this model yet", "nav-caps-unknown"),
            Some(s) if open => self.groups(&s.caps, cx),
            Some(s) => self.summary_line(&s.caps, cx),
        };
        // A model the store does not list: what it does itself is not known, only what Malachite adds.
        let unlisted = (current.is_some() && self.caps.is_none()).then(|| {
            div()
                .debug_selector(|| "nav-caps-unlisted".into())
                .min_w_0()
                .text_size(t.metrics.text_xs)
                .line_height(px(16.))
                .text_color(c.text_muted)
                .line_clamp(2)
                .child("This model is not in the provider's list, so what it does by itself is not known.")
        });
        let toggle = has_items.then(|| {
            Button::ghost("nav-caps-toggle", if open { "Less" } else { "Details" })
                .size(ButtonSize::Sm)
                .icon_end(if open { icons::CARET_UP } else { icons::CARET_DOWN })
                .tooltip(if open { "Show the summary only" } else { "Show who does each one, and what would add the rest" })
                .on_click(cx.listener(|this, _, _, cx| {
                    let open = !this.open;
                    this.set_open(open, cx);
                }))
        });
        let description = current.as_ref().filter(|s| !s.caps.items.is_empty()).map(|s| summary(&s.caps));
        div()
            .id("nav-caps")
            .debug_selector(|| "nav-caps".into())
            .role(Role::Group)
            .aria_label("Capabilities")
            .when_some(description, |d, text| d.aria_description(text))
            .flex()
            .flex_col()
            .gap(t.metrics.gap_sm)
            .flex_none()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.metrics.gap)
                    .min_w_0()
                    .h(px(24.))
                    .text_size(t.metrics.text_sm)
                    .line_height(px(20.))
                    .child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(c.text).child("Capabilities"))
                    .children(estimated)
                    .child(div().flex_1())
                    .children(toggle),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .min_w_0()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(t.metrics.radius)
                    .bg(c.background)
                    .child(body)
                    .children(unlisted),
            )
    }
}

// ───────────────────────────── agent card line ─────────────────────────────

/// What a card's answer was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CardQuestion {
    provider: ProviderId,
    model: String,
    /// The agent's own spawn switch (mlcd resolves spawning per agent).
    spawn: Option<bool>,
    revision: u64,
    estimated: bool,
}

impl CardQuestion {
    fn of(a: &AgentInfo, s: &AppStore) -> Self {
        CardQuestion {
            provider: a.spec.provider.clone(),
            model: a.spec.model.clone(),
            spawn: a.spec.tuning.spawn,
            revision: s.capability_revision(),
            estimated: s.capabilities_estimated(),
        }
    }

    /// [`CardQuestion::of`] would be equal (without allocating: the store notifies often).
    fn matches(&self, a: &AgentInfo, s: &AppStore) -> bool {
        self.provider == a.spec.provider
            && self.model == a.spec.model
            && self.spawn == a.spec.tuning.spawn
            && self.revision == s.capability_revision()
            && self.estimated == s.capabilities_estimated()
    }
}

/// Side of a card's badges.
const CARD_BADGE: f32 = 16.;

/// The badges of one agent's capabilities, for its card's details. Made by [`AgentCaps`].
pub struct AgentCapsLine {
    agent: AgentId,
    asked: Option<CardQuestion>,
    ask: u64,
    /// mlcd's answer, or the store's estimate until it comes.
    answer: Option<AgentCapabilities>,
    /// The provider and model `answer` is about.
    about: Option<(ProviderId, String)>,
    settled: bool,
    /// mlcd is away: the answer stays, and it is asked again once mlcd is back.
    offline: bool,
    _watch: Subscription,
}

impl AgentCapsLine {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let watch = cx.observe(&store, |this, _, cx| this.refresh(cx));
        let mut this = Self { agent, asked: None, ask: 0, answer: None, about: None, settled: false, offline: false, _watch: watch };
        this.refresh(cx);
        this
    }

    /// The answer shown: mlcd's, or the store's estimate.
    pub fn answer(&self) -> Option<&AgentCapabilities> { self.answer.as_ref() }

    /// mlcd answered (or cannot, and the estimate is final).
    pub fn is_settled(&self) -> bool { self.settled }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let store = AppStore::global(cx);
        let (question, connected) = {
            let s = store.read(cx);
            let Some(a) = s.agents.get(&self.agent) else { return };
            let connected = s.connection.is_connected();
            if connected == self.offline {
                // mlcd went away (the answer stays) or came back (ask again).
                self.offline = !connected;
                self.asked = None;
            }
            if self.asked.as_ref().is_some_and(|q| q.matches(a, s)) {
                return;
            }
            let question = CardQuestion::of(a, s);
            let same = self.about.as_ref().is_some_and(|(p, m)| *p == a.spec.provider && *m == a.spec.model);
            if !same {
                // At once: the store's estimate of a listed model.
                let listed = s.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model);
                self.answer = listed.map(|m| AgentCapabilities { caps: s.resolve_local(m), estimated: true });
                self.about = Some((a.spec.provider.clone(), a.spec.model.clone()));
                self.settled = false;
            }
            (question, connected)
        };
        self.asked = Some(question);
        self.ask = self.ask.wrapping_add(1);
        if !connected {
            cx.notify();
            return;
        }
        let ask = self.ask;
        let agent = self.agent;
        let task = store.update(cx, |s, cx| s.resolve_for_agent(agent, cx));
        cx.spawn(async move |this, cx| {
            let answer = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.ask != ask {
                    return;
                }
                if answer.is_some() {
                    this.answer = answer;
                }
                this.settled = true;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for AgentCapsLine {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let id = self.agent;
        let daemon_cannot = AppStore::global(cx).read(cx).capabilities_estimated();
        let line = div()
            .id(SharedString::from(format!("agent-caps-{id}")))
            .debug_selector(move || format!("agent-caps-{id}"))
            .flex()
            .items_center()
            .gap(px(3.))
            .h(px(CARD_BADGE))
            .min_w_0()
            .overflow_hidden();
        let Some(answer) = self.answer.as_ref().filter(|a| !a.items.is_empty()) else {
            let (label, fill) = if self.settled || self.offline { ("Not known: mlcd did not say", false) } else { ("Checking what it can do", true) };
            return line
                .role(Role::Status)
                .aria_label(label)
                .tooltip(Tooltip::text(label))
                .when(fill, |d| d.children((0..5).map(|_| div().flex_none().size(px(CARD_BADGE)).rounded(t.metrics.radius_sm).bg(c.border))))
                .when(!fill, |d| d.text_size(t.metrics.text_xs).text_color(c.text_muted).child(label))
                .into_any_element();
        };
        let mut previous = None;
        let badges = chips(answer).into_iter().filter_map(|chip| {
            let item = answer.get(chip.cap)?;
            // A little more room between the groups (reads, makes, does, web).
            let gap = previous.is_some_and(|g| g != chip.cap.group());
            previous = Some(chip.cap.group());
            Some(div().flex_none().when(gap, |d| d.ml(px(5.))).child(badge(item, &chip).compact(true).size(px(CARD_BADGE))))
        });
        let estimated = (answer.estimated && (self.settled || self.offline)).then(|| estimated_caption(daemon_cannot, "agent-caps-estimated", cx));
        line.role(Role::Group)
            .aria_label(format!("Capabilities. {}", summary(answer)))
            .children(badges)
            .children(estimated.map(|e| div().flex_none().ml(px(6.)).child(e)))
            .into_any_element()
    }
}

/// The capability badges of `agent`, for its card: keeps an [`AgentCapsLine`] while the card shows it.
#[derive(IntoElement)]
pub struct AgentCaps {
    agent: AgentId,
}

impl AgentCaps {
    pub fn new(agent: AgentId) -> Self { Self { agent } }
}

impl RenderOnce for AgentCaps {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let agent = self.agent;
        let line = window.use_keyed_state(SharedString::from(format!("agent-caps-state-{agent}")), cx, move |_, cx| AgentCapsLine::new(agent, cx));
        div().flex_1().min_w_0().child(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::capability::{FactSource, HarnessServices, HelperModel, NativeFact, fixes, resolve};

    fn services() -> HarnessServices {
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: Some(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)")),
            file_text: true,
            ..HarnessServices::default()
        }
    }

    fn text_only() -> ModelCaps {
        ModelCaps { tools: Some(true), input_modalities: vec!["text".into()], output_modalities: vec!["text".into()], ..Default::default() }
    }

    fn chip(r: &ResolvedCapabilities, c: Capability) -> CapChip { CapChip::of(r.get(c).unwrap()) }

    #[test]
    fn rows_say_who_does_it_or_what_would_add_it() {
        let r = resolve(&ProviderId::OpenRouter, &text_only(), &services());
        assert_eq!(row_reason(&chip(&r, Capability::WebSearch)), "web_search · Brave Search");
        assert_eq!(row_reason(&chip(&r, Capability::ImageIn)), "read_file · Gemini 3.5 Flash (Google Vertex) (vision helper)");
        assert_eq!(row_reason(&chip(&r, Capability::WebFetch)), "web_fetch", "no one named: the tool");
        assert_eq!(row_reason(&chip(&r, Capability::AudioIn)), fixes::AUDIO_HELPER);
        assert_eq!(row_reason(&chip(&r, Capability::AudioOut)), "No setting adds it");
        assert_eq!(row_reason(&chip(&r, Capability::Tools)), "", "native with nothing to add: the group says it");

        let none = HarnessServices::default();
        let r = resolve(&ProviderId::OpenRouter, &text_only(), &none);
        let image = chip(&r, Capability::ImageIn);
        assert_eq!(image.state, CapState::Unavailable);
        assert!(row_reason(&image).contains("Settings → Models"), "{}", row_reason(&image));

        let mut cc = ModelCaps { vision: true, ..Default::default() };
        cc.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        let r = resolve(&ProviderId::ClaudeCode, &cc, &services());
        assert_eq!(row_reason(&chip(&r, Capability::WebSearch)), "Uses its own WebSearch tool");
        assert_eq!(badge_tool(r.get(Capability::WebSearch).unwrap()), Some("WebSearch"));
        assert_eq!(badge_tool(r.get(Capability::ImageIn).unwrap()), None);
        // Tools unknown: assumed, and it says so.
        let r = resolve(&ProviderId::OpenRouter, &ModelCaps::default(), &services());
        assert!(row_reason(&chip(&r, Capability::Tools)).starts_with("Assumed"), "{}", row_reason(&chip(&r, Capability::Tools)));
    }

    #[test]
    fn the_summary_marks_each_state_word() {
        let text = "Native: images, tools · Malachite: web search (Brave Search) · Unavailable: audio";
        let marks = summary_marks(text);
        let words: Vec<(&str, CapState)> = marks.iter().map(|(r, s)| (&text[r.clone()], *s)).collect();
        assert_eq!(words, [("Native:", CapState::Native), ("Malachite:", CapState::Provided), ("Unavailable:", CapState::Unavailable)]);
        assert_eq!(summary_marks("Malachite: web pages"), [(0..10, CapState::Provided)]);
        assert!(summary_marks("Capabilities unknown").is_empty());
        // A search provider named like a state is not a state word.
        let text = "Malachite: web search (Native · Search) · Unavailable: audio";
        let marks = summary_marks(text);
        assert_eq!(marks.iter().map(|(r, _)| &text[r.clone()]).collect::<Vec<_>>(), ["Malachite:", "Unavailable:"]);
        let r = resolve(&ProviderId::OpenRouter, &text_only(), &services());
        let text = summary(&r);
        assert_eq!(summary_marks(&text).len(), 3, "{text}");
    }

    #[test]
    fn states_map_one_to_one() {
        for (s, k) in CapState::ALL.into_iter().zip(mlc_ui_kit::CapState::ALL) {
            assert_eq!(kit_state(s), k);
            assert_eq!((s.word(), s.slug()), (k.word(), k.slug()));
        }
    }
}
