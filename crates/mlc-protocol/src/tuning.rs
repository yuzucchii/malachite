//! How an agent is run, beyond its model (docs/specs/providers.md §7–§11): guardrail presets, speed, compaction,
//! spawning, key and routing choices, what the daemon resolves them to for one turn, and the bookkeeping that
//! sits next to an agent (parent, firing, statistics).
//!
//! Everything optional means "the default for this agent": the daemon resolves a missing value from the model's
//! capabilities and the settings (see [`settings`]) when it builds [`EffectiveTuning`].

use crate::capability::ResolvedCapabilities;
use crate::ids::AgentId;
use crate::pragma::{PragmaTurn, WorkflowRole};
use crate::usage::{AgentSpend, UsageHold};
use crate::Millis;
use serde::{Deserialize, Serialize};

// ───────────────────────────── guardrail presets ──────────────────────────────

/// How much the harness guides and restrains an agent.
///
/// * [`Basic`](GuardrailPreset::Basic): the agent is free. A lean prompt with the facts it needs, every tool, no
///   process to follow; it finds its own way around the harness. For capable models.
/// * [`Moderate`](GuardrailPreset::Moderate): small and medium models. Strict guardrails (tool subset, argument repair,
///   loop and budget limits, read before edit) and a tiny, cached context injection, because a small model that roams
///   free breaks things. Also the fastest to start: little context, much of it cached.
/// * [`High`](GuardrailPreset::High): Moderate's guardrails plus the full harness guide (how to build widgets and the
///   GUI). For agents that build harness features.
///
/// Every preset keeps the core capabilities: version control, spawning agents, finishing a task, the project's rooms
/// and memory. The policy engine's hard locks (no `rm`, `sudo`, ...) apply in all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailPreset {
    Basic,
    #[default]
    Moderate,
    High,
}

impl GuardrailPreset {
    pub const ALL: [GuardrailPreset; 3] = [GuardrailPreset::Basic, GuardrailPreset::Moderate, GuardrailPreset::High];

    pub fn label(self) -> &'static str {
        match self {
            GuardrailPreset::Basic => "Basic",
            GuardrailPreset::Moderate => "Moderate",
            GuardrailPreset::High => "High",
        }
    }

    /// One sentence for the picker.
    pub fn blurb(self) -> &'static str {
        match self {
            GuardrailPreset::Basic => "Free: a lean prompt and every tool, no process to follow. For capable models.",
            GuardrailPreset::Moderate => "Guarded and fast: strict guardrails and tiny cached context. For small and medium models.",
            GuardrailPreset::High => "Builder: guardrails plus the full harness guide for building widgets and the GUI.",
        }
    }

    /// The intelligence index from which a model runs free (Artificial Analysis Intelligence Index).
    pub const FREE_FROM_INTELLIGENCE: f32 = 27.0;

    /// The preset a model gets when nothing says otherwise: capable models run free, the rest are guarded.
    /// An unknown intelligence is guarded: free is the choice that has to be earned.
    pub fn for_intelligence(intelligence: Option<f32>) -> GuardrailPreset {
        match intelligence {
            Some(i) if i >= Self::FREE_FROM_INTELLIGENCE => GuardrailPreset::Basic,
            _ => GuardrailPreset::Moderate,
        }
    }
}

impl std::fmt::Display for GuardrailPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.label().to_lowercase()) }
}

impl std::str::FromStr for GuardrailPreset {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "basic" | "free" => Ok(GuardrailPreset::Basic),
            "moderate" | "medium" | "guarded" => Ok(GuardrailPreset::Moderate),
            "high" | "builder" => Ok(GuardrailPreset::High),
            other => Err(format!("unknown guardrail preset `{other}` (basic | moderate | high)")),
        }
    }
}

/// Where the effective preset came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetSource {
    /// Chosen for this agent.
    Agent,
    /// The global default in Settings.
    Setting,
    /// The agent lives in the Malachite system category, where harness features are built.
    SystemCategory,
    /// From the model's intelligence.
    Model,
}

// ───────────────────────────────── speed ──────────────────────────────────────

/// Fast mode: the provider's faster tier of the same model when it has one (see [`crate::reasoning::FastCaps`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    #[default]
    Standard,
    Fast,
}

// ─────────────────────────────── per-agent tuning ─────────────────────────────

/// Compaction overrides of one agent (`None` = the setting / preset default).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactTuning {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Compact when the prompt reaches this share of the window, 10..=95.
    #[serde(default)]
    pub threshold_pct: Option<u8>,
    /// Model that writes the summaries ("provider:model"); `None`: the agent's own.
    #[serde(default)]
    pub model: Option<String>,
}

