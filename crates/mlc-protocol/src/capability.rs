//! Capabilities per model (docs/specs/capabilities.md §2, §4, §6, §7).
//!
//! Every model has a list of capabilities: what it **reads** (images, PDFs and files, audio), what it **makes**
//! (images, audio) and what it **does** (tools, reasoning, structured output, web search, reading web pages, a
//! browser). Text in and text out are universal and are not listed.
//!
//! For one agent each capability resolves to exactly one [`Resolution`]:
//! * **Native**: the model or its backend does it itself, on the route Malachite actually uses.
//! * **Malachite**: Malachite fills the gap with a tool or a helper model.
//! * **Unavailable**: nobody can do it, with the fix when there is one.
//!
//! Native wins: a Claude Code agent searches with its own WebSearch, so Malachite does not also offer `web_search`
//! ([`ResolvedCapabilities::suppressed_tools`]).
//!
//! Facts come from the catalog, an override table, provider APIs and backends ([`NativeFacts`], strongest source
//! wins), what Malachite can provide right now is [`HarnessServices`], and [`resolve`] joins them. Everything here is
//! pure, deterministic and cheap: the UI resolves chips for hundreds of models with it.

use crate::model::ProviderId;
use crate::providers::{self, ApiStyle};
use crate::reasoning::ModelCaps;
use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;

// ───────────────────────────────── capabilities ───────────────────────────────

/// One thing a model can read, make or do. The order of [`Capability::ALL`] is the display order everywhere (UI,
/// CLI, prompt line); `Ord` follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ImageIn,
    FileIn,
    AudioIn,
    ImageOut,
    AudioOut,
    Tools,
    Reasoning,
    StructuredOutput,
    WebSearch,
    WebFetch,
    Browser,
}

/// The four groups capabilities are shown in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapGroup {
    Reads,
    Makes,
    Does,
    Web,
}

impl CapGroup {
    pub const ALL: [CapGroup; 4] = [CapGroup::Reads, CapGroup::Makes, CapGroup::Does, CapGroup::Web];

    pub fn label(self) -> &'static str {
        match self {
            CapGroup::Reads => "Reads",
            CapGroup::Makes => "Makes",
            CapGroup::Does => "Does",
            CapGroup::Web => "Web",
        }
    }
}

impl Capability {
    pub const ALL: [Capability; 11] = [
        Capability::ImageIn,
        Capability::FileIn,
        Capability::AudioIn,
        Capability::ImageOut,
        Capability::AudioOut,
        Capability::Tools,
        Capability::Reasoning,
        Capability::StructuredOutput,
        Capability::WebSearch,
        Capability::WebFetch,
        Capability::Browser,
    ];

    /// `image_in`, `file_in`, … (the serde name).
    pub fn slug(self) -> &'static str {
        match self {
            Capability::ImageIn => "image_in",
            Capability::FileIn => "file_in",
            Capability::AudioIn => "audio_in",
            Capability::ImageOut => "image_out",
            Capability::AudioOut => "audio_out",
            Capability::Tools => "tools",
            Capability::Reasoning => "reasoning",
            Capability::StructuredOutput => "structured_output",
            Capability::WebSearch => "web_search",
            Capability::WebFetch => "web_fetch",
            Capability::Browser => "browser",
        }
    }

    /// The capability of a slug; `None` for one this build does not know (a newer peer's).
    pub fn from_slug(s: &str) -> Option<Self> { Capability::ALL.into_iter().find(|c| c.slug() == s) }

    /// Name for people.
    pub fn label(self) -> &'static str {
        match self {
            Capability::ImageIn => "Images",
            Capability::FileIn => "PDFs and files",
            Capability::AudioIn => "Audio",
            Capability::ImageOut => "Makes images",
            Capability::AudioOut => "Makes audio",
            Capability::Tools => "Tools",
            Capability::Reasoning => "Reasoning",
            Capability::StructuredOutput => "Structured output",
            Capability::WebSearch => "Web search",
            Capability::WebFetch => "Reads web pages",
            Capability::Browser => "Browser",
        }
    }

    pub fn group(self) -> CapGroup {
        match self {
            Capability::ImageIn | Capability::FileIn | Capability::AudioIn => CapGroup::Reads,
            Capability::ImageOut | Capability::AudioOut => CapGroup::Makes,
            Capability::Tools | Capability::Reasoning | Capability::StructuredOutput => CapGroup::Does,
            Capability::WebSearch | Capability::WebFetch | Capability::Browser => CapGroup::Web,
        }
    }
}

