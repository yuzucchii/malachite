//! Capabilities per model in the UI (docs/specs/capabilities.md §1, §6, §7).
//!
//! * View-model: [`CapState`] (Native, Provided, Unavailable) from a [`Resolution`], [`CapChip`] (one capability with
//!   its sentence for a tooltip), [`chips`] in display order, [`picker_chips`] (what a model row shows), [`grouped`]
//!   (Reads, Makes, Does, Web), [`summary`] (one line), [`CapFilter`] (the picker's filter chips) and
//!   [`matches_capability_word`] (search by "vision", "pdf", "search", …). All pure and cheap.
//! * Store: [`AppStore::harness_services`] is what Malachite provides now (`Request::HarnessServices`, asked after
//!   connect when the daemon has `capabilities.v1` and again on provider, catalog, sign-in and setting changes; the
//!   last answer is kept). [`AppStore::resolve_local`] resolves a model with it, cached per model and services
//!   revision so the picker stays fast. [`AppStore::resolve_for_agent`] / [`AppStore::resolve_model`] ask the daemon
//!   (it knows an agent's route); a daemon without the request gets the local answer marked
//!   [`AgentCapabilities::estimated`]. [`AppStore::capability_revision`] moves whenever any of this changes.
//! * Helpers (Settings → Models): [`AppStore::capability_settings`] reads the three settings and what Auto picked;
//!   [`AppStore::set_vision_helper`], [`AppStore::set_audio_helper`] and [`AppStore::set_file_text`] write them. The
//!   actions are quiet: a refusal comes back as text for the page to show next to the control, never as a toast.
//!
//! A daemon that predates `capabilities.v1` asks nothing: chips are estimated from the models' facts and what the
//! store knows (a Brave Search or Firecrawl key means `web_search`; no helpers, no PDF text), and say so.

use crate::state::StoreState;
use crate::store::{AppStore, is_not_found, is_unsupported, unexpected};
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::capability::{
    CapGroup, Capability, FactSource, HarnessServices, HelperChoice, HelperModel, NativeFact, Resolution, ResolvedCap, ResolvedCapabilities,
    file_text_from_setting,
};
use mlc_protocol::reasoning::ModelCaps;
use mlc_protocol::tuning::settings::{AUDIO_HELPER, FILE_TEXT, VISION_HELPER};
use mlc_protocol::{AgentId, AgentInfo, Event, ModelInfo, ProviderId, Request, Response};
use serde_json::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;

// ───────────────────────────────── view-model ─────────────────────────────────

/// Who does a capability: the model ([`CapState::Native`]), Malachite with a tool or helper
/// ([`CapState::Provided`]) or nobody ([`CapState::Unavailable`]). The same three as the kit's `CapBadge` states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapState {
    Native,
    Provided,
    Unavailable,
}

impl CapState {
    pub const ALL: [CapState; 3] = [CapState::Native, CapState::Provided, CapState::Unavailable];

    pub fn of(r: &Resolution) -> CapState {
        match r {
            Resolution::Native { .. } => CapState::Native,
            Resolution::Malachite { .. } => CapState::Provided,
            Resolution::Unavailable { .. } => CapState::Unavailable,
        }
    }

    /// The word on a badge ("Native", "Malachite", "Unavailable").
    pub fn word(self) -> &'static str {
        match self {
            CapState::Native => "Native",
            CapState::Provided => "Malachite",
            CapState::Unavailable => "Unavailable",
        }
    }

    /// The state inside a sentence ("Images: provided by Malachite").
    pub fn phrase(self) -> &'static str {
        match self {
            CapState::Native => "native",
            CapState::Provided => "provided by Malachite",
            CapState::Unavailable => "unavailable",
        }
    }

    /// Stable name for selectors (`native`, `provided`, `unavailable`).
    pub fn slug(self) -> &'static str {
        match self {
            CapState::Native => "native",
            CapState::Provided => "provided",
            CapState::Unavailable => "unavailable",
        }
    }
}

/// One resolved capability, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapChip {
    pub cap: Capability,
    /// `image_in`, `web_search`, … (the kit's `CapBadge` takes it).
    pub slug: &'static str,
    pub state: CapState,
    /// "Images", "Web search", … ([`Capability::label`]).
    pub label: &'static str,
    /// The Malachite tool of a Provided chip ("web_search", "read_file").
    pub tool: Option<String>,
    /// A second line for a tooltip: who does the work ("Brave Search", "Uses its own Read tool") or the fix of an
    /// unavailable one ("Choose an audio helper in Settings → Models"). `None`: nothing more to say.
    pub note: Option<String>,
    /// What would make an unavailable capability available, when anything would.
    pub fix: Option<String>,
    /// The answer rests on a fact nobody stated (tools unknown, taken as yes).
    pub assumed: bool,
    /// The whole sentence for a tooltip or a screen reader: "Images: native",
    /// "Web search: provided by Malachite (web_search, Brave Search)",
    /// "Audio: unavailable. Choose an audio helper in Settings → Models".
    pub detail: String,
}

/// A backend tool name ("Read", "WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

/// "text extracted by Malachite" → "Text extracted by Malachite".
fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl CapChip {
    pub fn of(item: &ResolvedCap) -> CapChip {
        let cap = item.cap;
        let label = cap.label();
        let state = CapState::of(&item.resolution);
        let nonempty = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let (tool, note, fix, detail) = match &item.resolution {
            Resolution::Native { via } => {
                let via = nonempty(via.as_deref());
                let detail = match (&via, item.assumed) {
                    (Some(v), _) => format!("{label}: native ({v})"),
                    (None, true) => format!("{label}: native (assumed: nothing says it cannot)"),
                    (None, false) => format!("{label}: native"),
                };
                let note = match via {
                    Some(v) if is_tool_name(&v) => Some(format!("Uses its own {v} tool")),
                    Some(v) => Some(capitalized(&v)),
                    None if item.assumed => Some("Assumed: nothing says it cannot".to_string()),
                    None => None,
                };
                (None, note, None, detail)
            }
            Resolution::Malachite { tool, via } => {
                let via = nonempty(via.as_deref());
                let detail = match &via {
                    Some(v) => format!("{label}: provided by Malachite ({tool}, {v})"),
                    None => format!("{label}: provided by Malachite ({tool})"),
                };
                (Some(tool.clone()), via.as_deref().map(capitalized), None, detail)
            }
            Resolution::Unavailable { fix } => {
                let fix = nonempty(fix.as_deref());
                let detail = match &fix {
                    Some(f) => format!("{label}: unavailable. {f}"),
                    None => format!("{label}: unavailable"),
                };
                (None, fix.clone(), fix, detail)
            }
        };
        CapChip { cap, slug: cap.slug(), state, label, tool, note, fix, assumed: item.assumed, detail }
    }
}