/// OpenRouter provider routing for an agent (`provider.only` / `order`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutePin {
    /// Only these hosting providers (OpenRouter slugs).
    #[serde(default)]
    pub only: Vec<String>,
    /// Try them in this order.
    #[serde(default)]
    pub order: Vec<String>,
    /// May OpenRouter go elsewhere when they fail?
    #[serde(default)]
    pub allow_fallbacks: bool,
}

/// Per-agent choices. The whole struct defaults to "nothing chosen".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTuning {
    #[serde(default)]
    pub guardrails: Option<GuardrailPreset>,
    #[serde(default)]
    pub speed: Option<Speed>,
    #[serde(default)]
    pub compact: Option<CompactTuning>,
    /// Key slot of the agent's provider to use instead of the active one.
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub route: Option<RoutePin>,
    /// `Some(false)`: this agent may not spawn agents.
    #[serde(default)]
    pub spawn: Option<bool>,
    /// The agent's soul: a short text of the person's own that shapes its personality (voice, temperament, values).
    /// Empty by default: Malachite ships no default soul. See [`clean_soul`].
    #[serde(default)]
    pub soul: Option<String>,
}

/// Longest soul, in characters.
pub const SOUL_MAX_CHARS: usize = 800;

/// A soul as it is stored and injected: trimmed, `\r\n` as `\n`, control characters dropped (newlines and tabs stay),
/// at most [`SOUL_MAX_CHARS`] characters; `None` when nothing is left.
pub fn clean_soul(text: &str) -> Option<String> {
    let s: String = text.replace("\r\n", "\n").chars().filter(|c| *c == '\n' || *c == '\t' || !c.is_control()).collect();
    let s: String = s.trim().chars().take(SOUL_MAX_CHARS).collect();
    let s = s.trim_end().to_string();
    (!s.is_empty()).then_some(s)
}

impl AgentTuning {
    pub fn is_default(&self) -> bool { *self == AgentTuning::default() }

    /// The cleaned soul, if the agent has one.
    pub fn soul_text(&self) -> Option<String> { self.soul.as_deref().and_then(clean_soul) }
}

// ───────────────────────────────── compaction ─────────────────────────────────

/// What compaction does for one agent (docs/specs/providers.md §9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPolicy {
    pub enabled: bool,
    /// Summarize the older part when the prompt passes this share of the window (percent).
    pub threshold_pct: u8,
    /// Turns at the end that are never summarized.
    pub keep_recent_turns: u8,
    /// Tool outputs older than this many turns are replaced by a one-line stub (no model call needed).
    pub mask_after_turns: u8,
    /// A tool output is cut to this many characters when it enters the transcript.
    pub tool_result_chars: u32,
    /// Model for the summaries ("provider:model"); `None`: the agent's own.
    #[serde(default)]
    pub model: Option<String>,
}

impl CompactionPolicy {
    /// The preset's defaults; settings and per-agent overrides are applied on top.
    pub fn for_preset(preset: GuardrailPreset) -> Self {
        match preset {
            GuardrailPreset::Basic => Self { enabled: true, threshold_pct: 70, keep_recent_turns: 8, mask_after_turns: 6, tool_result_chars: 12_000, model: None },
            GuardrailPreset::Moderate => Self { enabled: true, threshold_pct: 50, keep_recent_turns: 4, mask_after_turns: 2, tool_result_chars: 3_000, model: None },
            GuardrailPreset::High => Self { enabled: true, threshold_pct: 70, keep_recent_turns: 10, mask_after_turns: 8, tool_result_chars: 20_000, model: None },
        }
    }

    /// Apply an agent's overrides (values are clamped to sane ranges).
    pub fn with_tuning(mut self, t: Option<&CompactTuning>) -> Self {
        if let Some(t) = t {
            if let Some(e) = t.enabled { self.enabled = e }
            if let Some(p) = t.threshold_pct { self.threshold_pct = p.clamp(10, 95) }
            if t.model.is_some() { self.model = t.model.clone() }
        }
        self
    }
}

/// The summary an agent's earlier conversation was reduced to. The conversation itself stays in the store; only
/// this goes back to the model (docs/specs/providers.md §9.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSummary {
    /// Everything up to and including this message is summarized.
    pub upto: Option<crate::ids::MessageId>,
    pub text: String,
    /// Estimated tokens of `text`.
    pub tokens: u32,
    /// Estimated tokens of the turns it replaced.
    pub replaced_tokens: u64,
    pub created_ms: Millis,
    /// How many times this agent has been compacted (this one included).
    pub generation: u32,
}

// ───────────────────────────────── spawning ───────────────────────────────────