// ─────────────────────────────────── facts ────────────────────────────────────

/// Where a native fact came from. Precedence when two sources disagree: Backend > ProviderApi > Override > Catalog >
/// Heuristic (the first wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactSource {
    /// The backend itself says so (Claude Code's built-in tools).
    Backend,
    /// The provider's own API answered it (Anthropic's Models API `capabilities`).
    ProviderApi,
    /// Malachite's curated table (`mlc-providers/data/capabilities.json`).
    Override,
    /// The model catalog (OpenRouter's modalities and parameters).
    Catalog,
    /// A guess from the model's name or family.
    Heuristic,
}

impl FactSource {
    /// 0 is the strongest.
    fn rank(self) -> u8 {
        match self {
            FactSource::Backend => 0,
            FactSource::ProviderApi => 1,
            FactSource::Override => 2,
            FactSource::Catalog => 3,
            FactSource::Heuristic => 4,
        }
    }

    /// Does a fact from `self` beat one from `other`? (Equal sources do not.)
    pub fn outranks(self, other: FactSource) -> bool { self.rank() < other.rank() }

    /// Name for people ("from the catalog").
    pub fn label(self) -> &'static str {
        match self {
            FactSource::Backend => "the backend",
            FactSource::ProviderApi => "the provider's API",
            FactSource::Override => "Malachite's table",
            FactSource::Catalog => "the catalog",
            FactSource::Heuristic => "a guess",
        }
    }
}

/// One fact about a model: it has (or lacks) a capability natively, and who said so.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeFact {
    pub has: bool,
    pub source: FactSource,
    /// What does it natively: a backend tool ("Read", "WebSearch"), "always on" (Perplexity Sonar), or None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

impl NativeFact {
    pub fn new(has: bool, source: FactSource) -> Self { Self { has, source, via: None } }
    pub fn yes(source: FactSource) -> Self { Self::new(true, source) }
    pub fn no(source: FactSource) -> Self { Self::new(false, source) }
    pub fn with_via(mut self, via: impl Into<String>) -> Self {
        self.via = Some(via.into());
        self
    }
}

/// Facts a provider or backend states explicitly. Serialized as a JSON object keyed by [`Capability::slug`].
/// Deserializing skips unknown keys (a newer peer may add a capability) and facts it cannot read. Absent key =
/// unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeFacts(BTreeMap<Capability, NativeFact>);

impl NativeFacts {
    pub fn new() -> Self { Self::default() }

    pub fn get(&self, c: Capability) -> Option<&NativeFact> { self.0.get(&c) }

    /// `Some(has)` when a fact exists.
    pub fn has(&self, c: Capability) -> Option<bool> { self.0.get(&c).map(|f| f.has) }

    /// Insert unless an existing fact has a stronger source (equal source: the new one wins).
    pub fn set(&mut self, c: Capability, fact: NativeFact) {
        if self.0.get(&c).is_some_and(|old| old.source.outranks(fact.source)) {
            return;
        }
        self.0.insert(c, fact);
    }

    /// Drop the fact of `c` (the daemon drops a Backend fact whose tool the session disallows).
    pub fn remove(&mut self, c: Capability) -> Option<NativeFact> { self.0.remove(&c) }

    /// Keep only the facts `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(Capability, &NativeFact) -> bool) { self.0.retain(|c, f| keep(*c, f)) }

    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub fn len(&self) -> usize { self.0.len() }

    /// In [`Capability::ALL`] order.
    pub fn iter(&self) -> impl Iterator<Item = (Capability, &NativeFact)> { self.0.iter().map(|(c, f)| (*c, f)) }
}

impl FromIterator<(Capability, NativeFact)> for NativeFacts {
    /// Each pair goes through [`NativeFacts::set`].
    fn from_iter<I: IntoIterator<Item = (Capability, NativeFact)>>(iter: I) -> Self {
        let mut f = NativeFacts::new();
        for (c, fact) in iter {
            f.set(c, fact);
        }
        f
    }
}