/// One chip per capability, in [`Capability::ALL`] order (a capability an older daemon did not send is left out).
pub fn chips(r: &ResolvedCapabilities) -> Vec<CapChip> { Capability::ALL.into_iter().filter_map(|c| r.get(c)).map(CapChip::of).collect() }

/// Display order of [`picker_chips`]: what it reads, what it makes, the web, then what it does.
const PICKER_GROUPS: [CapGroup; 4] = [CapGroup::Reads, CapGroup::Makes, CapGroup::Web, CapGroup::Does];

/// What a model row shows: only Native and Provided chips, grouped reads, makes, web, does.
pub fn picker_chips(r: &ResolvedCapabilities) -> Vec<CapChip> {
    PICKER_GROUPS
        .into_iter()
        .flat_map(|g| Capability::ALL.into_iter().filter(move |c| c.group() == g))
        .filter_map(|c| r.get(c))
        .filter(|i| i.resolution.is_available())
        .map(CapChip::of)
        .collect()
}

/// The chips by group (Reads, Makes, Does, Web), empty groups left out.
pub fn grouped(r: &ResolvedCapabilities) -> Vec<(CapGroup, Vec<CapChip>)> {
    CapGroup::ALL
        .into_iter()
        .map(|g| (g, Capability::ALL.into_iter().filter(|c| c.group() == g).filter_map(|c| r.get(c)).map(CapChip::of).collect::<Vec<_>>()))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// A capability in a few lowercase words, for lists in a sentence.
pub fn short_name(c: Capability) -> &'static str {
    match c {
        Capability::ImageIn => "images",
        Capability::FileIn => "PDFs",
        Capability::AudioIn => "audio",
        Capability::ImageOut => "making images",
        Capability::AudioOut => "making audio",
        Capability::Tools => "tools",
        Capability::Reasoning => "reasoning",
        Capability::StructuredOutput => "structured output",
        Capability::WebSearch => "web search",
        Capability::WebFetch => "web pages",
        Capability::Browser => "browser",
    }
}

/// One line: "Native: images, PDFs, tools · Malachite: web search (Brave Search), web pages · Unavailable: audio".
/// A state with nothing in it is left out; an empty resolution says "Capabilities unknown".
pub fn summary(r: &ResolvedCapabilities) -> String {
    let mut parts = Vec::new();
    for state in CapState::ALL {
        let items: Vec<String> = Capability::ALL
            .into_iter()
            .filter_map(|c| r.get(c))
            .filter(|i| CapState::of(&i.resolution) == state)
            .map(|i| match (&i.resolution, i.cap) {
                // Who searches is the one thing worth naming on the line.
                (Resolution::Malachite { via: Some(v), .. }, Capability::WebSearch) if !v.trim().is_empty() => format!("{} ({})", short_name(i.cap), v.trim()),
                _ => short_name(i.cap).to_string(),
            })
            .collect();
        if !items.is_empty() {
            parts.push(format!("{}: {}", state.word(), items.join(", ")));
        }
    }
    if parts.is_empty() { "Capabilities unknown".to_string() } else { parts.join(" · ") }
}

/// Words a search for a capability may use. A term matches a word it starts (three letters or more).
pub fn capability_words(c: Capability) -> &'static [&'static str] {
    match c {
        Capability::ImageIn => &["vision", "image", "images", "see"],
        Capability::FileIn => &["pdf", "pdfs", "file", "files", "document"],
        Capability::AudioIn => &["audio", "hear", "listen"],
        Capability::ImageOut => &["image", "images", "draw", "makes images"],
        Capability::AudioOut => &["audio", "speech", "voice"],
        Capability::Tools => &["tools", "agent"],
        Capability::Reasoning => &["reasoning", "thinking"],
        Capability::StructuredOutput => &["json", "structured"],
        Capability::WebSearch => &["search", "web"],
        Capability::WebFetch => &["web", "fetch", "pages"],
        Capability::Browser => &["browser", "chrome"],
    }
}

/// Does one search term name something the model does natively ("vision", "pdf", "web", "json")? Terms shorter than
/// three letters never match (they would match every model).
pub fn matches_capability_word(r: &ResolvedCapabilities, term: &str) -> bool {
    let term = term.trim().to_lowercase();
    if term.chars().count() < 3 {
        return false;
    }
    Capability::ALL.into_iter().any(|c| r.is_native(c) && capability_words(c).iter().any(|w| w.starts_with(term.as_str())))
}

/// The picker's filter chips. A filter keeps the models that do it natively (on Malachite's route); `Free` keeps the
/// models whose price is zero. Several filters together keep what matches all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapFilter {
    Vision,
    Files,
    Audio,
    Tools,
    Search,
    Reasoning,
    /// Makes images.
    Images,
    Free,
}

impl CapFilter {
    pub const ALL: [CapFilter; 8] =
        [CapFilter::Vision, CapFilter::Files, CapFilter::Audio, CapFilter::Tools, CapFilter::Search, CapFilter::Reasoning, CapFilter::Images, CapFilter::Free];