/// Limits on agents that spawn agents (Settings; defaults from docs/specs/providers.md §8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnLimits {
    pub enabled: bool,
    /// A child of a child is depth 2.
    pub max_depth: u8,
    /// Live children per agent.
    pub max_children: u8,
    /// Live spawned agents per project.
    pub max_live: u16,
}

impl Default for SpawnLimits {
    fn default() -> Self { Self { enabled: true, max_depth: 2, max_children: 6, max_live: 24 } }
}

/// What `spawn_agent` asks for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpawnChild {
    /// The child's name; the daemon makes it unique when it is taken or missing.
    #[serde(default)]
    pub name: Option<String>,
    /// The complete, self-contained instruction.
    pub task: String,
    /// `provider:model` (`z-ai:glm-5.2`, `openrouter:deepseek/deepseek-v4.1-flash`); `None`: the parent's.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub guardrails: Option<GuardrailPreset>,
    /// Ids (mem_…) of memory records the child should read.
    #[serde(default)]
    pub memory: Vec<String>,
    /// Files of the parent's working copy sent with the task (reference images; at most [`MAX_REQUEST_FILES`]).
    #[serde(default)]
    pub files: Vec<String>,
    /// Image children: where the first result goes in the parent's working copy (never overwritten: `<stem>-2` …).
    #[serde(default)]
    pub save_as: Option<String>,
    /// Image children: how many versions to make (1 to [`MAX_VARIANTS`]), one request each, one combined report.
    #[serde(default)]
    pub variants: Option<u8>,
    /// Wait for the child's report and get it as the tool's result (default: true for image children).
    #[serde(default)]
    pub wait: Option<bool>,
    /// Image children: cut the background out of each result (the raw stays as `<stem>-raw.<ext>`).
    #[serde(default)]
    pub remove_background: Option<bool>,
}

/// Most working-copy files sent with one request to a child.
pub const MAX_REQUEST_FILES: usize = 8;
/// Most variants of one image request.
pub const MAX_VARIANTS: u8 = 4;
/// What a request to an image agent says about version `k` of `n`.
pub fn version_line(k: u8, n: u8) -> String { format!("Version {k} of {n}: make it differ from the earlier versions.") }

/// The `(k, n)` of the [`version_line`] in a request.
pub fn version_in(text: &str) -> Option<(u8, u8)> {
    text.lines().find_map(|l| {
        let (k, n) = l.strip_prefix("Version ")?.split_once(':')?.0.split_once(" of ")?;
        let (k, n) = (k.parse().ok()?, n.parse().ok()?);
        (l == version_line(k, n)).then_some((k, n))
    })
}

/// How long `ask_child` waits for a report by default, in seconds.
pub const ASK_WAIT_DEFAULT_S: u32 = 600;
/// The longest `ask_child` may wait, in seconds.
pub const ASK_WAIT_MAX_S: u32 = 1800;

/// What `ask_child` asks for: a new request to a live child of the caller, with files.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskChild {
    /// The child, `@name` or its name.
    pub agent: String,
    pub text: String,
    /// Files of the parent's working copy sent with the request (at most [`MAX_REQUEST_FILES`]).
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub save_as: Option<String>,
    #[serde(default)]
    pub variants: Option<u8>,
    #[serde(default)]
    pub wait: Option<bool>,
    /// How long to wait (default [`ASK_WAIT_DEFAULT_S`], at most [`ASK_WAIT_MAX_S`]).
    #[serde(default)]
    pub timeout_s: Option<u32>,
    #[serde(default)]
    pub remove_background: Option<bool>,
}

impl AskChild {
    /// The wait in seconds, clamped to 1..=[`ASK_WAIT_MAX_S`].
    pub fn wait_seconds(&self) -> u32 { self.timeout_s.unwrap_or(ASK_WAIT_DEFAULT_S).clamp(1, ASK_WAIT_MAX_S) }
    /// The number of variants, clamped to 1..=[`MAX_VARIANTS`].
    pub fn variant_count(&self) -> u8 { self.variants.unwrap_or(1).clamp(1, MAX_VARIANTS) }
}

/// A file a child's answer was saved as, in the parent's working copy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFile {
    /// Working-copy-relative path, as actually written.
    pub path: String,
    pub mime: String,
    /// Bytes.
    pub size: u64,
    /// Pixels; 0 when it is not an image or could not be read.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Has the image transparent pixels? `None`: not known.
    #[serde(default)]
    pub alpha: Option<bool>,
    /// With `remove_background`: the uncut original (`<stem>-raw.<ext>`).
    #[serde(default)]
    pub raw_path: Option<String>,
}