impl Serialize for NativeFacts {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (c, fact) in &self.0 {
            map.serialize_entry(c.slug(), fact)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for NativeFacts {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // `null` reads as no facts.
        let raw = Option::<BTreeMap<String, serde_json::Value>>::deserialize(d)?.unwrap_or_default();
        let mut map = BTreeMap::new();
        for (key, value) in raw {
            // A capability or a source this build does not know: skip the fact, keep the rest.
            let Some(c) = Capability::from_slug(&key) else { continue };
            if let Ok(fact) = NativeFact::deserialize(value) {
                map.insert(c, fact);
            }
        }
        Ok(NativeFacts(map))
    }
}

fn lists(list: &[String], kind: &str) -> bool { list.iter().any(|m| m.trim().eq_ignore_ascii_case(kind)) }

/// The facts of one model (§2.1): what [`ModelCaps`] already says (source `Catalog`), then `caps.native` laid over it
/// with [`NativeFacts::set`], so explicit facts win by precedence.
pub fn model_facts(_provider: &ProviderId, caps: &ModelCaps) -> NativeFacts {
    let mut f = NativeFacts::new();
    let catalog = |has: bool| NativeFact::new(has, FactSource::Catalog);
    let (input, output) = (&caps.input_modalities, &caps.output_modalities);
    // Reads: a known list without the kind is a no; an empty list is unknown.
    if caps.vision || lists(input, "image") {
        f.set(Capability::ImageIn, catalog(true));
    } else if !input.is_empty() {
        f.set(Capability::ImageIn, catalog(false));
    }
    for (cap, kind) in [(Capability::FileIn, "file"), (Capability::AudioIn, "audio")] {
        if lists(input, kind) {
            f.set(cap, catalog(true));
        } else if !input.is_empty() {
            f.set(cap, catalog(false));
        }
    }
    for (cap, kind) in [(Capability::ImageOut, "image"), (Capability::AudioOut, "audio")] {
        if lists(output, kind) {
            f.set(cap, catalog(true));
        } else if !output.is_empty() {
            f.set(cap, catalog(false));
        }
    }
    if let Some(tools) = caps.tools {
        f.set(Capability::Tools, catalog(tools));
    }
    if caps.reasoning.supported {
        f.set(Capability::Reasoning, catalog(true));
    }
    for (c, fact) in caps.native.iter() {
        f.set(c, fact.clone());
    }
    f
}

// ─────────────────────────────── what Malachite provides ──────────────────────

/// A model Malachite uses as a helper (vision, audio, image making).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HelperModel {
    /// A [`ProviderId`]; reading also accepts its text form (`"hosted:google-vertex"`).
    #[serde(deserialize_with = "provider_lenient")]
    pub provider: ProviderId,
    pub model: String,
    /// Name for people ("Gemini 3.5 Flash (Google Vertex)"); empty: say the model id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

impl HelperModel {
    pub fn new(provider: ProviderId, model: impl Into<String>) -> Self { Self { provider, model: model.into(), label: String::new() } }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// The label, or the model id when there is none.
    pub fn name(&self) -> &str { if self.label.trim().is_empty() { &self.model } else { &self.label } }
}

fn provider_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<ProviderId, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => s.trim().parse().map_err(D::Error::custom),
        other => ProviderId::deserialize(other).map_err(D::Error::custom),
    }
}

/// The `capabilities.vision_helper` / `capabilities.audio_helper` setting (§6). JSON: `"auto"` (also when unset or
/// `null`) | `"off"` | `{"provider": <ProviderId>, "model": "<id>"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HelperChoice {
    /// The cheapest signed-in model that does it natively on its own route (the Models page says which).
    #[default]
    Auto,
    Off,
    Model(HelperModel),
}

impl HelperChoice {
    /// Read a stored setting. Unset or unreadable is [`HelperChoice::Auto`] (a bad value never stops an agent).
    pub fn from_setting(value: Option<&serde_json::Value>) -> HelperChoice {
        value.and_then(|v| HelperChoice::deserialize(v).ok()).unwrap_or_default()
    }

    pub fn is_auto(&self) -> bool { matches!(self, HelperChoice::Auto) }

    pub fn is_off(&self) -> bool { matches!(self, HelperChoice::Off) }

    /// The chosen model, for [`HelperChoice::Model`].
    pub fn model(&self) -> Option<&HelperModel> {
        match self {
            HelperChoice::Model(m) => Some(m),
            _ => None,
        }
    }
}