    /// The word on the chip.
    pub fn label(self) -> &'static str {
        match self {
            CapFilter::Vision => "Vision",
            CapFilter::Files => "Files",
            CapFilter::Audio => "Audio",
            CapFilter::Tools => "Tools",
            CapFilter::Search => "Search",
            CapFilter::Reasoning => "Reasoning",
            CapFilter::Images => "Makes images",
            CapFilter::Free => "Free",
        }
    }

    /// Stable name for selectors and stored preferences.
    pub fn slug(self) -> &'static str {
        match self {
            CapFilter::Vision => "vision",
            CapFilter::Files => "files",
            CapFilter::Audio => "audio",
            CapFilter::Tools => "tools",
            CapFilter::Search => "search",
            CapFilter::Reasoning => "reasoning",
            CapFilter::Images => "images",
            CapFilter::Free => "free",
        }
    }

    pub fn from_slug(s: &str) -> Option<CapFilter> { CapFilter::ALL.into_iter().find(|f| f.slug() == s.trim()) }

    /// The capability the filter is about (its glyph); `None` for `Free`.
    pub fn capability(self) -> Option<Capability> {
        Some(match self {
            CapFilter::Vision => Capability::ImageIn,
            CapFilter::Files => Capability::FileIn,
            CapFilter::Audio => Capability::AudioIn,
            CapFilter::Tools => Capability::Tools,
            CapFilter::Search => Capability::WebSearch,
            CapFilter::Reasoning => Capability::Reasoning,
            CapFilter::Images => Capability::ImageOut,
            CapFilter::Free => return None,
        })
    }

    /// A tooltip for the chip.
    pub fn hint(self) -> &'static str {
        match self {
            CapFilter::Vision => "Models that see images themselves",
            CapFilter::Files => "Models that read PDFs themselves",
            CapFilter::Audio => "Models that hear audio themselves",
            CapFilter::Tools => "Models that can use tools (run as agents)",
            CapFilter::Search => "Models that search the web themselves",
            CapFilter::Reasoning => "Models that think before they answer",
            CapFilter::Images => "Models that make images",
            CapFilter::Free => "Models that cost nothing per token",
        }
    }

    pub fn matches(self, m: &ModelInfo, r: &ResolvedCapabilities) -> bool {
        match self.capability() {
            Some(c) => r.is_native(c),
            None => m.caps.price.as_ref().is_some_and(|p| p.is_free()) || m.id.ends_with(":free"),
        }
    }

    /// Every filter of `filters` matches (no filter: everything does).
    pub fn matches_all(filters: &[CapFilter], m: &ModelInfo, r: &ResolvedCapabilities) -> bool { filters.iter().all(|f| f.matches(m, r)) }
}

// ───────────────────────────────── settings ───────────────────────────────────

/// The helpers of Settings → Models (§6) as the daemon holds them, with what Auto picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilitySettings {
    /// `capabilities.vision_helper`.
    pub vision: HelperChoice,
    /// `capabilities.audio_helper`.
    pub audio: HelperChoice,
    /// `capabilities.file_text`: PDF and office text extraction is on.
    pub file_text: bool,
    /// The model Auto chose to describe images (known only while `vision` is Auto; `None`: nothing available).
    pub auto_vision: Option<HelperModel>,
    /// The model Auto chose to transcribe audio (known only while `audio` is Auto).
    pub auto_audio: Option<HelperModel>,
    /// Auto was just chosen for images and mlcd has not said yet what it picks: `auto_vision` is not known (it is
    /// not "nothing available" either).
    pub auto_vision_pending: bool,
    /// The same for audio and `auto_audio`.
    pub auto_audio_pending: bool,
}

impl Default for CapabilitySettings {
    fn default() -> Self {
        Self {
            vision: HelperChoice::Auto,
            audio: HelperChoice::Auto,
            file_text: true,
            auto_vision: None,
            auto_audio: None,
            auto_vision_pending: false,
            auto_audio_pending: false,
        }
    }
}

impl CapabilitySettings {
    /// Read the stored values the way the daemon does: unset or unreadable helpers are Auto, the file text is on
    /// unless it says "off" (or false). The auto picks come from `services` (what the daemon resolved).
    pub fn from_values(vision: Option<&Value>, audio: Option<&Value>, file_text: Option<&Value>, services: Option<&HarnessServices>) -> Self {
        let mut s = Self { vision: HelperChoice::from_setting(vision), audio: HelperChoice::from_setting(audio), file_text: file_text_from_setting(file_text), ..Self::default() };
        s.follow(services);
        s
    }

    /// Take Auto's picks from `services` (the daemon's helpers are Auto's picks while the choice is Auto), from an
    /// answer given after the last choice was written: no pick is pending any more.
    pub fn follow(&mut self, services: Option<&HarnessServices>) {
        self.auto_vision_pending = false;
        self.auto_audio_pending = false;
        self.follow_settled(services);
    }

    /// [`Self::follow`] for an answer that may predate the last choice written: a pick still pending stays unknown
    /// (that answer names the model chosen before, not Auto's pick).
    fn follow_settled(&mut self, services: Option<&HarnessServices>) {
        if !self.auto_vision_pending {
            self.auto_vision = services.filter(|_| self.vision.is_auto()).and_then(|s| s.vision_helper.clone());
        }
        if !self.auto_audio_pending {
            self.auto_audio = services.filter(|_| self.audio.is_auto()).and_then(|s| s.audio_helper.clone());
        }
    }

    /// Auto's pick for images (`vision: true`) or audio is not known yet: say plain "Automatic" meanwhile.
    pub fn auto_pick_pending(&self, vision: bool) -> bool { if vision { self.auto_vision_pending } else { self.auto_audio_pending } }

    /// The model that describes images now: the chosen one or Auto's pick; `None` when off or nothing is available.
    pub fn vision_in_use(&self) -> Option<&HelperModel> {
        match &self.vision {
            HelperChoice::Auto => self.auto_vision.as_ref(),
            HelperChoice::Off => None,
            HelperChoice::Model(m) => Some(m),
        }
    }

    /// The model that transcribes audio now.
    pub fn audio_in_use(&self) -> Option<&HelperModel> {
        match &self.audio {
            HelperChoice::Auto => self.auto_audio.as_ref(),
            HelperChoice::Off => None,
            HelperChoice::Model(m) => Some(m),
        }
    }

    /// Apply one written setting (a value of the wrong shape reads as the default, like the daemon reads it). A
    /// helper switched to Auto has its pick unknown until mlcd answers again; one switched away has none.
    fn apply(&mut self, key: &str, value: &Value) -> bool {
        match key {
            VISION_HELPER => {
                let choice = HelperChoice::from_setting(Some(value));
                if choice != self.vision {
                    self.auto_vision = None;
                    self.auto_vision_pending = choice.is_auto();
                }
                self.vision = choice;
            }
            AUDIO_HELPER => {
                let choice = HelperChoice::from_setting(Some(value));
                if choice != self.audio {
                    self.auto_audio = None;
                    self.auto_audio_pending = choice.is_auto();
                }
                self.audio = choice;
            }
            FILE_TEXT => self.file_text = file_text_from_setting(Some(value)),
            _ => return false,
        }
        true
    }
}

