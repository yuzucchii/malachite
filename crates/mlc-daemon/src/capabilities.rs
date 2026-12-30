//! Capabilities per model, the daemon's side (docs/specs/capabilities.md §2.2, §3, §6, §7, §8).
//!
//! * [`services`]: what Malachite can provide right now ([`HarnessServices`]): web search and page reading, the
//!   vision and audio helpers, PDF text, an image model reached by spawning, the sandbox browser, spawning.
//! * [`helper`]: the vision or audio helper (the setting, or the automatic choice of §6).
//! * [`for_agent`] / [`for_agent_with`]: one agent's [`ResolvedCapabilities`]: its model's facts as its route sees
//!   them (Claude Code's built-in tools, minus the ones its session is started without), the services with the
//!   agent's own adjustments (the browser only where the shell has it, spawning only when it may), then
//!   [`capability::resolve`]. `tuning::effective` puts it in every turn's `EffectiveTuning`.
//! * [`resolve_request`] answers `Request::ResolveCapabilities`.
//! * [`suppressed`]: the Malachite tools an agent is not offered because its model or backend does that itself
//!   (native wins, §8). `ListTools` and `InvokeTool` follow it.
//! * [`media_out`], [`tools_fact`]: what the Chordinator's status and spawning read about a model.
//! * [`check_setting`]: a value of one of the settings of §6 that would not be read as meant is refused, and so is a
//!   helper its provider's list says cannot do the job ([`helper`] does not use a stored one either).
//!
//! Model lists come from the cache of `crate::tuning`. Nothing here waits on a slow provider for longer than
//! [`WAIT`]: what is known by then is the answer, and the fetch goes on in the background for the next one.

use crate::core::{Core, RpcResult};
use mlc_agent::AgentCtx;
use mlc_protocol::capability::{self, Capability, FactSource, HarnessServices, HelperChoice, HelperModel, NativeFact, NativeFacts, Resolution, ResolvedCapabilities};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use serde::Deserialize;
use serde_json::Value;
use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Longest wait for model lists: `HarnessServices` answers in less than 3 s even with a provider down.
pub(crate) const WAIT: Duration = Duration::from_millis(2000);

/// PDF text is extracted with macOS PDFKit through JavaScript for Automation (§5).
const OSASCRIPT: &str = "/usr/bin/osascript";

/// The direct Google providers whose Flash models the automatic helper prefers (fast, cheap, they see and hear), the
/// Google sign-in first (gemini.md §5, G11), then the two key rows.
const GOOGLE_DIRECT: [&str; 3] = ["google-cloud", "google-vertex", "google-ai-studio"];

const BRAVE_SLUG: &str = "brave-search";
const FIRECRAWL_SLUG: &str = "firecrawl";
/// The cloud Firecrawl service refuses a call without a key.
const FIRECRAWL_CLOUD_HOST: &str = "api.firecrawl.dev";

/// Longest model id a helper setting may name.
const MAX_MODEL_ID: usize = 200;

fn setting(core: &Core, key: &str) -> Option<Value> { core.store.get_setting(key).ok().flatten() }

// ─────────────────────────────── helpers ───────────────────────────────

/// Which helper: one that describes images, or one that transcribes audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HelperKind {
    Vision,
    Audio,
}

impl HelperKind {
    fn setting(self) -> &'static str {
        match self {
            HelperKind::Vision => settings::VISION_HELPER,
            HelperKind::Audio => settings::AUDIO_HELPER,
        }
    }

    /// What the helper reads natively.
    pub(crate) fn capability(self) -> Capability {
        match self {
            HelperKind::Vision => Capability::ImageIn,
            HelperKind::Audio => Capability::AudioIn,
        }
    }

    /// "vision helper" / "audio helper".
    pub(crate) fn label(self) -> &'static str {
        match self {
            HelperKind::Vision => "vision helper",
            HelperKind::Audio => "audio helper",
        }
    }

    /// What the helper must do itself: "see images" / "hear audio".
    fn can(self) -> &'static str {
        match self {
            HelperKind::Vision => "see images",
            HelperKind::Audio => "hear audio",
        }
    }

    /// What it does for the agents: "describe images" / "transcribe audio".
    fn job(self) -> &'static str {
        match self {
            HelperKind::Vision => "describe images",
            HelperKind::Audio => "transcribe audio",
        }
    }
}

fn helper_choice(core: &Core, kind: HelperKind) -> HelperChoice { HelperChoice::from_setting(setting(core, kind.setting()).as_ref()) }

/// The `vision` (or audio) helper the perception service asks: the model of the setting when its provider can be
/// used now and its list does not say it cannot do the job, nothing when it is off, else the automatic choice of §6.
/// `None`: there is none.
pub(crate) async fn helper(core: &Arc<Core>, kind: HelperKind) -> Option<HelperModel> {
    match helper_choice(core, kind) {
        HelperChoice::Off => None,
        HelperChoice::Model(m) => {
            if !usable_provider(core, &m.provider) {
                return None;
            }
            let list = crate::tuning::models_within(core, &m.provider, WAIT).await;
            chosen(m, list.iter().flat_map(|l| l.iter()), kind)
        }
        HelperChoice::Auto => auto_helper(Known::gather(core).await.models(), kind),
    }
}

/// The models of every provider Malachite can use right now, as far as they are known within [`WAIT`].
struct Known {
    usable: Vec<ProviderId>,
    lists: Vec<Arc<Vec<ModelInfo>>>,
    /// OpenRouter said this account may not use closed-weight models ([`CLOSED_WEIGHT_REFUSED`]).
    closed_refused: bool,
}

/// Set (to the time it was seen) when OpenRouter refused the account every closed-weight model: automatic helper
/// choices then skip OpenRouter's Anthropic, Google and OpenAI models instead of picking one that always fails.
/// Removing the setting (`mlc setting openrouter.closed_weight_refused null`) tries them again.
pub(crate) const CLOSED_WEIGHT_REFUSED: &str = "openrouter.closed_weight_refused";

/// What OpenRouter's refusal reads like in a failed turn (mlc-providers' plain sentence).
pub(crate) const CLOSED_WEIGHT_MARK: &str = "restricted this account from closed-weight models";

/// An OpenRouter model of a closed-weight lab.
fn closed_weight_on_openrouter(m: &ModelInfo) -> bool {
    m.provider == ProviderId::OpenRouter && ["anthropic/", "google/", "openai/"].iter().any(|p| m.id.starts_with(p))
}

impl Known {
    async fn gather(core: &Arc<Core>) -> Known {
        let usable = usable_providers(core);
        let lists = futures::future::join_all(usable.iter().map(|p| crate::tuning::models_within(core, p, WAIT))).await;
        let closed_refused = setting(core, CLOSED_WEIGHT_REFUSED).is_some_and(|v| !v.is_null());
        Known { usable, lists: lists.into_iter().flatten().collect(), closed_refused }
    }

    fn models(&self) -> impl Iterator<Item = &ModelInfo> {
        self.lists.iter().flat_map(|l| l.iter()).filter(|m| !(self.closed_refused && closed_weight_on_openrouter(m)))
    }

    /// The image maker of the setting `helpers.image_maker` (autonomy.md §8.4): the chosen model when its provider can
    /// be used now and its list does not say it makes no images, nothing when it is off, else the automatic choice.
    fn image_maker(&self, core: &Core) -> Option<HelperModel> {
        match HelperChoice::from_setting(setting(core, settings::IMAGE_MAKER).as_ref()) {
            HelperChoice::Off => None,
            HelperChoice::Model(m) if self.usable.contains(&m.provider) => chosen_image_maker(m, self.models()),
            HelperChoice::Model(_) => None,
            HelperChoice::Auto => image_maker(self.models()),
        }
    }