/// What came back from one request to a child (`ask_child`, or `spawn_agent` that waited).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChildReport {
    pub child: ChildInfo,
    /// The request's number for this child, from 1.
    pub request: u32,
    /// Did every variant finish (false: timed out or some failed)?
    pub complete: bool,
    #[serde(default)]
    pub files: Vec<SavedFile>,
    /// One line per variant that failed, in words.
    #[serde(default)]
    pub failed: Vec<String>,
    /// The child's text answer.
    #[serde(default)]
    pub words: String,
    /// The saved files as chat attachments (shown to the parent).
    #[serde(default)]
    pub attachments: Vec<crate::Attachment>,
    /// Versions (for a worker: its summary) not answered yet; they come later as a message. 0: this report is final.
    #[serde(default)]
    pub pending: u8,
    /// The child is a worker (it answers with its finish summary), not an image agent.
    #[serde(default)]
    pub worker: bool,
}

/// A child as the parent sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChildInfo {
    pub agent: AgentId,
    pub name: String,
    pub provider: String,
    pub model: String,
    /// `idle`, `working`, `waiting`, `finished`, `failed`, `fired`.
    pub status: String,
    #[serde(default)]
    pub summary: Option<String>,
    /// Something the parent should know about how its request was carried out ("the owner chose the workers' model: …").
    /// Additive: older daemons leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

// ──────────────────────────── what the daemon resolves ────────────────────────

/// Tools of the web a turn may use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAvail {
    pub search: bool,
    pub fetch: bool,
}

/// Everything about one agent's turn that is decided outside the model loop. Computed by the daemon from the agent's
/// tuning, the model's capabilities and the settings; `mlc-agent` only follows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectiveTuning {
    pub preset: GuardrailPreset,
    pub preset_source: PresetSource,
    pub speed: Speed,
    pub compaction: CompactionPolicy,
    pub spawn: SpawnLimits,
    /// This agent may spawn (limits enabled, not forbidden for it, depth below the maximum).
    pub may_spawn: bool,
    pub web: WebAvail,
    /// The model's context window in tokens.
    pub window: u32,
    /// The agent's own key slot, if pinned.
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub route: Option<RoutePin>,
    /// What the agent's model can do on its route and what Malachite fills in (docs/specs/capabilities.md §7).
    /// `None` = unknown: filter nothing. Additive: older daemons leave it out.
    #[serde(default)]
    pub capabilities: Option<ResolvedCapabilities>,
    /// The agent is on Pragma and it works for it now (docs/specs/pragma.md §3): its prompt gets the swarming
    /// instructions and it is offered the workflow tools. Additive: older daemons leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pragma: Option<PragmaTurn>,
}

impl Default for EffectiveTuning {
    fn default() -> Self {
        Self {
            preset: GuardrailPreset::Basic,
            preset_source: PresetSource::Setting,
            speed: Speed::Standard,
            compaction: CompactionPolicy::for_preset(GuardrailPreset::Basic),
            spawn: SpawnLimits { enabled: false, ..SpawnLimits::default() },
            may_spawn: false,
            web: WebAvail::default(),
            window: 128_000,
            key: None,
            route: None,
            capabilities: None,
            pragma: None,
        }
    }
}

// ───────────────────────────── beside the agent ───────────────────────────────

/// An agent that was let go. Its room, history and branch stay; it cannot be brought online until rehired.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    pub reason: String,
    /// Who fired it: a person's name or the agent that spawned it.
    #[serde(default)]
    pub by: Option<String>,
    pub ms: Millis,
}

/// What an agent has done, for deciding whether it is worth keeping.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStats {
    pub turns: u32,
    pub failed_turns: u32,
    pub tool_calls: u32,
    pub tool_errors: u32,
    /// Times a guardrail stopped it repeating itself.
    pub loops: u32,
    pub compactions: u32,
    pub avg_turn_ms: u32,
    /// Estimated prompt tokens that compaction and cached context kept out of requests.
    pub saved_tokens: u64,
}

impl AgentStats {
    /// Share of turns that failed, 0.0..=1.0.
    pub fn failure_rate(&self) -> f32 { if self.turns == 0 { 0.0 } else { self.failed_turns as f32 / self.turns as f32 } }

    /// Underperforming enough to suggest firing: at least five turns and half of them failed, or tool errors dominate.
    pub fn underperforming(&self) -> bool {
        (self.turns >= 5 && self.failure_rate() >= 0.5) || (self.tool_calls >= 20 && self.tool_errors * 2 >= self.tool_calls)
    }
}