/// The stored value of `capabilities.file_text`.
pub fn file_text_value(on: bool) -> Value { Value::String(if on { "extract" } else { "off" }.into()) }

/// Settings whose change can change [`HarnessServices`]: the helpers, search and spawning.
pub fn setting_changes_services(key: &str) -> bool { key.starts_with("capabilities.") || key.starts_with("search.") || key.starts_with("agents.spawn.") }

/// Events after which the daemon's [`HarnessServices`] may differ (a key, a sign-in or the catalog changed).
pub fn event_changes_services(ev: &Event) -> bool { matches!(ev, Event::ProviderChanged(_) | Event::CatalogChanged(_) | Event::AuthChanged(_)) }

// ───────────────────────────────── routes ─────────────────────────────────────

/// What the `claude` CLI does itself with its own tools, whatever the model (§3, source Backend; mlc-claude-code
/// `NATIVE_TOOLS`): Read opens images and PDFs, WebSearch searches, WebFetch reads pages.
const CLAUDE_CODE_TOOLS: [(Capability, &str); 4] =
    [(Capability::ImageIn, "Read"), (Capability::FileIn, "Read"), (Capability::WebSearch, "WebSearch"), (Capability::WebFetch, "WebFetch")];

/// The Chordinator's Claude Code session is started without these of Claude Code's own tools (they are in mlc-agent's
/// `COORDINATOR_DISALLOWED_CLAUDE_TOOLS`, with others no capability names).
const COORDINATOR_WITHOUT: [&str; 3] = ["Read", "WebSearch", "WebFetch"];

/// How one agent's route changes what a model can do (§7), as mlcd applies it before resolving: the UI's own
/// answers ([`AppStore::resolve_local`], the mock) then agree with `ResolveCapabilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapRoute {
    /// The built-in Chordinator: its Claude Code session has none of Claude Code's own tools, and it has no shell.
    pub coordinator: bool,
    /// The agent may spawn agents now (`None`: no agent yet, the global switch decides).
    pub may_spawn: Option<bool>,
}

impl CapRoute {
    /// An agent's route as far as the UI can tell: the Chordinator by its name; spawning off when its own switch is
    /// off, else the global switch (mlcd also counts the spawn depth).
    pub fn of_agent(a: &AgentInfo) -> CapRoute {
        CapRoute {
            coordinator: mlc_protocol::mention::matches(&a.spec.name, mlc_protocol::lifecycle::CHORDINATOR),
            may_spawn: (a.spec.tuning.spawn == Some(false)).then_some(false),
        }
    }
}

/// The model's facts as `route` sees them: Claude Code's own tools where its list entry says nothing (any id may be
/// typed), and for the Chordinator a "no" for each one its session lacks (images still arrive in the message, so
/// that fact is only dropped). Other providers' facts are unchanged.
pub fn route_caps<'a>(provider: &ProviderId, caps: &'a ModelCaps, route: CapRoute) -> Cow<'a, ModelCaps> {
    if *provider != ProviderId::ClaudeCode {
        return Cow::Borrowed(caps);
    }
    let mut caps = caps.clone();
    for (cap, tool) in CLAUDE_CODE_TOOLS {
        if caps.native.get(cap).is_none() {
            caps.native.set(cap, NativeFact::yes(FactSource::Backend).with_via(tool));
        }
    }
    if route.coordinator {
        let gone: Vec<Capability> = caps
            .native
            .iter()
            .filter(|(_, f)| f.source == FactSource::Backend && f.via.as_deref().is_some_and(|v| COORDINATOR_WITHOUT.contains(&v)))
            .map(|(c, _)| c)
            .collect();
        for c in gone {
            caps.native.remove(c);
            if c != Capability::ImageIn {
                caps.native.set(c, NativeFact::no(FactSource::Backend));
            }
        }
    }
    Cow::Owned(caps)
}

/// What Malachite provides on `route` of `provider`: the sandbox browser only where the chat loop's shell runs
/// (Claude Code's Bash runs elsewhere, the Chordinator has no shell); spawning only when the agent may.
pub fn route_services<'a>(services: &'a HarnessServices, provider: &ProviderId, route: CapRoute) -> Cow<'a, HarnessServices> {
    let browser = services.browser && *provider != ProviderId::ClaudeCode && !route.coordinator;
    let spawn = route.may_spawn.unwrap_or(services.spawn);
    if browser == services.browser && spawn == services.spawn {
        return Cow::Borrowed(services);
    }
    Cow::Owned(HarnessServices { browser, spawn, ..services.clone() })
}

/// Of the Malachite tools the resolver names, the ones the Chordinator is offered (mlc-agent's coordinator set:
/// rooms, memory, its own tools and spawning; spawning only when it may, which the services already say).
const COORDINATOR_MALACHITE: [&str; 1] = ["spawn_agent"];

/// The inputs a helper serves on delivery (described, transcribed or as text in the message itself): they reach an
/// agent that cannot call `read_file`.
const ON_DELIVERY: [Capability; 3] = [Capability::ImageIn, Capability::FileIn, Capability::AudioIn];

/// [`mlc_protocol::capability::resolve`] for one route ([`route_caps`], [`route_services`]). The Chordinator is
/// offered no web or file tools: a way through one of them is no way for it.
pub fn resolve_route(provider: &ProviderId, caps: &ModelCaps, services: &HarnessServices, route: CapRoute) -> ResolvedCapabilities {
    let mut resolved = mlc_protocol::capability::resolve(provider, &route_caps(provider, caps, route), &route_services(services, provider, route));
    if route.coordinator {
        for item in &mut resolved.items {
            if let Resolution::Malachite { tool, .. } = &item.resolution
                && !ON_DELIVERY.contains(&item.cap)
                && !COORDINATOR_MALACHITE.contains(&tool.as_str())
            {
                item.resolution = Resolution::Unavailable { fix: None };
            }
        }
    }
    resolved
}

// ───────────────────────────────── store slice ────────────────────────────────