    fn helper(&self, core: &Core, kind: HelperKind) -> Option<HelperModel> {
        match helper_choice(core, kind) {
            HelperChoice::Off => None,
            HelperChoice::Model(m) if self.usable.contains(&m.provider) => chosen(m, self.models(), kind),
            HelperChoice::Model(_) => None,
            HelperChoice::Auto => auto_helper(self.models(), kind),
        }
    }
}

/// Providers whose backend Malachite can use now (a key or a sign-in, the `claude` CLI installed), sorted.
fn usable_providers(core: &Core) -> Vec<ProviderId> {
    let mut v: Vec<ProviderId> = core.backends.read().keys().cloned().collect();
    v.retain(|p| usable(core, p));
    v.sort_by_cached_key(|p| p.to_string());
    v
}

/// Malachite can use `p` now (a key or a sign-in, the `claude` CLI installed).
pub(crate) fn usable_provider(core: &Core, p: &ProviderId) -> bool { core.backends.read().contains_key(p) && usable(core, p) }

pub(crate) fn usable(core: &Core, p: &ProviderId) -> bool {
    match p {
        ProviderId::ClaudeCode => core.cfg.claude_binary.clone().or_else(mlc_claude_code::backend::locate_claude).is_some_and(|b| b.is_file()),
        // A custom endpoint is set up by the person (some need no key); the mock is always there.
        ProviderId::Custom(_) => true,
        // The ADK row: the Google sign-in and the installed runtime (gemini.md §9).
        p if crate::adk::is_adk(p) => matches!(crate::adk::auth_state(&core.cfg, &core.auth), AuthState::SignedIn { .. }),
        p if p.is_grok_cli() => crate::grok::usable(),
        _ => matches!(core.auth.status_of(p).state, AuthState::SignedIn { .. }) || core.auth.key_slots(p).has_key(),
    }
}

/// The entry of its provider's list a chosen model names (the id, in any case).
fn listed<'a>(m: &HelperModel, models: impl Iterator<Item = &'a ModelInfo>) -> Option<&'a ModelInfo> {
    let id = m.model.trim();
    models.filter(|x| x.provider == m.provider).find(|x| x.id == id || x.id.eq_ignore_ascii_case(id))
}

/// Why a listed model cannot be the helper of `kind` ("Gemini Image cannot hear audio itself"): its facts say it
/// cannot read that input itself on its own route (the model, or what its provider's requests carry), or it does not
/// answer in text. `None`: nothing says so (a list without modalities is unknown, and the owner's choice stands).
fn unfit(m: &ModelInfo, kind: HelperKind) -> Option<String> {
    let cap = kind.capability();
    let name = if m.display_name.trim().is_empty() { m.id.as_str() } else { m.display_name.trim() };
    if capability::model_facts(&m.provider, &m.caps).has(cap) == Some(false) || !capability::carries(&m.provider).takes(cap) {
        return Some(format!("{name} cannot {} itself", kind.can()));
    }
    if !writes_text(m) {
        return Some(format!("{name} does not answer in text, so it cannot {}", kind.job()));
    }
    None
}

/// The chosen model, named for people when its provider's list has it. `None` when the list says it cannot do the
/// job (a choice stored before its facts changed): it is no helper, as if its provider could not be used.
fn chosen<'a>(m: HelperModel, models: impl Iterator<Item = &'a ModelInfo>, kind: HelperKind) -> Option<HelperModel> {
    let found = listed(&m, models);
    if let Some(why) = found.and_then(|x| unfit(x, kind)) {
        tracing::debug!("the chosen {} is not used: {why}", kind.label());
        return None;
    }
    let label = match found {
        Some(x) => label_of(x),
        None => format!("{} ({})", m.model.trim(), m.provider.display_name()),
    };
    Some(HelperModel { model: m.model.trim().to_string(), ..m }.with_label(label))
}

/// Why the chosen helper of `kind` is no helper while its provider can be used: its list says it cannot do the job.
pub(crate) async fn chosen_unfit(core: &Arc<Core>, kind: HelperKind) -> Option<String> {
    let HelperChoice::Model(m) = helper_choice(core, kind) else { return None };
    let list = crate::tuning::models_within(core, &m.provider, WAIT).await;
    listed(&m, list.iter().flat_map(|l| l.iter())).and_then(|x| unfit(x, kind))
}

/// "Gemini 3.5 Flash (Google Vertex)".
fn label_of(m: &ModelInfo) -> String {
    let name = if m.display_name.trim().is_empty() { m.id.as_str() } else { m.display_name.trim() };
    format!("{name} ({})", m.provider.display_name())
}

fn helper_model(m: &ModelInfo) -> HelperModel { HelperModel::new(m.provider.clone(), m.id.clone()).with_label(label_of(m)) }

/// A model the automatic choices may pick: not the mock, not a rate-limited `:free` variant, not an ADK or Grok agent (a
/// whole agent process, not a helper; gemini.md §10).
fn automatic(m: &ModelInfo) -> bool {
    m.provider != crate::backends::mock_provider() && !m.id.ends_with(":free") && !crate::adk::is_adk(&m.provider) && !m.provider.is_grok_cli()
}

/// Answers in text (an empty list is unknown, taken as text).
fn writes_text(m: &ModelInfo) -> bool { m.caps.output_modalities.is_empty() || m.caps.output_modalities.iter().any(|o| o.trim().eq_ignore_ascii_case("text")) }

/// Reads `cap` itself on its own route: the fact and the request encoder of its provider (rules 3 and 5 of §2.4).
fn reads_natively(m: &ModelInfo, cap: Capability) -> bool {
    capability::model_facts(&m.provider, &m.caps).has(cap) == Some(true) && capability::carries(&m.provider).takes(cap)
}

/// Preference of §6 and gemini.md §5 (G11): Google Flash models first (on the Google sign-in, then on a Google key,
/// then through OpenRouter), then OpenRouter, then the other providers, the `claude` CLI last.
fn helper_tier(m: &ModelInfo) -> u8 {
    let flash = m.id.to_ascii_lowercase().contains("flash");
    match &m.provider {
        ProviderId::Hosted(slug) if flash && slug == GOOGLE_DIRECT[0] => 0,
        ProviderId::Hosted(slug) if flash && GOOGLE_DIRECT.contains(&slug.as_str()) => 1,
        ProviderId::OpenRouter if flash && m.id.to_ascii_lowercase().starts_with("google/") => 2,
        ProviderId::OpenRouter => 3,
        ProviderId::ClaudeCode => 5,
        _ => 4,
    }
}

/// USD per million input plus output tokens; unknown (or a router's "variable", which is negative) is the dearest.
fn cost(m: &ModelInfo) -> f64 {
    match m.caps.price.as_ref() {
        Some(ModelPrice { input: Some(i), output, .. }) if *i >= 0.0 && output.is_none_or(|o| o >= 0.0) => i + output.unwrap_or(0.0),
        _ => f64::INFINITY,
    }
}

/// Within one price, the cheaper family of a provider that lists none (the `claude` CLI).
fn family(m: &ModelInfo) -> u8 {
    let id = m.id.to_ascii_lowercase();
    if id.contains("haiku") || id.contains("lite") || id.contains("mini") {
        0
    } else if id.contains("opus") || id.contains("pro") {
        2
    } else {
        1
    }
}

/// The same lists give the same order, whatever order they came in.
fn tie_break(a: &ModelInfo, b: &ModelInfo) -> Ordering {
    family(a).cmp(&family(b)).then_with(|| a.provider.to_string().cmp(&b.provider.to_string())).then_with(|| a.id.cmp(&b.id))
}