/// Facts about an agent that are not part of its spec: where it came from, whether it was let go, how it did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMeta {
    /// The agent that spawned it.
    #[serde(default)]
    pub parent: Option<AgentId>,
    /// 0 for agents people created, 1 for their children.
    #[serde(default)]
    pub depth: u8,
    #[serde(default)]
    pub fired: Option<Fired>,
    #[serde(default)]
    pub stats: AgentStats,
    /// Waiting for a limit's reset or the owner (docs/specs/usage.md §4). Left out of the JSON when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<UsageHold>,
    /// What it has spent. Left out of the JSON while nothing is recorded.
    #[serde(default, skip_serializing_if = "AgentSpend::is_zero")]
    pub spend: AgentSpend,
    /// The workflow task this agent was started for (docs/specs/pragma.md §4). Left out of the JSON when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowRole>,
}

// ───────────────────────────────── settings ───────────────────────────────────

/// Keys of the settings table (`GetSetting` / `SetSetting`) used by this feature. Values are JSON.
pub mod settings {
    /// `"basic" | "moderate" | "high"`: the preset of agents that did not pick one. Unset: by model intelligence.
    pub const GUARDRAILS_DEFAULT: &str = "agents.guardrails.default";
    pub const COMPACT_ENABLED: &str = "agents.compaction.enabled";
    pub const COMPACT_THRESHOLD: &str = "agents.compaction.threshold";
    /// `"provider:model"` that writes summaries; unset: the agent's own model.
    pub const COMPACT_MODEL: &str = "agents.compaction.model";
    pub const SPAWN_ENABLED: &str = "agents.spawn.enabled";
    pub const SPAWN_MAX_DEPTH: &str = "agents.spawn.max_depth";
    pub const SPAWN_MAX_CHILDREN: &str = "agents.spawn.max_children";
    pub const SPAWN_MAX_LIVE: &str = "agents.spawn.max_live";
    /// The model Pragma's workers run on: `null` or unset = a copy of the orchestrator's own provider and model;
    /// else `{"provider": <ProviderId>, "model": "<id>"}` (docs/specs/pragma.md §2; `crate::pragma::worker_model`).
    pub const PRAGMA_MODEL: &str = "agents.pragma.model";
    /// Workers of one workflow that run at once: 1..=64, default 40 (`crate::pragma::parallel`). Fewer run while memory,
    /// disk or the provider do not allow more.
    pub const PRAGMA_MAX_PARALLEL: &str = "agents.pragma.max_parallel";
    /// Agents one workflow may start in all, reviews, repairs and second tries included: 10..=1000, default 300.
    pub const PRAGMA_MAX_AGENTS: &str = "agents.pragma.max_agents";
    /// Dollars one workflow may cost on API keys before it pauses and asks: a number above 0, default 50; `null`: no limit
    /// (`crate::pragma::budget`).
    pub const PRAGMA_BUDGET_USD: &str = "agents.pragma.budget_usd";
    /// Most looks of a review by fresh agents: 0..=5, default 3; 0: a workflow has no reviews.
    pub const PRAGMA_REVIEW_ROUNDS: &str = "agents.pragma.review_rounds";
    /// Builds and test runs of workflow agents at once: 1..=32; unset: from the cores and the memory of the Mac.
    pub const PRAGMA_BUILDS: &str = "agents.pragma.builds";
    /// The GUI asks before an agent goes to Pragma: `true` (default when unset) or `false` ("Don't ask again").
    pub const PRAGMA_ASK: &str = "ui.pragma.ask";
    /// `"daily" | "off"`: refresh of the OpenRouter catalogs (public, anonymous).
    pub const CATALOG_REFRESH: &str = "catalog.refresh";
    /// `"brave" | "firecrawl" | "auto"`: which search provider `web_search` prefers.
    pub const SEARCH_PROVIDER: &str = "search.provider";
    /// The model that describes images for models that cannot see them: `"auto"` (default when unset) | `"off"` |
    /// `{"provider": <ProviderId>, "model": "<id>"}` (`crate::capability::HelperChoice`; docs/specs/capabilities.md §6).
    pub const VISION_HELPER: &str = "capabilities.vision_helper";
    /// The model that transcribes audio for models that cannot hear it; same values as [`VISION_HELPER`].
    pub const AUDIO_HELPER: &str = "capabilities.audio_helper";
    /// `"extract"` (default when unset) | `"off"`: PDF and office text for models without file input
    /// (`crate::capability::file_text_from_setting`).
    pub const FILE_TEXT: &str = "capabilities.file_text";
    /// Per provider: use the key found in the environment or a shell file (`true`/`false`). Unset: only the providers of
    /// [`crate::keys::AUTO_SHELL_KEYS`] do.
    pub fn use_shell_key(slug: &str) -> String { format!("providers.{slug}.use_shell_key") }
    /// Per-provider configuration value: `providers.<slug>.<key>` (`mlc providers set <slug> <key> <value>`).
    pub fn provider_config(slug: &str, key: &str) -> String { format!("providers.{slug}.{key}") }
    /// The Google Cloud project of the sign-in provider (a string id). Unset: `GOOGLE_CLOUD_PROJECT`, then the ADC
    /// file's `quota_project_id` (docs/specs/gemini.md §3).
    pub const GOOGLE_CLOUD_PROJECT: &str = "providers.google-cloud.project";
    /// Its location: `"global"` or a region (`"us-central1"`). Unset: `GOOGLE_CLOUD_LOCATION`, else `global` (§4).
    pub const GOOGLE_CLOUD_LOCATION: &str = "providers.google-cloud.location";
    /// The region tried once when a model is not served in `global`. Unset: `us-central1` (§4).
    pub const GOOGLE_CLOUD_FALLBACK_LOCATION: &str = "providers.google-cloud.fallback_location";
    /// API root override (https, or http to this machine). Unset: the catalog row's `base_url` (§4).
    pub const GOOGLE_CLOUD_BASE_URL: &str = "providers.google-cloud.base_url";
    /// The keys `mlc providers set google-cloud <key> <value>` accepts.
    pub const GOOGLE_CLOUD_KEYS: [&str; 4] = ["project", "location", "fallback_location", "base_url"];
    /// Per-agent tuning: `agent.<id>.tuning` (JSON of [`super::AgentTuning`]).
    pub fn agent_tuning(agent: &impl std::fmt::Display) -> String { format!("agent.{agent}.tuning") }
    /// The model that makes images for agents that can't: `"auto"` (default when unset: the direct Google route, then
    /// OpenRouter, then price) | `"off"` | `{"provider": <ProviderId>, "model": "<id>"}`; validated like
    /// [`VISION_HELPER`] and the model must make images (docs/specs/autonomy.md §8.4).
    pub const IMAGE_MAKER: &str = "helpers.image_maker";
    /// How long a prompt waits before the harness takes its recommended option (autonomy.md §5.1): a duration
    /// ("30 minutes", at least 5 minutes) or `"none"` (default when unset: wait forever). See [`super::TimeoutSetting`].
    pub const APPROVALS_TIMEOUT: &str = "approvals.timeout";
    /// Per kind of prompt: a duration, `"none"` or `"default"` (= [`APPROVALS_TIMEOUT`]; default when unset).
    pub const APPROVALS_TIMEOUT_COMMAND: &str = "approvals.timeout.command";
    pub const APPROVALS_TIMEOUT_PLAN: &str = "approvals.timeout.plan";
    pub const APPROVALS_TIMEOUT_QUESTION: &str = "approvals.timeout.question";
    /// How long a blocked tool call waits before the agent is told to carry on (default 2 minutes; §5.4).
    pub const APPROVALS_DETACH_AFTER: &str = "approvals.detach_after";
    /// Per-agent pre-approval of plans: `agent.<id>.plans` = `"ask" | "next" | "always"`
    /// (`crate::decision::PlanApproval`; §5.6).
    pub fn agent_plans(agent: &impl std::fmt::Display) -> String { format!("agent.{agent}.plans") }
    /// Per-agent bookkeeping: `agent.<id>.meta` (JSON of [`super::AgentMeta`]).
    pub fn agent_meta(agent: &impl std::fmt::Display) -> String { format!("agent.{agent}.meta") }
    /// The agent's rolling summary: `agent.<id>.summary` (JSON of [`super::StoredSummary`]).
    pub fn agent_summary(agent: &impl std::fmt::Display) -> String { format!("agent.{agent}.summary") }
}