impl Serialize for HelperChoice {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            HelperChoice::Auto => s.serialize_str("auto"),
            HelperChoice::Off => s.serialize_str("off"),
            HelperChoice::Model(m) => m.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for HelperChoice {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Null => Ok(HelperChoice::Auto),
            serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "auto" | "" => Ok(HelperChoice::Auto),
                "off" | "none" => Ok(HelperChoice::Off),
                other => Err(D::Error::custom(format!("unknown helper `{other}` (\"auto\", \"off\" or {{\"provider\", \"model\"}})"))),
            },
            v @ serde_json::Value::Object(_) => HelperModel::deserialize(v).map(HelperChoice::Model).map_err(D::Error::custom),
            other => Err(D::Error::custom(format!("a helper is \"auto\", \"off\" or {{\"provider\", \"model\"}}, not {other}"))),
        }
    }
}

/// The `capabilities.file_text` setting (§6): `"extract"` (default, also when unset) or `"off"` (`false` too).
pub fn file_text_from_setting(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::String(s)) => !s.trim().eq_ignore_ascii_case("off"),
        Some(serde_json::Value::Bool(b)) => *b,
        _ => true,
    }
}

/// What Malachite itself can provide right now (§2.2; computed by the daemon; global, not per agent; the daemon
/// adjusts `browser` per route before resolving for one agent). `Default` = nothing available.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessServices {
    /// Display name of the search provider `web_search` would use ("Brave Search", "Firecrawl"); None = no key.
    #[serde(default)]
    pub web_search: Option<String>,
    /// `web_fetch` works (no key needed; Firecrawl renders when a key exists).
    #[serde(default)]
    pub web_fetch: bool,
    /// The model that describes images for models that cannot see them (setting or automatic choice; None = off or
    /// nothing available).
    #[serde(default)]
    pub vision_helper: Option<HelperModel>,
    /// The model that transcribes audio for models that cannot hear it.
    #[serde(default)]
    pub audio_helper: Option<HelperModel>,
    /// PDF and office-document text extraction (macOS PDFKit / textutil) is on.
    #[serde(default)]
    pub file_text: bool,
    /// A model with image output that has a usable key (reached by spawning a child agent on it).
    #[serde(default)]
    pub image_maker: Option<HelperModel>,
    /// The sandbox browser (headless Chrome via the shell) is available on this route.
    #[serde(default)]
    pub browser: bool,
    /// The agent may spawn agents (`spawn_agent`).
    #[serde(default)]
    pub spawn: bool,
}

// ─────────────────────────────── what a route carries ─────────────────────────

/// Whether Malachite's request encoder for a provider sends that kind of input (§2.3). Native input needs the model
/// fact AND the route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Carries {
    #[serde(default)]
    pub image: bool,
    /// PDFs.
    #[serde(default)]
    pub file: bool,
    #[serde(default)]
    pub audio: bool,
}

impl Carries {
    /// Does the route carry the input of `c` (`ImageIn`, `FileIn`, `AudioIn`; anything else: false)?
    pub fn takes(self, c: Capability) -> bool {
        match c {
            Capability::ImageIn => self.image,
            Capability::FileIn => self.file,
            Capability::AudioIn => self.audio,
            _ => false,
        }
    }
}

/// What the route to `provider` carries (§2.3). A Hosted slug's API style comes from the provider catalog; a slug
/// without a direct API is treated like the Chat Completions rows.
pub fn carries(provider: &ProviderId) -> Carries {
    const ALL: Carries = Carries { image: true, file: true, audio: true };
    const NO_AUDIO: Carries = Carries { image: true, file: true, audio: false };
    match provider {
        ProviderId::ClaudeCode | ProviderId::OpenAi => NO_AUDIO,
        ProviderId::OpenRouter | ProviderId::Xai | ProviderId::Custom(_) => ALL,
        ProviderId::Hosted(_) => match providers::entry_of(provider).and_then(|e| e.direct.as_ref()).map(|d| d.api).unwrap_or_default() {
            ApiStyle::OpenAiChat | ApiStyle::GeminiGenerateContent => ALL,
            ApiStyle::AnthropicMessages => NO_AUDIO,
        },
    }
}

// ───────────────────────────────── resolution ─────────────────────────────────