/// The automatic helper (§6): among the models that read `kind` natively on their own route and answer in text
/// without making media, the first by [`helper_tier`], then price, then name. Deterministic.
fn auto_helper<'a>(models: impl Iterator<Item = &'a ModelInfo>, kind: HelperKind) -> Option<HelperModel> {
    let cap = kind.capability();
    models
        .filter(|m| automatic(m) && writes_text(m) && media_out(m).is_empty() && reads_natively(m, cap))
        .min_by(|a, b| helper_tier(a).cmp(&helper_tier(b)).then_with(|| cost(a).total_cmp(&cost(b))).then_with(|| tie_break(a, b)))
        .map(helper_model)
}

/// The model that makes images (reached by spawning an agent on it): the route of [`helper_tier`] first (a Google
/// model on the owner's Google sign-in, then on a Google key, before the same model through OpenRouter, which may
/// refuse Google models on the owner's account), then the cheapest.
fn image_maker<'a>(models: impl Iterator<Item = &'a ModelInfo>) -> Option<HelperModel> {
    models
        .filter(|m| automatic(m) && capability::model_facts(&m.provider, &m.caps).has(Capability::ImageOut) == Some(true))
        .min_by(|a, b| helper_tier(a).cmp(&helper_tier(b)).then_with(|| cost(a).total_cmp(&cost(b))).then_with(|| tie_break(a, b)))
        .map(helper_model)
}

/// Why a listed model cannot be the image maker: its facts say it makes no images. `None`: nothing says so.
fn unfit_image_maker(m: &ModelInfo) -> Option<String> {
    let name = if m.display_name.trim().is_empty() { m.id.as_str() } else { m.display_name.trim() };
    (capability::model_facts(&m.provider, &m.caps).has(Capability::ImageOut) != Some(true)).then(|| format!("{name} does not make images"))
}

/// The owner's image maker, named for people when its provider's list has it; `None` when the list says it makes no
/// images (a choice stored before its facts changed).
fn chosen_image_maker<'a>(m: HelperModel, models: impl Iterator<Item = &'a ModelInfo>) -> Option<HelperModel> {
    let found = listed(&m, models);
    if let Some(why) = found.and_then(unfit_image_maker) {
        tracing::debug!("the chosen image maker is not used: {why}");
        return None;
    }
    let label = match found {
        Some(x) => label_of(x),
        None => format!("{} ({})", m.model.trim(), m.provider.display_name()),
    };
    Some(HelperModel { model: m.model.trim().to_string(), ..m }.with_label(label))
}

// ───────────────────────────── what a model is ─────────────────────────────

/// The media a model makes (`"image"`, `"audio"`, `"video"`) from its facts; video from its output list, no
/// capability has it. Empty for a model that makes text only.
pub(crate) fn media_out(m: &ModelInfo) -> Vec<&'static str> {
    let facts = capability::model_facts(&m.provider, &m.caps);
    let mut kinds = Vec::new();
    if facts.has(Capability::ImageOut) == Some(true) {
        kinds.push("image");
    }
    if facts.has(Capability::AudioOut) == Some(true) {
        kinds.push("audio");
    }
    if m.caps.output_modalities.iter().any(|o| o.trim().eq_ignore_ascii_case("video")) {
        kinds.push("video");
    }
    kinds
}

/// The model's Tools fact: `Some(false)` when it cannot call tools, `None` when nobody says.
pub(crate) fn tools_fact(m: &ModelInfo) -> Option<bool> { capability::model_facts(&m.provider, &m.caps).has(Capability::Tools) }

// ───────────────────────────── services ─────────────────────────────

/// What Malachite can provide right now (§2.2). Global: [`for_agent`] adjusts it for one agent.
pub(crate) async fn services(core: &Arc<Core>) -> HarnessServices {
    let mut s = base_services(core);
    let known = Known::gather(core).await;
    s.vision_helper = known.helper(core, HelperKind::Vision);
    s.audio_helper = known.helper(core, HelperKind::Audio);
    s.image_maker = known.image_maker(core);
    s
}

/// Everything but the models: settings and keys only.
fn base_services(core: &Core) -> HarnessServices {
    let web = crate::search::avail(core);
    HarnessServices {
        web_search: web.search.then(|| search_name(core).to_string()),
        web_fetch: web.fetch,
        file_text: capability::file_text_from_setting(setting(core, settings::FILE_TEXT).as_ref()) && Path::new(OSASCRIPT).is_file(),
        // The headless shell of the chat loop's sandboxed `bash` (mlc-policy `browsers`); [`route_services`] takes it
        // away where there is no such shell.
        browser: true,
        spawn: crate::pragma::spawn_on(core),
        ..Default::default()
    }
}

/// The search provider `web_search` tries first, in the order of `crate::search`: Brave, unless `search.provider`
/// asks for Firecrawl and Firecrawl can be used. Only called when search works at all.
fn search_name(core: &Core) -> &'static str {
    let brave = core.auth.key_slots(&ProviderId::Hosted(BRAVE_SLUG.into())).has_key();
    let wants_firecrawl = matches!(setting(core, settings::SEARCH_PROVIDER), Some(Value::String(s)) if s.trim().eq_ignore_ascii_case(FIRECRAWL_SLUG));
    if !brave || (wants_firecrawl && firecrawl_usable(core)) { "Firecrawl" } else { "Brave Search" }
}

/// Firecrawl works with a key, or without one at a self-hosted address (not the cloud service), as in `crate::search`.
fn firecrawl_usable(core: &Core) -> bool {
    core.auth.key_slots(&ProviderId::Hosted(FIRECRAWL_SLUG.into())).has_key()
        || matches!(setting(core, &crate::backends::base_url_setting(FIRECRAWL_SLUG)), Some(Value::String(s)) if !s.trim().is_empty() && !host_of(&s).eq_ignore_ascii_case(FIRECRAWL_CLOUD_HOST))
}

/// The host of a base URL (`https://user@Host:8443/x` → `Host`).
fn host_of(url: &str) -> &str {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    }
    .trim()
}

// ───────────────────────────── one agent ─────────────────────────────

/// What resolving for one agent adds to the model (§7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Route {
    /// The built-in Chordinator: its Claude Code session is started without Read, WebSearch, WebFetch and the rest
    /// of Claude Code's own tools, and it has no shell.
    coordinator: bool,
    /// The agent may spawn agents now (`None`: no agent, the global switch decides).
    may_spawn: Option<bool>,
}

impl Route {
    fn of(info: &AgentInfo, may_spawn: Option<bool>) -> Route { Route { coordinator: mlc_agent::prompt::is_coordinator(&AgentCtx::from_info(info)), may_spawn } }
}

/// The model's caps as its route sees them: Claude Code's built-in tools where its list entry says nothing (any id
/// may be typed), minus the facts of tools its session is started without.
fn route_caps(provider: &ProviderId, model_id: &str, model: Option<&ModelInfo>, route: &Route) -> ModelCaps {
    let mut caps = match model {
        Some(m) => m.caps.clone(),
        None if *provider == ProviderId::ClaudeCode => mlc_claude_code::backend::model_caps(model_id),
        None => ModelCaps::default(),
    };
    if *provider == ProviderId::ClaudeCode {
        // Claude Code's built-in tools that do a capability natively (§3, source Backend).
        for (cap, tool) in mlc_claude_code::backend::NATIVE_TOOLS {
            if caps.native.get(cap).is_none() {
                caps.native.set(cap, NativeFact::yes(FactSource::Backend).with_via(tool));
            }
        }
        if route.coordinator {
            drop_disallowed(&mut caps.native, mlc_agent::prompt::COORDINATOR_DISALLOWED_CLAUDE_TOOLS);
        }
    }
    caps
}