/// The value of an `approvals.timeout*` setting (docs/specs/autonomy.md §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutSetting {
    /// Wait forever.
    None,
    /// Use `approvals.timeout` (per-kind keys only).
    Default,
    /// Wait this many minutes.
    Minutes(u32),
}

/// The suggested timeout when the owner turns it on in the UI.
pub const SUGGESTED_TIMEOUT_MINUTES: u32 = 30;
/// The smallest timeout.
pub const MIN_TIMEOUT_MINUTES: u32 = 5;
/// `approvals.detach_after` when unset.
pub const DEFAULT_DETACH_AFTER_MS: u64 = 2 * 60_000;

impl TimeoutSetting {
    /// Read a setting value: a JSON string ("30 minutes", "none", "default") or a number of minutes. `per_kind`:
    /// `"default"` is allowed. Errors are sentences.
    pub fn parse(value: &serde_json::Value, per_kind: bool) -> Result<TimeoutSetting, String> {
        let text = match value {
            serde_json::Value::Null => return Ok(if per_kind { TimeoutSetting::Default } else { TimeoutSetting::None }),
            serde_json::Value::Number(n) => format!("{} minutes", n.as_u64().ok_or("the timeout must be a whole number of minutes")?),
            serde_json::Value::String(s) => s.trim().to_lowercase(),
            _ => return Err("the timeout is a length of time like \"30 minutes\", or \"none\"".into()),
        };
        match text.as_str() {
            "none" | "off" | "never" | "forever" => return Ok(TimeoutSetting::None),
            "default" if per_kind => return Ok(TimeoutSetting::Default),
            _ => {}
        }
        let span = crate::when::parse_duration(&text).map_err(|e| e.0)?;
        let mins = span
            .total(crate::when::jiff::SpanTotal::from(crate::when::jiff::Unit::Minute).days_are_24_hours())
            .map_err(|_| "use minutes, hours or days for a timeout".to_string())?;
        let mins = mins.round() as u32;
        if mins < MIN_TIMEOUT_MINUTES {
            return Err(format!("the shortest timeout is {MIN_TIMEOUT_MINUTES} minutes"));
        }
        Ok(TimeoutSetting::Minutes(mins))
    }