/// How one capability is served for an agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resolution {
    /// The model or its backend does it (`via`: the backend tool, "always on", or nothing to say).
    Native {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    /// `tool` is the Malachite tool the agent uses; `via` says who does the work ("Brave Search",
    /// "Gemini 3.5 Flash (Google Vertex) (vision helper)", "text extracted by Malachite").
    Malachite {
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    /// Nobody can; `fix` says what would change that, when anything would.
    Unavailable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fix: Option<String>,
    },
}

impl Resolution {
    pub fn is_native(&self) -> bool { matches!(self, Resolution::Native { .. }) }
    pub fn is_malachite(&self) -> bool { matches!(self, Resolution::Malachite { .. }) }
    pub fn is_unavailable(&self) -> bool { matches!(self, Resolution::Unavailable { .. }) }
    /// Native or provided by Malachite.
    pub fn is_available(&self) -> bool { !self.is_unavailable() }

    /// The Malachite tool, for a Malachite row.
    pub fn tool(&self) -> Option<&str> {
        match self {
            Resolution::Malachite { tool, .. } => Some(tool),
            _ => None,
        }
    }

    pub fn via(&self) -> Option<&str> {
        match self {
            Resolution::Native { via } | Resolution::Malachite { via, .. } => via.as_deref(),
            Resolution::Unavailable { .. } => None,
        }
    }

    pub fn fix(&self) -> Option<&str> {
        match self {
            Resolution::Unavailable { fix } => fix.as_deref(),
            _ => None,
        }
    }

    /// One line for people: "Native (Read)", "Provided by Malachite: web_search (Brave Search)",
    /// "Unavailable: Add a Brave Search or Firecrawl key in Settings → Providers".
    pub fn summary(&self) -> String {
        match self {
            Resolution::Native { via: None } => "Native".into(),
            Resolution::Native { via: Some(v) } => format!("Native ({v})"),
            Resolution::Malachite { tool, via: None } => format!("Provided by Malachite: {tool}"),
            Resolution::Malachite { tool, via: Some(v) } => format!("Provided by Malachite: {tool} ({v})"),
            Resolution::Unavailable { fix: None } => "Unavailable".into(),
            Resolution::Unavailable { fix: Some(f) } => format!("Unavailable: {f}"),
        }
    }
}

/// One capability, resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCap {
    pub cap: Capability,
    pub resolution: Resolution,
    /// Source of the native fact used (None when no fact existed).
    #[serde(default)]
    pub source: Option<FactSource>,
    /// True when the answer rests on an unknown fact taken as yes (tools unknown → assumed).
    #[serde(default)]
    pub assumed: bool,
}

/// Always one item per [`Capability::ALL`], in that order. Deserializing skips items with an unknown `cap` (or a
/// resolution this build cannot read).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ResolvedCapabilities {
    pub items: Vec<ResolvedCap>,
}

impl<'de> Deserialize<'de> for ResolvedCapabilities {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            items: Vec<serde_json::Value>,
        }
        let raw = Raw::deserialize(d)?;
        Ok(ResolvedCapabilities { items: raw.items.into_iter().filter_map(|v| ResolvedCap::deserialize(v).ok()).collect() })
    }
}

/// Fix texts of §2.4 (the UI may match on them, keep them stable).
pub mod fixes {
    pub const NO_TOOLS: &str = "This model cannot use tools";
    pub const VISION_HELPER: &str = "Choose a vision helper in Settings → Models";
    pub const FILE_TEXT: &str = "Turn on PDF text in Settings → Models";
    pub const AUDIO_HELPER: &str = "Choose an audio helper in Settings → Models";
    pub const IMAGE_MODEL_KEY: &str = "Add a key for an image model";
    pub const ALLOW_SPAWNING: &str = "Allow spawning in Settings → Agents";
    pub const SEARCH_KEY: &str = "Add a Brave Search or Firecrawl key in Settings → Providers";
}

/// Who does the work of a file read through `read_file` without a helper model.
pub const FILE_TEXT_VIA: &str = "text extracted by Malachite";
/// Who does the work of the sandbox browser.
pub const BROWSER_VIA: &str = "headless Chrome in the sandbox";
/// Longest [`ResolvedCapabilities::prompt_line`], in characters.
pub const PROMPT_LINE_MAX: usize = 200;