/// A Backend fact whose tool the session is started without is gone (§3). PDFs and the web reach Claude Code only
/// through those tools, so the session has them no more; images still arrive in the message itself.
fn drop_disallowed(native: &mut NativeFacts, disallowed: &[&str]) {
    let gone: Vec<Capability> = native
        .iter()
        .filter(|(_, f)| f.source == FactSource::Backend && f.via.as_deref().is_some_and(|v| disallowed.contains(&v)))
        .map(|(c, _)| c)
        .collect();
    for c in gone {
        native.remove(c);
        if c != Capability::ImageIn {
            native.set(c, NativeFact::no(FactSource::Backend));
        }
    }
}

/// The services as one route has them: the sandbox browser only where the chat loop's shell runs (Claude Code's
/// Bash runs elsewhere, the Chordinator has no shell); spawning only when the agent may.
fn route_services(mut s: HarnessServices, provider: &ProviderId, route: &Route) -> HarnessServices {
    s.browser = s.browser && *provider != ProviderId::ClaudeCode && !route.coordinator;
    if let Some(may) = route.may_spawn {
        s.spawn = may;
    }
    s
}

/// Of the Malachite tools the resolver names, the ones the Chordinator is offered (`mlc_agent`'s coordinator set:
/// rooms, memory, its own tools and spawning; spawning only when it may, which the services already say).
const COORDINATOR_MALACHITE: [&str; 1] = ["spawn_agent"];

/// The inputs a helper serves on delivery: an attachment is described, transcribed or turned into text in the message
/// itself, so they work for an agent that cannot call `read_file`.
const ON_DELIVERY: [Capability; 3] = [Capability::ImageIn, Capability::FileIn, Capability::AudioIn];