    /// The effective wait in ms, given the general setting for [`TimeoutSetting::Default`]. `None`: wait forever.
    pub fn ms(self, general: TimeoutSetting) -> Option<u64> {
        match self {
            TimeoutSetting::None => None,
            TimeoutSetting::Minutes(m) => Some(u64::from(m) * 60_000),
            TimeoutSetting::Default => match general {
                TimeoutSetting::Minutes(m) => Some(u64::from(m) * 60_000),
                _ => None,
            },
        }
    }

    /// "30 minutes", "1 hour", "no timeout".
    pub fn describe(self) -> String {
        match self {
            TimeoutSetting::None => "no timeout".into(),
            TimeoutSetting::Default => "the general timeout".into(),
            TimeoutSetting::Minutes(m) => crate::when::describe_span(crate::when::jiff::Span::new().minutes(i64::from(m))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_of_a_request_is_read_back() {
        assert_eq!(version_in(&format!("Request 2 from @kit: a hat\n\n{}\n\nAttached: a.png", version_line(2, 3))), Some((2, 3)));
        assert_eq!(version_in("Version 2 of 3: the final one"), None);
        assert_eq!(version_in("a hat"), None);
    }

    #[test]
    fn timeout_settings_parse() {
        use serde_json::json;
        assert_eq!(TimeoutSetting::parse(&json!("30 minutes"), false), Ok(TimeoutSetting::Minutes(30)));
        assert_eq!(TimeoutSetting::parse(&json!("1h"), false), Ok(TimeoutSetting::Minutes(60)));
        assert_eq!(TimeoutSetting::parse(&json!(45), false), Ok(TimeoutSetting::Minutes(45)));
        assert_eq!(TimeoutSetting::parse(&json!("none"), false), Ok(TimeoutSetting::None));
        assert_eq!(TimeoutSetting::parse(&serde_json::Value::Null, false), Ok(TimeoutSetting::None));
        assert_eq!(TimeoutSetting::parse(&json!("default"), true), Ok(TimeoutSetting::Default));
        assert!(TimeoutSetting::parse(&json!("default"), false).is_err());
        assert!(TimeoutSetting::parse(&json!("2 minutes"), false).unwrap_err().contains("5 minutes"));
        assert_eq!(TimeoutSetting::Default.ms(TimeoutSetting::Minutes(30)), Some(30 * 60_000));
        assert_eq!(TimeoutSetting::Default.ms(TimeoutSetting::None), None);
        assert_eq!(TimeoutSetting::Minutes(90).describe(), "1 hour 30 minutes");
        assert_eq!(settings::agent_plans(&"x"), "agent.x.plans");
        for key in settings::GOOGLE_CLOUD_KEYS {
            let full = settings::provider_config("google-cloud", key);
            assert!(
                [settings::GOOGLE_CLOUD_PROJECT, settings::GOOGLE_CLOUD_LOCATION, settings::GOOGLE_CLOUD_FALLBACK_LOCATION, settings::GOOGLE_CLOUD_BASE_URL]
                    .contains(&full.as_str()),
                "{full}"
            );
        }
    }

    #[test]
    fn a_soul_is_cleaned_and_capped_and_empty_is_none() {
        assert_eq!(clean_soul("  Dry wit.\r\nNever flatters.\u{0007}  ").as_deref(), Some("Dry wit.\nNever flatters."));
        assert_eq!(clean_soul(" \n\t "), None);
        assert_eq!(clean_soul(&"x".repeat(SOUL_MAX_CHARS + 50)).map(|s| s.chars().count()), Some(SOUL_MAX_CHARS));
        assert!(AgentTuning::default().soul_text().is_none(), "no default soul");
    }

    #[test]
    fn capable_models_run_free_and_unknown_ones_are_guarded() {
        assert_eq!(GuardrailPreset::for_intelligence(Some(27.0)), GuardrailPreset::Basic);
        assert_eq!(GuardrailPreset::for_intelligence(Some(26.9)), GuardrailPreset::Moderate);
        assert_eq!(GuardrailPreset::for_intelligence(None), GuardrailPreset::Moderate);
    }

    #[test]
    fn presets_parse_by_name_and_by_nickname() {
        assert_eq!("Free".parse(), Ok(GuardrailPreset::Basic));
        assert_eq!("medium".parse(), Ok(GuardrailPreset::Moderate));
        assert_eq!("HIGH".parse(), Ok(GuardrailPreset::High));
        assert!("wild".parse::<GuardrailPreset>().is_err());
    }

    #[test]
    fn overrides_are_clamped_and_guarded_models_compact_earlier() {
        assert!(CompactionPolicy::for_preset(GuardrailPreset::Moderate).threshold_pct < CompactionPolicy::for_preset(GuardrailPreset::Basic).threshold_pct);
        let t = CompactTuning { enabled: Some(false), threshold_pct: Some(3), model: None };
        let p = CompactionPolicy::for_preset(GuardrailPreset::Basic).with_tuning(Some(&t));
        assert!(!p.enabled);
        assert_eq!(p.threshold_pct, 10);
    }

    #[test]
    fn firing_is_suggested_for_agents_that_mostly_fail() {
        let ok = AgentStats { turns: 10, failed_turns: 1, tool_calls: 40, tool_errors: 3, ..Default::default() };
        assert!(!ok.underperforming());
        let bad = AgentStats { turns: 6, failed_turns: 4, ..Default::default() };
        assert!(bad.underperforming());
        let flailing = AgentStats { turns: 3, failed_turns: 0, tool_calls: 30, tool_errors: 20, ..Default::default() };
        assert!(flailing.underperforming());
        assert!(!AgentStats { turns: 2, failed_turns: 2, ..Default::default() }.underperforming(), "too early to tell");
    }

    #[test]
    fn old_spawn_json_still_parses_and_new_fields_round_trip() {
        let old: SpawnChild = serde_json::from_str(r#"{"task":"Draw a fox.","model":"custom:mock:MOCK","memory":[]}"#).unwrap();
        assert!(old.files.is_empty() && old.save_as.is_none() && old.variants.is_none() && old.wait.is_none() && old.remove_background.is_none());
        let new = SpawnChild {
            task: "Draw a fox.".into(),
            files: vec!["ref/front.png".into()],
            save_as: Some("art/fox.png".into()),
            variants: Some(3),
            wait: Some(true),
            remove_background: Some(true),
            ..Default::default()
        };
        assert_eq!(serde_json::from_str::<SpawnChild>(&serde_json::to_string(&new).unwrap()).unwrap(), new);
    }

    #[test]
    fn ask_child_defaults_and_clamps() {
        let a: AskChild = serde_json::from_str(r#"{"agent":"@painter","text":"Same, but smiling."}"#).unwrap();
        assert_eq!(a.wait_seconds(), ASK_WAIT_DEFAULT_S);
        assert_eq!(a.variant_count(), 1);
        let big = AskChild { timeout_s: Some(99_999), variants: Some(9), ..a.clone() };
        assert_eq!(big.wait_seconds(), ASK_WAIT_MAX_S);
        assert_eq!(big.variant_count(), MAX_VARIANTS);
        assert_eq!(AskChild { variants: Some(0), timeout_s: Some(0), ..a }.variant_count(), 1);
    }

    #[test]
    fn a_child_report_round_trips_and_minimal_json_parses() {
        let child = ChildInfo { agent: AgentId::new(), name: "painter".into(), provider: "google-vertex".into(), model: "gemini-3.1-flash-image".into(), status: "idle".into(), summary: None, note: None };
        let r = ChildReport {
            child: child.clone(),
            request: 2,
            complete: true,
            files: vec![SavedFile { path: "generated/painter/002.png".into(), mime: "image/png".into(), size: 1234, width: 1024, height: 1024, alpha: Some(false), raw_path: None }],
            failed: vec![],
            words: "Here it is.".into(),
            attachments: vec![],
            pending: 0,
            worker: false,
        };
        assert_eq!(serde_json::from_str::<ChildReport>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
        let min = serde_json::json!({ "child": child, "request": 1, "complete": false });
        let m: ChildReport = serde_json::from_value(min).unwrap();
        assert!(m.files.is_empty() && m.words.is_empty() && m.attachments.is_empty() && m.pending == 0 && !m.worker);
        let f: SavedFile = serde_json::from_str(r#"{"path":"a.txt","mime":"text/plain","size":3}"#).unwrap();
        assert_eq!((f.width, f.height, f.alpha), (0, 0, None));
    }
}