/// An answer about one agent or model, and whether the daemon gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub caps: ResolvedCapabilities,
    /// Worked out by the UI because the daemon cannot answer (an mlcd without `capabilities.v1`): the agent's route
    /// may differ. Say "estimated" next to it.
    pub estimated: bool,
}

impl Deref for AgentCapabilities {
    type Target = ResolvedCapabilities;
    fn deref(&self) -> &ResolvedCapabilities { &self.caps }
}

/// Resolved models kept for [`AppStore::resolve_local`]: per provider, then model id, with the caps they were resolved
/// from (a model whose facts changed is resolved again).
#[derive(Default)]
struct LocalCache {
    revision: u64,
    len: usize,
    models: HashMap<ProviderId, HashMap<String, (ModelCaps, ResolvedCapabilities)>>,
}

/// More models than any catalog lists: past it the cache starts over.
const LOCAL_CACHE_MAX: usize = 4096;

/// The capabilities part of [`AppStore`].
#[derive(Default)]
pub(crate) struct CapsState {
    /// The daemon's last answer, or the estimate (`estimated`); `None` before either.
    services: Option<HarnessServices>,
    estimated: bool,
    settings: Option<CapabilitySettings>,
    revision: u64,
    /// A `HarnessServices` request is out; `again`: something changed meanwhile, ask once more when it answers.
    asking: bool,
    again: bool,
    /// Helper settings written through the store so far: an answer to a request sent before the last one names the
    /// helpers chosen before (see [`CapabilitySettings::follow_settled`]).
    writes: u64,
    /// The connection whose daemon answered "unsupported request" to a capabilities request.
    unsupported_epoch: Option<u64>,
    cache: RefCell<LocalCache>,
}

/// A model nothing is known about (an id typed by hand): every fact unknown.
fn bare_model(provider: ProviderId, id: String) -> ModelInfo {
    ModelInfo { provider, display_name: id.clone(), id, context_window: 0, supports_reasoning: false, caps: ModelCaps::default() }
}

/// What an mlcd without `capabilities.v1` provides, as far as the store can tell: `web_search` with a Brave Search
/// or Firecrawl key (the `search.provider` preference is not known here; Brave first, like the daemon's auto) and
/// `web_fetch`. It has no helpers, no PDF text and no sandbox browser.
pub(crate) fn estimate_services(state: &StoreState) -> HarnessServices {
    let keyed = |slug: &str| state.provider(&ProviderId::Hosted(slug.into())).filter(|p| p.keys.has_key()).map(|p| p.name.clone());
    HarnessServices { web_search: keyed("brave-search").or_else(|| keyed("firecrawl")), web_fetch: true, ..HarnessServices::default() }
}

/// An RPC error as a sentence for people (the `Code: ` prefix of `RpcError`'s display removed).
fn for_people(error: &str) -> String {
    if is_unsupported(error) {
        return "Update mlcd to choose helpers.".to_string();
    }
    const CODES: [&str; 7] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "PermissionDenied: ", "Unavailable: ", "Internal: "];
    CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error).to_string()
}

fn setting(r: Response) -> Result<Option<Value>, String> {
    match r {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(other)),
    }
}

impl AppStore {
    /// What Malachite provides now (the daemon's last answer, or the estimate for an mlcd without
    /// `capabilities.v1`; see [`Self::capabilities_estimated`]). `None` before the first one.
    pub fn harness_services(&self) -> Option<&HarnessServices> { self.caps.services.as_ref() }

    /// Chips are worked out by the UI: the daemon cannot say what it provides.
    pub fn capabilities_estimated(&self) -> bool { self.caps.estimated || !self.daemon_resolves() }

    /// Moves whenever the services, the helper settings or the estimate change: views that show chips compare it.
    pub fn capability_revision(&self) -> u64 { self.caps.revision }

    /// The helper settings last read or written (`None` until [`Self::capability_settings`] answered once).
    pub fn known_capability_settings(&self) -> Option<&CapabilitySettings> { self.caps.settings.as_ref() }

    /// The daemon answers the capabilities requests on this connection.
    fn daemon_resolves(&self) -> bool {
        self.state.daemon_build.as_ref().is_some_and(|b| b.provides(caps::CAPABILITIES_V1)) && self.caps.unsupported_epoch != Some(self.state.connection_epoch())
    }

    fn bump_capabilities(&mut self, cx: &mut Context<Self>) {
        self.caps.revision = self.caps.revision.wrapping_add(1);
        self.state.touch();
        cx.notify();
    }

    /// Resolve `m` with the current services on a new agent's route (as mlcd adjusts it: no sandbox browser for
    /// Claude Code, its own Read, WebSearch and WebFetch where the list says nothing): pure, cached per model until
    /// the services change.
    pub fn resolve_local(&self, m: &ModelInfo) -> ResolvedCapabilities {
        let Some(services) = self.caps.services.as_ref() else {
            // Before the first answer: an estimate, not kept (the answer is on its way).
            return resolve_route(&m.provider, &m.caps, &estimate_services(&self.state), CapRoute::default());
        };
        let mut cache = self.caps.cache.borrow_mut();
        if cache.revision != self.caps.revision || cache.len >= LOCAL_CACHE_MAX {
            *cache = LocalCache { revision: self.caps.revision, ..LocalCache::default() };
        }
        if let Some((caps, r)) = cache.models.get(&m.provider).and_then(|ids| ids.get(m.id.as_str()))
            && *caps == m.caps
        {
            return r.clone();
        }
        // The route of a new agent on this model, as mlcd resolves it (no sandbox browser for Claude Code, …).
        let r = resolve_route(&m.provider, &m.caps, services, CapRoute::default());
        let fresh = cache.models.entry(m.provider.clone()).or_default().insert(m.id.clone(), (m.caps.clone(), r.clone())).is_none();
        if fresh {
            cache.len += 1;
        }
        r
    }

    /// [`Self::resolve_local`] on an agent's route (not cached: the picker and the tables use a new agent's route).
    fn resolve_local_on(&self, m: &ModelInfo, route: CapRoute) -> ResolvedCapabilities {
        if route == CapRoute::default() {
            return self.resolve_local(m);
        }
        match self.caps.services.as_ref() {
            Some(services) => resolve_route(&m.provider, &m.caps, services, route),
            None => resolve_route(&m.provider, &m.caps, &estimate_services(&self.state), route),
        }
    }