fn resolve_route(services: &HarnessServices, provider: &ProviderId, model_id: &str, model: Option<&ModelInfo>, route: &Route) -> ResolvedCapabilities {
    let caps = route_caps(provider, model_id, model, route);
    let mut resolved = capability::resolve(provider, &caps, &route_services(services.clone(), provider, route));
    if route.coordinator {
        // The Chordinator is offered no web or file tools: a route through one it does not have is no route.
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

/// One agent's capabilities (§2.4 with the adjustments of §7).
#[allow(dead_code)] // for callers that have nothing but the agent (the CLI, the UI and the turn go through the requests or tuning)
pub(crate) async fn for_agent(core: &Arc<Core>, info: &AgentInfo) -> ResolvedCapabilities {
    let (model, services) = tokio::join!(crate::tuning::model_info(core, &info.spec.provider, &info.spec.model), services(core));
    for_agent_with(&services, info, model.as_ref(), crate::tuning::may_spawn(core, info))
}

/// [`for_agent`] for a caller that has the services, the model and the spawn answer already (`tuning::effective`
/// fetches the services while it looks the model up).
pub(crate) fn for_agent_with(services: &HarnessServices, info: &AgentInfo, model: Option<&ModelInfo>, may_spawn: bool) -> ResolvedCapabilities {
    resolve_route(services, &info.spec.provider, &info.spec.model, model, &Route::of(info, Some(may_spawn)))
}

/// `Request::ResolveCapabilities`: `model` of `provider`, for `agent` when one is named (its adjustments apply to
/// the model asked about, so the UI can show what a change of model would give). An empty model with an agent of
/// the same provider is the agent's own.
pub(crate) async fn resolve_request(core: &Arc<Core>, provider: ProviderId, model: String, agent: Option<AgentId>) -> RpcResult<ResolvedCapabilities> {
    let (route, model) = match agent {
        Some(id) => {
            let info = core.agent_info(id)?;
            let model = if model.trim().is_empty() && info.spec.provider == provider { info.spec.model.clone() } else { model };
            (Route::of(&info, Some(crate::tuning::may_spawn(core, &info))), model)
        }
        None => (Route::default(), model),
    };
    let model = model.trim().to_string();
    let (services, info) = tokio::join!(services(core), crate::tuning::model_info_within(core, &provider, &model, WAIT));
    Ok(resolve_route(&services, &provider, &model, info.as_ref(), &route))
}

// ───────────────────────────── native wins (§8) ─────────────────────────────

/// A Malachite tool an agent is not offered because its model or backend does that itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Suppressed {
    pub(crate) tool: &'static str,
    /// The native tool that does it instead ("WebSearch"), when the facts name one.
    pub(crate) native: Option<String>,
}

impl Suppressed {
    /// The answer to a call of the tool: why not, and what to use.
    fn refusal(&self) -> String {
        let what = match self.tool {
            "web_search" => "searches the web",
            "web_fetch" => "reads web pages",
            _ => "does this",
        };
        match &self.native {
            Some(n) => format!("`{}` is not offered to this agent: its model {what} itself. Use your own {n} tool instead.", self.tool),
            None => format!("`{}` is not offered to this agent: its model {what} itself. Use your own tools instead.", self.tool),
        }
    }
}

fn suppressed_of(r: &ResolvedCapabilities) -> Vec<Suppressed> {
    r.suppressed_tools()
        .into_iter()
        .map(|tool| {
            let cap = match tool {
                "web_search" => Some(Capability::WebSearch),
                "web_fetch" => Some(Capability::WebFetch),
                _ => None,
            };
            let native = cap.and_then(|c| r.get(c)).and_then(|i| i.resolution.via()).map(str::to_string);
            Suppressed { tool, native }
        })
        .collect()
}

/// The Malachite tools that give way to a native one: web search and page reading.
const SUPPRESSIBLE: [&str; 2] = ["web_search", "web_fetch"];

/// The answer `InvokeTool` gives when `tool` is suppressed for this agent (`None`: it is not).
pub(crate) async fn refusal(core: &Arc<Core>, info: &AgentInfo, tool: &str) -> Option<String> {
    if !SUPPRESSIBLE.contains(&tool) {
        return None;
    }
    suppressed(core, info).await.into_iter().find(|s| s.tool == tool).map(|s| s.refusal())
}

/// The tools `ListTools` leaves out for this agent and `InvokeTool` refuses. Cheap: only the agent's model is looked
/// up (a cached list, [`WAIT`] at most); native rows do not depend on the services.
pub(crate) async fn suppressed(core: &Arc<Core>, info: &AgentInfo) -> Vec<Suppressed> {
    let model = crate::tuning::model_info_within(core, &info.spec.provider, &info.spec.model, WAIT).await;
    let resolved = resolve_route(&HarnessServices::default(), &info.spec.provider, &info.spec.model, model.as_ref(), &Route::of(info, None));
    suppressed_of(&resolved)
}

// ───────────────────────────── settings ─────────────────────────────

/// Refuse a value of a setting of §6 that would not be read as meant (it would silently become the default), and a
/// helper its provider's list says cannot do the job ("Gemini Image cannot hear audio itself: choose a model that
/// can"). A model the list does not have, or a provider not known yet, is the owner's choice. Every other key is `Ok`.
pub(crate) async fn check_setting(core: &Arc<Core>, key: &str, value: &Value) -> Result<(), String> {
    check_shape(key, value)?;
    let kind = match key {
        settings::VISION_HELPER => Some(HelperKind::Vision),
        settings::AUDIO_HELPER => Some(HelperKind::Audio),
        settings::IMAGE_MAKER => None,
        _ => return Ok(()),
    };
    let Ok(HelperChoice::Model(m)) = HelperChoice::deserialize(value) else { return Ok(()) };
    let list = crate::tuning::models_within(core, &m.provider, WAIT).await;
    let found = listed(&m, list.iter().flat_map(|l| l.iter()));
    let why = match kind {
        Some(kind) => found.and_then(|x| unfit(x, kind)),
        None => found.and_then(unfit_image_maker),
    };
    match why {
        Some(why) => Err(format!("{why}: choose a model that can")),
        None => Ok(()),
    }
}

/// The shape of a value of a setting of §6.
fn check_shape(key: &str, value: &Value) -> Result<(), String> {
    match key {
        settings::VISION_HELPER | settings::AUDIO_HELPER | settings::IMAGE_MAKER => {
            let ok = match HelperChoice::deserialize(value) {
                Ok(HelperChoice::Model(m)) => !m.model.trim().is_empty() && m.model.len() <= MAX_MODEL_ID,
                Ok(_) => true,
                Err(_) => false,
            };
            if ok {
                Ok(())
            } else {
                Err(format!("{key} must be \"auto\", \"off\" or a model: {{\"provider\": \"hosted:google-vertex\", \"model\": \"gemini-3.5-flash\"}}"))
            }
        }
        settings::FILE_TEXT => match value {
            Value::Null | Value::Bool(_) => Ok(()),
            Value::String(s) if matches!(s.trim().to_ascii_lowercase().as_str(), "extract" | "off") => Ok(()),
            _ => Err(format!("{key} must be \"extract\" or \"off\"")),
        },
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capability::{Resolution, fixes};
    use futures::stream::BoxStream;
    use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Instant;

    // ── fixtures ──

    fn hosted(slug: &str) -> ProviderId { ProviderId::Hosted(slug.into()) }

    /// A model that reads `inputs`, writes `outputs`, and costs `price` (input plus output per million tokens).
    fn m(provider: ProviderId, id: &str, inputs: &[&str], outputs: &[&str], price: Option<f64>) -> ModelInfo {
        ModelInfo {
            provider,
            id: id.into(),
            display_name: format!("Name of {id}"),
            context_window: 100_000,
            supports_reasoning: false,
            caps: ModelCaps {
                input_modalities: inputs.iter().map(|s| s.to_string()).collect(),
                output_modalities: outputs.iter().map(|s| s.to_string()).collect(),
                price: price.map(|p| ModelPrice { input: Some(p / 2.0), output: Some(p / 2.0), cache_read: None }),
                ..Default::default()
            },
        }
    }

    const SEES_HEARS: &[&str] = &["text", "image", "audio", "file"];
    const SEES: &[&str] = &["text", "image"];
    const TEXT: &[&str] = &["text"];

    /// Every kind of model the automatic choice must sort through.
    fn market() -> Vec<ModelInfo> {
        vec![
            m(ProviderId::ClaudeCode, "opus", &["text", "image", "file"], TEXT, None),
            m(ProviderId::ClaudeCode, "haiku", &["text", "image", "file"], TEXT, None),
            m(ProviderId::ClaudeCode, "sonnet", &["text", "image", "file"], TEXT, None),
            m(ProviderId::OpenAi, "gpt-9", SEES, TEXT, Some(4.0)),
            m(ProviderId::OpenRouter, "openai/gpt-9-mini", SEES, TEXT, Some(0.5)),
            m(ProviderId::OpenRouter, "meta/llama-vision:free", SEES, TEXT, Some(0.0)),
            m(ProviderId::OpenRouter, "google/gemini-3.5-flash", SEES_HEARS, TEXT, Some(1.0)),
            m(ProviderId::OpenRouter, "google/gemini-3.5-flash-image", SEES, &["text", "image"], Some(0.2)),
            m(hosted("google-vertex"), "gemini-3.1-flash-image", SEES, &["text", "image"], Some(0.1)),
            m(hosted("google-vertex"), "gemini-3.5-flash", SEES_HEARS, TEXT, Some(2.0)),
            m(hosted("google-vertex"), "gemini-3.8-flash", SEES_HEARS, TEXT, Some(3.0)),
            m(hosted("google-ai-studio"), "gemini-3.1-pro", SEES_HEARS, TEXT, Some(9.0)),
            m(crate::backends::mock_provider(), "mock-vision", SEES_HEARS, TEXT, Some(0.0)),
            m(ProviderId::Custom("local".into()), "llava", SEES, TEXT, None),
            m(ProviderId::Custom("local".into()), "blind", TEXT, TEXT, Some(0.0)),
        ]
    }

    fn pick(models: &[ModelInfo], kind: HelperKind) -> Option<String> { auto_helper(models.iter(), kind).map(|h| format!("{}/{}", h.provider, h.model)) }

    fn without(models: &[ModelInfo], gone: impl Fn(&ModelInfo) -> bool) -> Vec<ModelInfo> { models.iter().filter(|x| !gone(x)).cloned().collect() }

    // ── the automatic helpers (§6) ──

    #[test]
    fn auto_prefers_google_flash_then_openrouter_then_the_rest_then_claude() {
        let all = market();
        assert_eq!(pick(&all, HelperKind::Vision).as_deref(), Some("hosted:google-vertex/gemini-3.5-flash"), "the cheaper direct Flash");
        let h = auto_helper(all.iter(), HelperKind::Vision).unwrap();
        assert_eq!(h.label, format!("Name of gemini-3.5-flash ({})", hosted("google-vertex").display_name()));
        let no_direct = without(&all, |x| matches!(&x.provider, ProviderId::Hosted(_)));
        assert_eq!(pick(&no_direct, HelperKind::Vision).as_deref(), Some("openrouter/google/gemini-3.5-flash"), "Flash through OpenRouter, not its image maker");
        let no_google = without(&no_direct, |x| x.id.starts_with("google/"));
        assert_eq!(pick(&no_google, HelperKind::Vision).as_deref(), Some("openrouter/openai/gpt-9-mini"), "OpenRouter, never a :free variant");
        let no_router = without(&no_google, |x| x.provider == ProviderId::OpenRouter);
        assert_eq!(pick(&no_router, HelperKind::Vision).as_deref(), Some("openai/gpt-9"), "a priced model before one without a price");
        let only_claude = without(&no_router, |x| x.provider != ProviderId::ClaudeCode && x.provider != crate::backends::mock_provider());
        assert_eq!(pick(&only_claude, HelperKind::Vision).as_deref(), Some("claude-code/haiku"), "the claude CLI last, its small model first; never the mock");
        assert_eq!(pick(&[], HelperKind::Vision), None);
    }

    #[test]
    fn auto_hearing_needs_a_route_that_carries_audio() {
        let all = market();
        assert_eq!(pick(&all, HelperKind::Audio).as_deref(), Some("hosted:google-vertex/gemini-3.5-flash"));
        // ChatGPT and the claude CLI cannot send audio, whatever the model hears.
        let rest = without(&all, |x| matches!(&x.provider, ProviderId::Hosted(_) | ProviderId::OpenRouter));
        let mut hears_on_chatgpt = rest.clone();
        hears_on_chatgpt.push(m(ProviderId::OpenAi, "gpt-9-audio", SEES_HEARS, TEXT, Some(0.1)));
        hears_on_chatgpt.push(m(ProviderId::ClaudeCode, "haiku-audio", SEES_HEARS, TEXT, None));
        assert_eq!(pick(&hears_on_chatgpt, HelperKind::Audio), None, "{:?}", pick(&hears_on_chatgpt, HelperKind::Audio));
    }

    #[test]
    fn auto_is_the_same_whatever_order_the_lists_come_in() {
        let mut all = market();
        let first = pick(&all, HelperKind::Vision);
        for _ in 0..all.len() {
            all.rotate_left(1);
            assert_eq!(pick(&all, HelperKind::Vision), first);
            all.reverse();
            assert_eq!(pick(&all, HelperKind::Vision), first);
        }
        // Same tier and price: the provider and id decide.
        let twins = vec![
            m(ProviderId::Custom("b".into()), "same", SEES, TEXT, Some(1.0)),
            m(ProviderId::Custom("a".into()), "same", SEES, TEXT, Some(1.0)),
            m(ProviderId::Custom("a".into()), "other", SEES, TEXT, Some(1.0)),
        ];
        assert_eq!(pick(&twins, HelperKind::Vision).as_deref(), Some("custom:a/other"));
    }

    #[test]
    fn the_image_maker_prefers_the_direct_google_route_then_the_cheapest() {
        let all = market();
        let h = image_maker(all.iter()).unwrap();
        assert_eq!((h.provider.clone(), h.model.as_str()), (hosted("google-vertex"), "gemini-3.1-flash-image"));
        assert_eq!(image_maker(without(&all, |x| x.provider == hosted("google-vertex")).iter()).unwrap().model, "google/gemini-3.5-flash-image");
        assert_eq!(image_maker(without(&all, |x| x.caps.output_modalities.iter().any(|o| o == "image")).iter()), None);
        // A cheaper Google image model through OpenRouter (a batch "Lite") still loses to the owner's own Google key.
        let mut cheap_router = all.clone();
        cheap_router.push(m(ProviderId::OpenRouter, "google/gemini-3.1-flash-image-lite-batch", SEES, &["text", "image"], Some(0.01)));
        assert_eq!(image_maker(cheap_router.iter()).unwrap().provider, hosted("google-vertex"));
        // The mock makes nothing for real.
        let mock = [m(crate::backends::mock_provider(), "mock-image", TEXT, &["image"], Some(0.0))];
        assert_eq!(image_maker(mock.iter()), None);
    }

    #[test]
    fn an_account_refused_closed_weight_models_gets_no_openrouter_google_image_maker() {
        let all = without(&market(), |x| x.provider == hosted("google-vertex"));
        let k = |closed_refused| Known { usable: vec![], lists: vec![Arc::new(all.clone())], closed_refused };
        assert_eq!(image_maker(k(false).models()).unwrap().model, "google/gemini-3.5-flash-image");
        let refused = k(true);
        assert!(image_maker(refused.models()).is_none_or(|h| !h.model.starts_with("google/")));
        assert!(refused.models().all(|m| !closed_weight_on_openrouter(m)));
        assert!(refused.models().count() > 0, "open-weight models stay");
    }

    #[test]
    fn the_google_sign_in_comes_before_the_google_keys_before_openrouter() {
        // gemini.md §5 (G11): Flash helpers and image makers go to the signed-in provider first, even when dearer.
        let mut all = market();
        all.push(m(hosted("google-cloud"), "gemini-3.5-flash", SEES_HEARS, TEXT, Some(5.0)));
        all.push(m(hosted("google-cloud"), "gemini-3.1-flash-image", SEES, &["text", "image"], Some(0.4)));
        // An ADK agent is a whole agent process, never a helper.
        all.push(m(hosted("google-adk"), "gemini-3.5-flash", SEES_HEARS, TEXT, Some(0.0)));
        for kind in [HelperKind::Vision, HelperKind::Audio] {
            assert_eq!(pick(&all, kind).as_deref(), Some("hosted:google-cloud/gemini-3.5-flash"), "{kind:?}");
        }
        let img = image_maker(all.iter()).unwrap();
        assert_eq!((img.provider.to_string(), img.model.as_str()), ("hosted:google-cloud".to_string(), "gemini-3.1-flash-image"));
        // Without the sign-in: the key rows, then OpenRouter.
        let keys = without(&all, |x| x.provider == hosted("google-cloud"));
        assert_eq!(pick(&keys, HelperKind::Vision).as_deref(), Some("hosted:google-vertex/gemini-3.5-flash"));
        assert_eq!(image_maker(keys.iter()).unwrap().provider, hosted("google-vertex"));
        let router = without(&keys, |x| matches!(&x.provider, ProviderId::Hosted(s) if s.starts_with("google-vertex") || s == "google-ai-studio"));
        assert_eq!(pick(&router, HelperKind::Vision).as_deref(), Some("openrouter/google/gemini-3.5-flash"));
        assert_eq!(image_maker(router.iter()).unwrap().model, "google/gemini-3.5-flash-image");
        // The tiers themselves.
        let tier = |p: ProviderId, id: &str| helper_tier(&m(p, id, SEES, TEXT, None));
        assert!(tier(hosted("google-cloud"), "gemini-3.5-flash") < tier(hosted("google-vertex"), "gemini-3.5-flash"));
        assert_eq!(tier(hosted("google-vertex"), "gemini-3.5-flash"), tier(hosted("google-ai-studio"), "gemini-3.5-flash"));
        assert!(tier(hosted("google-ai-studio"), "gemini-3.5-flash") < tier(ProviderId::OpenRouter, "google/gemini-3.5-flash"));
        assert!(tier(ProviderId::OpenRouter, "google/gemini-3.5-flash") < tier(ProviderId::OpenRouter, "openai/gpt-9"));
        assert!(tier(ProviderId::OpenRouter, "openai/gpt-9") < tier(hosted("google-cloud"), "gemini-3.1-pro"), "only Flash is preferred");
        assert!(tier(hosted("google-cloud"), "gemini-3.1-pro") < tier(ProviderId::ClaudeCode, "haiku"));
    }

    #[test]
    fn media_and_tools_come_from_the_facts() {
        let mut pic = m(ProviderId::Custom("x".into()), "pic", TEXT, &["image", "text"], None);
        assert_eq!(media_out(&pic), vec!["image"]);
        assert_eq!(tools_fact(&pic), None);
        pic.caps.output_modalities = vec!["video".into()];
        assert_eq!(media_out(&pic), vec!["video"]);
        pic.caps.output_modalities = vec!["Audio".into(), "image".into()];
        assert_eq!(media_out(&pic), vec!["image", "audio"]);
        // A fact from elsewhere (an override, the backend) counts as much as the list.
        let mut text = m(ProviderId::Custom("x".into()), "t", TEXT, TEXT, None);
        assert!(media_out(&text).is_empty());
        text.caps.tools = Some(false);
        assert_eq!(tools_fact(&text), Some(false));
        text.caps.native.set(Capability::ImageOut, NativeFact::yes(FactSource::Override));
        assert_eq!(media_out(&text), vec!["image"]);
    }

    // ── one agent's route ──

    fn web() -> HarnessServices { HarnessServices { web_search: Some("Brave Search".into()), web_fetch: true, browser: true, spawn: true, file_text: true, ..Default::default() } }

    #[test]
    fn claude_code_searches_and_reads_with_its_own_tools() {
        let worker = Route { coordinator: false, may_spawn: Some(true) };
        let r = resolve_route(&web(), &ProviderId::ClaudeCode, "some-new-model", None, &worker);
        for (cap, via) in [(Capability::ImageIn, "Read"), (Capability::FileIn, "Read"), (Capability::WebSearch, "WebSearch"), (Capability::WebFetch, "WebFetch")] {
            assert_eq!(r.get(cap).unwrap().resolution, Resolution::Native { via: Some(via.into()) }, "{cap:?}");
        }
        assert_eq!(r.get(Capability::Browser).unwrap().resolution, Resolution::Unavailable { fix: None }, "its Bash has no sandbox browser");
        let gone = suppressed_of(&r);
        assert_eq!(gone.len(), 2);
        let refusal = |tool: &str| gone.iter().find(|s| s.tool == tool).unwrap().refusal();
        let why = refusal("web_search");
        assert!(why.contains("web_search") && why.contains("searches the web") && why.contains("WebSearch"), "{why}");
        let why = refusal("web_fetch");
        assert!(why.contains("web_fetch") && why.contains("WebFetch"), "{why}");
        // A listed model keeps what its entry says; the built-in tools fill only the gaps.
        let mut listed = m(ProviderId::ClaudeCode, "sonnet", &["text", "image", "file"], TEXT, None);
        listed.caps.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        let r = resolve_route(&web(), &ProviderId::ClaudeCode, "sonnet", Some(&listed), &worker);
        assert!(r.is_native(Capability::WebFetch) && r.is_native(Capability::WebSearch));
    }

    #[test]
    fn the_chordinator_loses_the_tools_its_session_is_started_without() {
        let coordinator = Route { coordinator: true, may_spawn: Some(true) };
        let s = HarnessServices { image_maker: Some(HelperModel::new(hosted("google-vertex"), "gemini-3.1-flash-image")), ..web() };
        let r = resolve_route(&s, &ProviderId::ClaudeCode, "opus", None, &coordinator);
        assert!(!r.is_native(Capability::WebSearch) && !r.is_native(Capability::WebFetch) && !r.is_native(Capability::FileIn));
        assert!(suppressed_of(&r).is_empty(), "nothing it has natively, nothing suppressed");
        // Nor through Malachite: it is offered no web_search, web_fetch or shell.
        for cap in [Capability::WebSearch, Capability::WebFetch, Capability::Browser] {
            assert_eq!(r.get(cap).unwrap().resolution, Resolution::Unavailable { fix: None }, "{cap:?}");
        }
        // Images still reach it in the message, PDFs as their text on delivery, and it makes images through a worker.
        assert!(r.is_native(Capability::ImageIn));
        assert_eq!(r.get(Capability::FileIn).unwrap().resolution.tool(), Some("read_file"));
        assert_eq!(r.get(Capability::ImageOut).unwrap().resolution.tool(), Some("spawn_agent"));
        // A chat-loop Chordinator is offered the same tools.
        let model = m(ProviderId::Custom("x".into()), "plain", TEXT, TEXT, None);
        let r = resolve_route(&s, &model.provider, &model.id, Some(&model), &coordinator);
        assert_eq!(r.get(Capability::WebSearch).unwrap().resolution, Resolution::Unavailable { fix: None });
        assert_eq!(r.get(Capability::FileIn).unwrap().resolution.tool(), Some("read_file"), "a PDF's text comes with the message");
        let mut facts = NativeFacts::new();
        facts.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        facts.set(Capability::ImageIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
        facts.set(Capability::StructuredOutput, NativeFact::yes(FactSource::Override).with_via("Read"));
        drop_disallowed(&mut facts, &["Read", "WebSearch"]);
        assert_eq!(facts.has(Capability::WebSearch), Some(false));
        assert_eq!(facts.has(Capability::ImageIn), None);
        assert_eq!(facts.has(Capability::StructuredOutput), Some(true), "only Backend facts name session tools");
    }

    #[test]
    fn a_chat_model_uses_malachites_tools_and_spawning_follows_the_agent() {
        let s = HarnessServices { image_maker: Some(HelperModel::new(hosted("google-vertex"), "gemini-3.1-flash-image")), ..web() };
        let model = m(ProviderId::Custom("x".into()), "plain", TEXT, TEXT, None);
        let may = Route { coordinator: false, may_spawn: Some(true) };
        let r = resolve_route(&s, &model.provider, &model.id, Some(&model), &may);
        assert_eq!(r.get(Capability::WebSearch).unwrap().resolution.tool(), Some("web_search"));
        assert_eq!(r.get(Capability::Browser).unwrap().resolution.tool(), Some("run_command"));
        assert_eq!(r.get(Capability::ImageOut).unwrap().resolution.tool(), Some("spawn_agent"));
        assert!(suppressed_of(&r).is_empty());
        let may_not = Route { coordinator: false, may_spawn: Some(false) };
        let r = resolve_route(&s, &model.provider, &model.id, Some(&model), &may_not);
        assert_eq!(r.get(Capability::ImageOut).unwrap().resolution.fix(), Some(fixes::ALLOW_SPAWNING));
        let r = resolve_route(&HarnessServices::default(), &model.provider, &model.id, Some(&model), &Route::default());
        assert_eq!(r.get(Capability::WebSearch).unwrap().resolution.fix(), Some(fixes::SEARCH_KEY));
    }

    #[test]
    fn the_cloud_firecrawl_is_known_by_its_host() {
        assert_eq!(host_of("https://API.firecrawl.dev/v2"), "API.firecrawl.dev");
        assert_eq!(host_of("http://me:pw@10.0.0.2:3002"), "10.0.0.2");
        assert_eq!(host_of("http://[::1]:3002/"), "::1");
        assert_eq!(host_of("https://proxy.example/api.firecrawl.dev"), "proxy.example");
    }

    // ── settings ──

    #[test]
    fn helper_and_pdf_settings_are_checked() {
        for v in [json!("auto"), json!("off"), json!("none"), json!(""), Value::Null, json!({"provider": "hosted:google-vertex", "model": "gemini-3.5-flash"}), json!({"provider": "custom:mock", "model": "mock-vision"})] {
            assert_eq!(check_shape(settings::VISION_HELPER, &v), Ok(()), "{v}");
            assert_eq!(check_shape(settings::AUDIO_HELPER, &v), Ok(()), "{v}");
        }
        for v in [json!("sometimes"), json!(3), json!(true), json!({"provider": "hosted:google-vertex"}), json!({"provider": "hosted:google-vertex", "model": "  "}), json!({"provider": "", "model": "x"}), json!({"provider": "custom:mock", "model": "x".repeat(MAX_MODEL_ID + 1)})] {
            let e = check_shape(settings::VISION_HELPER, &v).unwrap_err();
            assert!(e.contains("auto") && e.contains("off"), "{v}: {e}");
        }
        for v in [json!("extract"), json!("off"), json!("OFF"), json!(true), json!(false), Value::Null] {
            assert_eq!(check_shape(settings::FILE_TEXT, &v), Ok(()), "{v}");
        }
        for v in [json!("maybe"), json!(1), json!({})] {
            assert!(check_shape(settings::FILE_TEXT, &v).is_err(), "{v}");
        }
        assert_eq!(check_shape("some.other.key", &json!("anything")), Ok(()));
    }

    // ── with a daemon core ──

    /// Lists `models` after `delay`.
    struct Lister {
        provider: ProviderId,
        models: Vec<ModelInfo>,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl ChatBackend for Lister {
        fn provider(&self) -> ProviderId { self.provider.clone() }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
            tokio::time::sleep(self.delay).await;
            Ok(self.models.clone())
        }
        async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
    }

    struct Fx {
        _dir: tempfile::TempDir,
        core: Arc<Core>,
    }

    fn fx(listers: Vec<Lister>) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = mlc_store::Store::open(dir.path().join("t.db")).unwrap();
        let mut cfg = crate::config::DaemonConfig::with_data_dir(dir.path().join("data"));
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let auth = mlc_auth::AuthManager::new(vec![], Arc::new(mlc_auth::MemoryTokenStore::new()));
        // Keys in the environment of whoever runs the tests are not part of them.
        auth.set_process_env_keys(false);
        auth.set_shell_home(None);
        let mut backends = HashMap::new();
        for l in listers {
            backends.insert(l.provider.clone(), Backend::Chat(Arc::new(l)));
        }
        Fx { core: Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, backends)), _dir: dir }
    }

    /// One listed model: id, what it reads, what it writes, its price.
    type Row<'a> = (&'a str, &'a [&'a str], &'a [&'a str], Option<f64>);

    fn lister(name: &str, models: &[Row], delay: Duration) -> Lister {
        let provider = ProviderId::Custom(name.into());
        let models = models.iter().map(|(id, i, o, p)| m(provider.clone(), id, i, o, *p)).collect();
        Lister { provider, models, delay }
    }

    impl Fx {
        fn set(&self, key: &str, v: Value) { self.core.store.set_setting(key, &v).unwrap(); }
    }

    #[tokio::test]
    async fn the_helper_settings_are_honoured() {
        let f = fx(vec![
            lister("cheap", &[("eyes", SEES_HEARS, TEXT, Some(0.5)), ("painter", TEXT, &["image"], Some(0.3)), ("drawer", SEES, &["image"], Some(0.4))], Duration::ZERO),
            lister("dear", &[("eyes-pro", SEES, TEXT, Some(9.0)), ("unsaid", &[], &[], Some(1.0))], Duration::ZERO),
        ]);
        let auto = helper(&f.core, HelperKind::Vision).await.unwrap();
        assert_eq!((auto.provider.to_string(), auto.model.as_str()), ("custom:cheap".into(), "eyes"));
        assert_eq!(auto.label, "Name of eyes (cheap)");
        assert_eq!(helper(&f.core, HelperKind::Audio).await.unwrap().model, "eyes");
        f.set(settings::VISION_HELPER, json!({"provider": "custom:dear", "model": "eyes-pro"}));
        let chosen = helper(&f.core, HelperKind::Vision).await.unwrap();
        assert_eq!((chosen.model.as_str(), chosen.label.as_str()), ("eyes-pro", "Name of eyes-pro (dear)"));
        // A model the list does not have is still the owner's choice, and so is one whose list says nothing.
        f.set(settings::VISION_HELPER, json!({"provider": "custom:dear", "model": "typed-by-hand"}));
        assert_eq!(helper(&f.core, HelperKind::Vision).await.unwrap().model, "typed-by-hand");
        for (key, model) in [(settings::VISION_HELPER, "typed-by-hand"), (settings::AUDIO_HELPER, "unsaid")] {
            assert_eq!(check_setting(&f.core, key, &json!({"provider": "custom:dear", "model": model})).await, Ok(()), "{model}");
        }
        // A model its list says cannot do the job is refused…
        let refused = |key: &'static str, model: &'static str| {
            let core = f.core.clone();
            async move { check_setting(&core, key, &json!({"provider": model.split('/').next().unwrap(), "model": model.split('/').nth(1).unwrap()})).await.unwrap_err() }
        };
        assert_eq!(refused(settings::VISION_HELPER, "custom:cheap/painter").await, "Name of painter cannot see images itself: choose a model that can");
        assert_eq!(refused(settings::AUDIO_HELPER, "custom:dear/EYES-PRO").await, "Name of eyes-pro cannot hear audio itself: choose a model that can");
        assert_eq!(refused(settings::VISION_HELPER, "custom:cheap/drawer").await, "Name of drawer does not answer in text, so it cannot describe images: choose a model that can");
        // …and one stored before its facts changed is no helper: nothing offers it to the agents.
        f.set(settings::VISION_HELPER, json!({"provider": "custom:cheap", "model": "drawer"}));
        assert_eq!(helper(&f.core, HelperKind::Vision).await, None);
        assert_eq!(services(&f.core).await.vision_helper, None);
        assert_eq!(chosen_unfit(&f.core, HelperKind::Vision).await.as_deref(), Some("Name of drawer does not answer in text, so it cannot describe images"));
        f.set(settings::AUDIO_HELPER, json!({"provider": "custom:dear", "model": "eyes-pro"}));
        assert_eq!(helper(&f.core, HelperKind::Audio).await, None);
        assert_eq!(services(&f.core).await.audio_helper, None);
        // A provider Malachite cannot use is no helper at all.
        f.set(settings::VISION_HELPER, json!({"provider": "openrouter", "model": "google/gemini-3.5-flash"}));
        assert_eq!(helper(&f.core, HelperKind::Vision).await, None);
        f.set(settings::AUDIO_HELPER, json!("off"));
        assert_eq!(helper(&f.core, HelperKind::Audio).await, None);
        let s = services(&f.core).await;
        assert_eq!(s.vision_helper, None);
        assert_eq!(s.audio_helper, None);
        assert_eq!(s.image_maker.map(|h| h.model), Some("painter".into()));
        f.set(settings::VISION_HELPER, json!("auto"));
        assert_eq!(services(&f.core).await.vision_helper.map(|h| h.model), Some("eyes".into()));
    }

    #[tokio::test]
    async fn the_image_maker_setting_is_honoured() {
        let f = fx(vec![
            lister("cheap", &[("eyes", SEES_HEARS, TEXT, Some(0.5)), ("painter", TEXT, &["image"], Some(0.3))], Duration::ZERO),
            lister("dear", &[("drawer", SEES, &["text", "image"], Some(9.0))], Duration::ZERO),
        ]);
        assert_eq!(services(&f.core).await.image_maker.map(|h| h.model), Some("painter".into()), "auto: the cheapest");
        let v = json!({"provider": "custom:dear", "model": "drawer"});
        assert_eq!(check_setting(&f.core, settings::IMAGE_MAKER, &v).await, Ok(()));
        f.set(settings::IMAGE_MAKER, v);
        let s = services(&f.core).await.image_maker.unwrap();
        assert_eq!((s.model.as_str(), s.label.as_str()), ("drawer", "Name of drawer (dear)"));
        // It must make images.
        let eyes = json!({"provider": "custom:cheap", "model": "eyes"});
        assert_eq!(check_setting(&f.core, settings::IMAGE_MAKER, &eyes).await.unwrap_err(), "Name of eyes does not make images: choose a model that can");
        assert!(check_setting(&f.core, settings::IMAGE_MAKER, &json!(42)).await.is_err());
        f.set(settings::IMAGE_MAKER, eyes);
        assert_eq!(services(&f.core).await.image_maker, None);
        f.set(settings::IMAGE_MAKER, json!({"provider": "openrouter", "model": "google/gemini-3.5-flash-image"}));
        assert_eq!(services(&f.core).await.image_maker, None, "a provider Malachite cannot use");
        f.set(settings::IMAGE_MAKER, json!("off"));
        assert_eq!(services(&f.core).await.image_maker, None);
        f.set(settings::IMAGE_MAKER, json!("auto"));
        assert_eq!(services(&f.core).await.image_maker.map(|h| h.model), Some("painter".into()));
    }

    #[tokio::test]
    async fn services_answer_in_time_with_a_provider_down_and_say_what_is_set_up() {
        let f = fx(vec![
            lister("quick", &[("eyes", SEES, TEXT, Some(0.5))], Duration::ZERO),
            lister("hung", &[("better-eyes", SEES, TEXT, Some(0.1))], Duration::from_secs(60)),
        ]);
        let t = Instant::now();
        let s = services(&f.core).await;
        assert!(t.elapsed() < Duration::from_millis(2900), "took {:?}", t.elapsed());
        assert_eq!(s.vision_helper.map(|h| h.model), Some("eyes".into()), "what is known by then");
        assert_eq!(s.web_search, None, "no search key");
        assert!(s.web_fetch && s.browser && s.spawn);
        assert_eq!(s.file_text, Path::new(OSASCRIPT).is_file());
        f.set(settings::FILE_TEXT, json!("off"));
        f.set(settings::SPAWN_ENABLED, json!(false));
        // A self-hosted Firecrawl needs no key.
        f.set(&crate::backends::base_url_setting(FIRECRAWL_SLUG), json!("http://127.0.0.1:9/"));
        let t = Instant::now();
        let s = services(&f.core).await;
        assert!(t.elapsed() < Duration::from_millis(2900), "took {:?}", t.elapsed());
        assert!(!s.file_text);
        assert_eq!(s.web_search.as_deref(), Some("Firecrawl"));
        assert!(!s.spawn);
        f.set(settings::SPAWN_ENABLED, json!(true));
        f.set(settings::SPAWN_MAX_DEPTH, json!(0));
        assert!(!services(&f.core).await.spawn, "nobody may start an agent below itself");
    }
}