/// Resolve every capability of one model for one agent (§2.4). Pure, no I/O, deterministic.
pub fn resolve(provider: &ProviderId, caps: &ModelCaps, services: &HarnessServices) -> ResolvedCapabilities {
    let facts = model_facts(provider, caps);
    let route = carries(provider);
    let tools_fact = facts.get(Capability::Tools);
    let can_call_tools = tools_fact.is_none_or(|f| f.has);
    let unavailable = |fix: Option<&str>| Resolution::Unavailable { fix: fix.map(str::to_string) };
    let malachite = |tool: &str, via: Option<String>| Resolution::Malachite { tool: tool.to_string(), via };
    let items = Capability::ALL
        .into_iter()
        .map(|cap| {
            let fact = facts.get(cap);
            let has = fact.is_some_and(|f| f.has);
            let native = || Resolution::Native { via: fact.and_then(|f| f.via.clone()) };
            let mut assumed = false;
            let resolution = match cap {
                Capability::Tools => match fact {
                    Some(f) if !f.has => unavailable(None),
                    Some(_) => native(),
                    None => {
                        assumed = true;
                        Resolution::Native { via: None }
                    }
                },
                Capability::ImageIn | Capability::FileIn | Capability::AudioIn if has && route.takes(cap) => native(),
                Capability::ImageIn => match &services.vision_helper {
                    Some(h) => malachite("read_file", Some(format!("{} (vision helper)", h.name()))),
                    None => unavailable(Some(fixes::VISION_HELPER)),
                },
                Capability::FileIn if services.file_text => malachite("read_file", Some(FILE_TEXT_VIA.into())),
                Capability::FileIn => unavailable(Some(fixes::FILE_TEXT)),
                Capability::AudioIn => match &services.audio_helper {
                    Some(h) => malachite("read_file", Some(format!("{} (audio helper)", h.name()))),
                    None => unavailable(Some(fixes::AUDIO_HELPER)),
                },
                _ if has => native(),
                Capability::ImageOut => match (&services.image_maker, services.spawn) {
                    (Some(m), true) => malachite("spawn_agent", Some(m.name().to_string())),
                    (None, _) => unavailable(Some(fixes::IMAGE_MODEL_KEY)),
                    (Some(_), false) => unavailable(Some(fixes::ALLOW_SPAWNING)),
                },
                Capability::AudioOut | Capability::Reasoning | Capability::StructuredOutput => unavailable(None),
                Capability::WebSearch => match &services.web_search {
                    Some(name) => malachite("web_search", Some(name.clone())),
                    None => unavailable(Some(fixes::SEARCH_KEY)),
                },
                Capability::WebFetch if services.web_fetch => malachite("web_fetch", None),
                Capability::WebFetch => unavailable(None),
                Capability::Browser if services.browser => malachite("run_command", Some(BROWSER_VIA.into())),
                Capability::Browser => unavailable(None),
            };
            // Rule 2: a model that cannot call a tool cannot use a Malachite tool either.
            let resolution = if !can_call_tools && resolution.is_malachite() { unavailable(Some(fixes::NO_TOOLS)) } else { resolution };
            ResolvedCap { cap, resolution, source: fact.map(|f| f.source), assumed }
        })
        .collect();
    ResolvedCapabilities { items }
}

/// The capabilities of the prompt line and their short words, in display order.
const LINE_CAPS: [(Capability, &str); 7] = [
    (Capability::ImageIn, "see images"),
    (Capability::FileIn, "read PDFs"),
    (Capability::AudioIn, "hear audio"),
    (Capability::ImageOut, "make images"),
    (Capability::WebSearch, "search the web"),
    (Capability::WebFetch, "read pages"),
    (Capability::Browser, "use a browser"),
];

const BLIND_TAIL: &str = " Never describe an image nobody looked at.";
const NO_TOOLS_LINE: &str = "- You have no tools: answer with text or the file you make.";

/// How much the prompt line says in parentheses (it falls back to less when it would pass [`PROMPT_LINE_MAX`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detail {
    /// Tools, and who searches the web.
    Full,
    /// Tools only.
    Tools,
    /// Only the tools whose name does not say what they do (`read_file` for images, `run_command` for the browser)
    /// and the backend's own tools.
    Key,
    /// Words only.
    Bare,
}

/// Malachite tools named after what they do: the shortest line leaves them out.
fn self_evident(tool: &str) -> bool { matches!(tool, "web_search" | "web_fetch" | "spawn_agent") }