    /// [`chips`] of [`Self::resolve_local`].
    pub fn chips_for(&self, m: &ModelInfo) -> Vec<CapChip> { chips(&self.resolve_local(m)) }

    /// Ask the daemon again what Malachite provides (quiet; also done on connect and on provider, catalog, sign-in
    /// and setting changes). An mlcd without `capabilities.v1` gets the estimate.
    pub fn refresh_harness_services(&mut self, cx: &mut Context<Self>) {
        if !self.daemon_resolves() {
            let estimate = estimate_services(&self.state);
            self.apply_services(estimate, true, cx);
            return;
        }
        if self.caps.asking {
            self.caps.again = true;
            return;
        }
        self.caps.asking = true;
        let epoch = self.state.connection_epoch();
        let writes = self.caps.writes;
        let call = self.source.call(Request::HarnessServices);
        cx.spawn(async move |this, cx| {
            let answer = call.await;
            let _ = this.update(cx, |s, cx| {
                s.caps.asking = false;
                s.services_answered(epoch, writes, answer, cx);
                if std::mem::take(&mut s.caps.again) {
                    s.refresh_harness_services(cx);
                }
            });
        })
        .detach();
    }

    /// Apply an answer to `HarnessServices` sent on connection `epoch` after `writes` helper settings were written (an
    /// older connection's answer is dropped; a failure keeps the last value).
    fn services_answered(&mut self, epoch: u64, writes: u64, answer: Result<Response, String>, cx: &mut Context<Self>) {
        if epoch != self.state.connection_epoch() {
            return;
        }
        match answer {
            Ok(Response::HarnessServices(h)) => {
                let fresh = writes == self.caps.writes;
                self.apply_services_after(h, false, fresh, cx)
            }
            Err(e) if is_unsupported(&e) => self.mark_capabilities_unsupported(epoch, cx),
            Err(e) => tracing::debug!("mlc-ui-state: harness services: {e}"),
            Ok(other) => tracing::debug!("mlc-ui-state: harness services: {}", unexpected(other)),
        }
    }

    /// The daemon of connection `epoch` does not know the capabilities requests: estimate from now on.
    fn mark_capabilities_unsupported(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if epoch != self.state.connection_epoch() || self.caps.unsupported_epoch == Some(epoch) {
            return;
        }
        self.caps.unsupported_epoch = Some(epoch);
        let estimate = estimate_services(&self.state);
        self.apply_services(estimate, true, cx);
    }

    fn apply_services(&mut self, services: HarnessServices, estimated: bool, cx: &mut Context<Self>) { self.apply_services_after(services, estimated, true, cx) }

    /// `fresh`: asked after the last helper setting was written, so its helpers are Auto's picks where Auto is
    /// chosen. An older answer still updates the services but leaves a pending pick unknown.
    fn apply_services_after(&mut self, services: HarnessServices, estimated: bool, fresh: bool, cx: &mut Context<Self>) {
        let same = self.caps.services.as_ref() == Some(&services) && self.caps.estimated == estimated;
        let mut picks_moved = false;
        if let Some(settings) = &mut self.caps.settings {
            let before = settings.clone();
            // An estimate knows no helpers: Auto's pick is unknown then, not "none".
            let known = (!estimated).then_some(&services);
            if fresh { settings.follow(known) } else { settings.follow_settled(known) }
            picks_moved = *settings != before;
        }
        if same {
            // The same services: only a pending pick may have become known.
            if picks_moved {
                self.bump_capabilities(cx);
            }
            return;
        }
        self.caps.services = Some(services);
        self.caps.estimated = estimated;
        self.bump_capabilities(cx);
    }

    /// A setting was written through the store: keep the helper settings and the services in step.
    pub(crate) fn capabilities_setting_written(&mut self, key: &str, value: &Value, cx: &mut Context<Self>) {
        if !setting_changes_services(key) {
            return;
        }
        if let Some(settings) = &mut self.caps.settings
            && settings.apply(key, value)
        {
            // The services on hand name the helpers chosen before this write: a helper switched to Auto keeps its
            // pick unknown until mlcd answers what it picks now (asked below).
            self.caps.writes = self.caps.writes.wrapping_add(1);
            self.bump_capabilities(cx);
        }
        self.refresh_harness_services(cx);
    }

    /// What `agent` can do on its route, as the daemon resolves it (`None`: no such agent). An mlcd without the
    /// request gets [`Self::resolve_local`]'s answer, marked estimated.
    pub fn resolve_for_agent(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Option<AgentCapabilities>> {
        let Some(a) = self.state.agents.get(&agent) else { return Task::ready(None) };
        let (provider, model) = (a.spec.provider.clone(), a.spec.model.clone());
        self.resolve_model(provider, model, Some(agent), cx)
    }

    /// What `model` of `provider` can do, for `agent` when given (its route adjustments) or for a new agent. `None`:
    /// the agent is gone, or the model id is empty.
    pub fn resolve_model(&mut self, provider: ProviderId, model: String, agent: Option<AgentId>, cx: &mut Context<Self>) -> Task<Option<AgentCapabilities>> {
        let model = model.trim().to_string();
        if model.is_empty() || agent.is_some_and(|a| !self.state.agents.contains_key(&a)) {
            return Task::ready(None);
        }
        let epoch = self.state.connection_epoch();
        let ask = self.daemon_resolves().then(|| self.source.call(Request::ResolveCapabilities { provider: provider.clone(), model: model.clone(), agent }));
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            if let Some(ask) = ask {
                match ask.await {
                    Ok(Response::Capabilities(caps)) => return Some(AgentCapabilities { caps, estimated: false }),
                    Err(e) if agent.is_some() && is_not_found(&e) => return None,
                    Err(e) if is_unsupported(&e) => {
                        let _ = this.update(cx, |s, cx| s.mark_capabilities_unsupported(epoch, cx));
                    }
                    Err(e) => tracing::debug!("mlc-ui-state: resolve capabilities of {provider}/{model}: {e}"),
                    Ok(other) => tracing::debug!("mlc-ui-state: resolve capabilities: {}", unexpected(other)),
                }
            }
            // Estimate: the model as the store lists it, else as the provider lists it, else with no facts.
            let known = this.update(cx, |s, _| s.state.models.iter().find(|m| m.provider == provider && m.id == model).cloned()).ok()?;
            let info = match known {
                Some(m) => m,
                None => match src.call(Request::ListModels { provider: Some(provider.clone()) }).await {
                    Ok(Response::Models(list)) => list.into_iter().find(|m| m.id == model),
                    _ => None,
                }
                .unwrap_or_else(|| bare_model(provider, model)),
            };
            this.update(cx, |s, _| {
                let route = agent.and_then(|id| s.state.agents.get(&id)).map(CapRoute::of_agent).unwrap_or_default();
                AgentCapabilities { caps: s.resolve_local_on(&info, route), estimated: true }
            })
            .ok()
        })
    }

    /// The helper settings as the daemon holds them, with what Auto picked (asked when the Models page opens; also
    /// refreshes [`Self::harness_services`]). The error is text for people.
    pub fn capability_settings(&mut self, cx: &mut Context<Self>) -> Task<Result<CapabilitySettings, String>> {
        let get = |s: &Self, key: &str| s.source.call(Request::GetSetting { key: key.into() });
        let (vision, audio, file_text) = (get(self, VISION_HELPER), get(self, AUDIO_HELPER), get(self, FILE_TEXT));
        let services = self.daemon_resolves().then(|| self.source.call(Request::HarnessServices));
        let epoch = self.state.connection_epoch();
        let writes = self.caps.writes;
        cx.spawn(async move |this, cx| {
            let (vision, audio, file_text) = futures::join!(vision, audio, file_text);
            let read = |r: Result<Response, String>| r.and_then(setting).map_err(|e| for_people(&e));
            let (vision, audio, file_text) = (read(vision)?, read(audio)?, read(file_text)?);
            let answer = match services {
                Some(call) => Some(call.await),
                None => None,
            };
            this.update(cx, |s, cx| {
                if let Some(answer) = answer {
                    s.services_answered(epoch, writes, answer, cx);
                }
                if !s.daemon_resolves() && !s.caps.estimated {
                    s.refresh_harness_services(cx);
                }
                if writes != s.caps.writes
                    && let Some(known) = &s.caps.settings
                {
                    // A helper was written while these were read: the store's settings are newer.
                    return known.clone();
                }
                let services = s.caps.services.as_ref().filter(|_| !s.caps.estimated);
                let settings = CapabilitySettings::from_values(vision.as_ref(), audio.as_ref(), file_text.as_ref(), services);
                if s.caps.settings.as_ref() != Some(&settings) {
                    s.caps.settings = Some(settings.clone());
                    s.bump_capabilities(cx);
                }
                settings
            })
            .map_err(|e| e.to_string())
        })
    }

    /// Choose the model that describes images for models that cannot see them (`Auto`, `Off` or a model).
    pub fn set_vision_helper(&mut self, choice: HelperChoice, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let value = serde_json::to_value(&choice).unwrap_or(Value::Null);
        self.write_capability_setting(VISION_HELPER, value, cx)
    }

    /// Choose the model that transcribes audio for models that cannot hear it.
    pub fn set_audio_helper(&mut self, choice: HelperChoice, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let value = serde_json::to_value(&choice).unwrap_or(Value::Null);
        self.write_capability_setting(AUDIO_HELPER, value, cx)
    }

    /// Turn PDF and office text extraction on or off.
    pub fn set_file_text(&mut self, on: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> { self.write_capability_setting(FILE_TEXT, file_text_value(on), cx) }

    /// Write one setting; on success the known settings follow and the services are asked again. A refusal is
    /// returned as text for people (not toasted, the known settings unchanged).
    fn write_capability_setting(&mut self, key: &'static str, value: Value, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let call = self.source.call(Request::SetSetting { key: key.into(), value: value.clone() });
        cx.spawn(async move |this, cx| {
            match call.await {
                Ok(Response::Ok) => {}
                Ok(other) => return Err(unexpected(other)),
                Err(e) => return Err(for_people(&e)),
            }
            let _ = this.update(cx, |s, cx| s.capabilities_setting_written(key, &value, cx));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::capability::{FactSource, NativeFact, fixes, resolve};
    use serde_json::json;

    fn caps_with(f: impl FnOnce(&mut ModelCaps)) -> ModelCaps {
        let mut c = ModelCaps::default();
        f(&mut c);
        c
    }

    fn services() -> HarnessServices {
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: Some(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)")),
            file_text: true,
            ..HarnessServices::default()
        }
    }

    fn chip(r: &ResolvedCapabilities, c: Capability) -> CapChip { CapChip::of(r.get(c).unwrap()) }

    #[test]
    fn sentences_say_who_does_it() {
        let text_only = caps_with(|c| {
            c.tools = Some(true);
            c.input_modalities = vec!["text".into()];
        });
        let r = resolve(&ProviderId::OpenRouter, &text_only, &services());
        let search = chip(&r, Capability::WebSearch);
        assert_eq!((search.state, search.tool.as_deref()), (CapState::Provided, Some("web_search")));
        assert_eq!(search.detail, "Web search: provided by Malachite (web_search, Brave Search)");
        assert_eq!(search.note.as_deref(), Some("Brave Search"));
        assert_eq!(chip(&r, Capability::WebFetch).detail, "Reads web pages: provided by Malachite (web_fetch)");
        let pdf = chip(&r, Capability::FileIn);
        assert_eq!(pdf.note.as_deref(), Some("Text extracted by Malachite"), "the second line starts with a capital");
        let audio = chip(&r, Capability::AudioIn);
        assert_eq!(audio.state, CapState::Unavailable);
        assert_eq!(audio.detail, format!("Audio: unavailable. {}", fixes::AUDIO_HELPER));
        assert_eq!(audio.fix.as_deref(), Some(fixes::AUDIO_HELPER));
        assert_eq!(chip(&r, Capability::AudioOut).detail, "Makes audio: unavailable");

        let seeing = caps_with(|c| {
            c.vision = true;
            c.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
            c.native.set(Capability::WebFetch, NativeFact::yes(FactSource::Override).with_via("always on"));
        });
        let r = resolve(&ProviderId::ClaudeCode, &seeing, &services());
        assert_eq!(chip(&r, Capability::ImageIn).detail, "Images: native");
        let search = chip(&r, Capability::WebSearch);
        assert_eq!((search.detail.as_str(), search.note.as_deref()), ("Web search: native (WebSearch)", Some("Uses its own WebSearch tool")));
        assert_eq!(chip(&r, Capability::WebFetch).note.as_deref(), Some("Always on"));
        let tools = chip(&r, Capability::Tools);
        assert!(tools.assumed && tools.detail.contains("assumed"), "{}", tools.detail);
    }

    #[test]
    fn chips_follow_display_order_and_the_picker_keeps_what_works() {
        let gemini = caps_with(|c| {
            c.tools = Some(true);
            c.vision = true;
            c.input_modalities = vec!["text".into(), "image".into(), "file".into(), "audio".into()];
            c.reasoning.supported = true;
        });
        let r = resolve(&ProviderId::OpenRouter, &gemini, &services());
        let all = chips(&r);
        assert_eq!(all.iter().map(|c| c.cap).collect::<Vec<_>>(), Capability::ALL);
        let picker: Vec<Capability> = picker_chips(&r).iter().map(|c| c.cap).collect();
        assert_eq!(
            picker,
            [Capability::ImageIn, Capability::FileIn, Capability::AudioIn, Capability::WebSearch, Capability::WebFetch, Capability::Tools, Capability::Reasoning],
            "reads, makes, web, does; nothing unavailable"
        );
        assert!(picker_chips(&r).iter().all(|c| c.state != CapState::Unavailable));
        let groups: Vec<CapGroup> = grouped(&r).iter().map(|(g, _)| *g).collect();
        assert_eq!(groups, CapGroup::ALL);
        // An older daemon that sent fewer items: no panic, fewer chips.
        let partial = ResolvedCapabilities { items: r.items[..2].to_vec() };
        assert_eq!(chips(&partial).len(), 2);
        assert_eq!(summary(&ResolvedCapabilities::default()), "Capabilities unknown");
    }

    #[test]
    fn the_summary_names_the_states_in_order() {
        let text_only = caps_with(|c| {
            c.tools = Some(true);
            c.input_modalities = vec!["text".into()];
            c.output_modalities = vec!["text".into()];
        });
        let r = resolve(&ProviderId::OpenRouter, &text_only, &services());
        assert_eq!(
            summary(&r),
            "Native: tools · Malachite: images, PDFs, web search (Brave Search), web pages · Unavailable: audio, making images, making audio, reasoning, structured output, browser"
        );
    }

    #[test]
    fn filters_and_words_look_at_what_the_model_does_itself() {
        let vision = ModelInfo {
            caps: caps_with(|c| {
                c.vision = true;
                c.tools = Some(true);
            }),
            ..bare_model(ProviderId::OpenRouter, "v".into())
        };
        let mut free = bare_model(ProviderId::OpenRouter, "qwen/qwen3.5-72b:free".into());
        free.caps.input_modalities = vec!["text".into()];
        let rv = resolve(&vision.provider, &vision.caps, &services());
        let rf = resolve(&free.provider, &free.caps, &services());
        assert!(CapFilter::Vision.matches(&vision, &rv));
        assert!(!CapFilter::Vision.matches(&free, &rf), "a helper does not make a model see");
        assert!(CapFilter::Free.matches(&free, &rf) && !CapFilter::Free.matches(&vision, &rv));
        assert!(!CapFilter::Search.matches(&vision, &rv), "Brave through Malachite is not native search");
        assert!(CapFilter::matches_all(&[], &free, &rf));
        assert!(!CapFilter::matches_all(&[CapFilter::Vision, CapFilter::Free], &vision, &rv));
        assert!(matches_capability_word(&rv, "Vision") && matches_capability_word(&rv, "ima"));
        assert!(!matches_capability_word(&rf, "vision") && !matches_capability_word(&rv, "im"), "short terms never match");
        assert!(!matches_capability_word(&rv, "search"));
        for f in CapFilter::ALL {
            assert_eq!(CapFilter::from_slug(f.slug()), Some(f));
        }
    }

    #[test]
    fn settings_read_like_the_daemon_reads_them() {
        let auto = HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash");
        let services = HarnessServices { vision_helper: Some(auto.clone()), audio_helper: Some(auto.clone()), ..HarnessServices::default() };
        // Unset: Auto, Auto, on; Auto's picks come from the services.
        let unset = CapabilitySettings::from_values(None, None, None, Some(&services));
        assert_eq!((unset.vision.clone(), unset.audio.clone(), unset.file_text), (HelperChoice::Auto, HelperChoice::Auto, true));
        assert_eq!((unset.auto_vision.as_ref(), unset.vision_in_use()), (Some(&auto), Some(&auto)));
        // Garbage reads as the default.
        let garbage = CapabilitySettings::from_values(Some(&json!(42)), Some(&json!("sometimes")), Some(&json!([1])), None);
        assert_eq!(garbage, CapabilitySettings::default());
        // Valid values.
        let chosen = json!({ "provider": "openrouter", "model": "google/gemini-3-flash" });
        let valid = CapabilitySettings::from_values(Some(&json!("off")), Some(&chosen), Some(&json!("off")), Some(&services));
        assert_eq!(valid.vision, HelperChoice::Off);
        assert_eq!(valid.audio.model().map(|m| m.model.as_str()), Some("google/gemini-3-flash"));
        assert!(!valid.file_text);
        assert_eq!((valid.vision_in_use(), valid.auto_vision.as_ref(), valid.auto_audio.as_ref()), (None, None, None), "Auto's pick is known only under Auto");
        assert_eq!(file_text_value(true), json!("extract"));
        assert_eq!(file_text_value(false), json!("off"));
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(for_people("BadRequest: a helper is \"auto\", \"off\" or a model"), "a helper is \"auto\", \"off\" or a model");
        assert_eq!(for_people("BadRequest: unsupported request (unknown variant)"), "Update mlcd to choose helpers.");
        assert_eq!(for_people("connection to mlcd lost"), "connection to mlcd lost");
        assert!(setting_changes_services("capabilities.vision_helper") && setting_changes_services("search.provider"));
        assert!(setting_changes_services("agents.spawn.enabled") && !setting_changes_services("agents.compaction.enabled"));
    }
}