/// A backend tool name ("Read", "WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

/// How an external agent (Claude Code) calls a Malachite tool: through the `malachite` MCP server, except that it
/// runs commands with its own Bash.
fn external_tool(tool: &str) -> String {
    match tool {
        "run_command" => "Bash".to_string(),
        t => format!("mcp__malachite__{t}"),
    }
}

impl ResolvedCapabilities {
    pub fn get(&self, c: Capability) -> Option<&ResolvedCap> { self.items.iter().find(|i| i.cap == c) }

    pub fn is_native(&self, c: Capability) -> bool { self.get(c).is_some_and(|i| i.resolution.is_native()) }

    /// Native or provided by Malachite.
    pub fn is_available(&self, c: Capability) -> bool { self.get(c).is_some_and(|i| i.resolution.is_available()) }

    /// The model cannot call tools at all (Tools resolved Unavailable).
    pub fn no_tools(&self) -> bool { self.get(Capability::Tools).is_some_and(|i| i.resolution.is_unavailable()) }

    /// Malachite tools NOT to offer because the capability is native: `web_search` when WebSearch is Native,
    /// `web_fetch` when WebFetch is Native. Sorted, deduplicated.
    pub fn suppressed_tools(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.is_native(Capability::WebSearch) {
            v.push("web_search");
        }
        if self.is_native(Capability::WebFetch) {
            v.push("web_fetch");
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The agent's capability line (§4): one line, about 30 tokens, at most [`PROMPT_LINE_MAX`] characters,
    /// byte-identical for the same input (it is part of the cached prompt prefix). `external`: the agent is Claude
    /// Code (Malachite tools are named `mcp__malachite__<tool>`). Empty when there is nothing to say.
    ///
    /// `- Can: see images, read PDFs (read_file); search the web (web_search, Brave Search); read pages (web_fetch). Cannot: hear audio, make images.`
    pub fn prompt_line(&self, external: bool) -> String {
        let blind = self.get(Capability::ImageIn).is_some_and(|i| i.resolution.is_unavailable());
        let tail = if blind { BLIND_TAIL } else { "" };
        if self.no_tools() {
            return format!("{NO_TOOLS_LINE}{tail}");
        }
        let mut line = String::new();
        for detail in [Detail::Full, Detail::Tools, Detail::Key, Detail::Bare] {
            line = self.render_line(external, detail, tail);
            if line.chars().count() <= PROMPT_LINE_MAX {
                return line;
            }
        }
        // Never reached with the fixed words above; a hard cap all the same.
        line.chars().take(PROMPT_LINE_MAX).collect()
    }

    fn render_line(&self, external: bool, detail: Detail, tail: &str) -> String {
        // Consecutive "can" items that share a parenthesis are listed together: "see images, read PDFs (read_file)".
        let mut can: Vec<(Option<String>, Vec<&str>)> = Vec::new();
        let mut cannot: Vec<&str> = Vec::new();
        for (cap, words) in LINE_CAPS {
            let Some(item) = self.get(cap) else { continue };
            let paren = match &item.resolution {
                Resolution::Unavailable { .. } => {
                    cannot.push(words);
                    continue;
                }
                Resolution::Native { via } => via.as_deref().filter(|v| is_tool_name(v)).map(str::to_string),
                Resolution::Malachite { tool, .. } if detail == Detail::Key && self_evident(tool) => None,
                Resolution::Malachite { tool, via } => {
                    let tool = if external { external_tool(tool) } else { tool.clone() };
                    Some(match via {
                        Some(v) if detail == Detail::Full && cap == Capability::WebSearch => format!("{tool}, {v}"),
                        _ => tool,
                    })
                }
            };
            let paren = if detail == Detail::Bare { None } else { paren };
            match can.last_mut() {
                Some((p, list)) if *p == paren => list.push(words),
                _ => can.push((paren, vec![words])),
            }
        }
        if can.is_empty() && cannot.is_empty() {
            return String::new();
        }
        let mut s = String::from("-");
        if !can.is_empty() {
            let groups: Vec<String> = can
                .iter()
                .map(|(paren, list)| match paren {
                    Some(p) => format!("{} ({p})", list.join(", ")),
                    None => list.join(", "),
                })
                .collect();
            s.push_str(" Can: ");
            s.push_str(&groups.join("; "));
            s.push('.');
        }
        if !cannot.is_empty() {
            s.push_str(" Cannot: ");
            s.push_str(&cannot.join(", "));
            s.push('.');
        }
        s.push_str(tail);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_round_trip_and_match_serde() {
        for c in Capability::ALL {
            assert_eq!(Capability::from_slug(c.slug()), Some(c));
            assert_eq!(serde_json::to_value(c).unwrap(), serde_json::json!(c.slug()));
            assert!(!c.label().is_empty());
        }
        assert_eq!(Capability::from_slug("teleport"), None);
        let mut sorted = Capability::ALL;
        sorted.sort();
        assert_eq!(sorted, Capability::ALL, "Ord follows the display order");
        assert_eq!(Capability::WebFetch.group(), CapGroup::Web);
    }

    #[test]
    fn stronger_sources_win_and_equal_sources_take_the_new_fact() {
        let mut f = NativeFacts::new();
        f.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        f.set(Capability::WebSearch, NativeFact::no(FactSource::Catalog));
        assert_eq!(f.has(Capability::WebSearch), Some(true), "the backend outranks the catalog");
        f.set(Capability::ImageIn, NativeFact::yes(FactSource::Catalog));
        f.set(Capability::ImageIn, NativeFact::no(FactSource::Catalog));
        assert_eq!(f.has(Capability::ImageIn), Some(false), "equal source: the new one wins");
        f.set(Capability::ImageIn, NativeFact::yes(FactSource::Override));
        assert_eq!(f.has(Capability::ImageIn), Some(true));
        f.set(Capability::ImageIn, NativeFact::no(FactSource::Heuristic));
        assert_eq!(f.has(Capability::ImageIn), Some(true), "a guess never beats a table");
    }

    #[test]
    fn helper_choice_reads_every_form() {
        let read = |v: serde_json::Value| serde_json::from_value::<HelperChoice>(v);
        assert_eq!(read(serde_json::json!("auto")).unwrap(), HelperChoice::Auto);
        assert_eq!(read(serde_json::json!(" Off ")).unwrap(), HelperChoice::Off);
        assert_eq!(read(serde_json::Value::Null).unwrap(), HelperChoice::Auto);
        let m = read(serde_json::json!({"provider": {"type": "hosted", "name": "google-vertex"}, "model": "gemini-3.5-flash"})).unwrap();
        assert_eq!(m, HelperChoice::Model(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash")));
        let text = read(serde_json::json!({"provider": "hosted:google-vertex", "model": "gemini-3.5-flash"})).unwrap();
        assert_eq!(text, m, "the text form of a provider is accepted too");
        assert!(read(serde_json::json!("sometimes")).is_err());
        assert!(read(serde_json::json!(3)).is_err());
        assert_eq!(HelperChoice::from_setting(Some(&serde_json::json!(3))), HelperChoice::Auto, "unreadable is Auto");
        assert_eq!(HelperChoice::from_setting(None), HelperChoice::Auto);
        for c in [HelperChoice::Auto, HelperChoice::Off, m] {
            assert_eq!(read(serde_json::to_value(&c).unwrap()).unwrap(), c);
        }
        assert_eq!(serde_json::to_value(HelperChoice::Off).unwrap(), serde_json::json!("off"));
    }

    #[test]
    fn file_text_is_on_unless_turned_off() {
        assert!(file_text_from_setting(None));
        assert!(file_text_from_setting(Some(&serde_json::json!("extract"))));
        assert!(!file_text_from_setting(Some(&serde_json::json!("off"))));
        assert!(!file_text_from_setting(Some(&serde_json::json!(false))));
    }

    #[test]
    fn routes_carry_what_their_encoders_send() {
        assert_eq!(carries(&ProviderId::ClaudeCode), Carries { image: true, file: true, audio: false });
        assert_eq!(carries(&ProviderId::OpenAi), Carries { image: true, file: true, audio: false });
        assert_eq!(carries(&ProviderId::Custom("mock".into())), Carries { image: true, file: true, audio: true });
        assert!(!carries(&ProviderId::Hosted("anthropic".into())).audio, "the Messages API takes no audio");
        assert!(carries(&ProviderId::Hosted("google-vertex".into())).audio);
        assert!(carries(&ProviderId::Hosted("z-ai".into())).audio);
    }
}
