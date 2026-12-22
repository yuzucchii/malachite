//! What a model can do beyond plain text, and how effort levels work (docs/specs/providers.md §5).
//!
//! The effort levels a model offers differ per model: Claude through the `claude` CLI has low to max, a GLM
//! model may have three, a DeepSeek model has max / high / low / off. They come from data (OpenRouter's
//! per-model `reasoning` object, curated rows for the CLI backends), never from a list in the UI.
//!
//! One string carries the choice everywhere (`AgentSpec::reasoning_effort`, `ChatRequest::reasoning_effort`):
//!
//! | value | meaning |
//! |---|---|
//! | `None` | the model's own default (thinking on or off as the model decides) |
//! | `"none"` | thinking off (only when [`ReasoningCaps::can_disable`]) |
//! | `"on"` | thinking on at the model's default effort (for models that only have a switch) |
//! | `"minimal"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"` | that effort (only the levels in [`ReasoningCaps::efforts`]) |
//! | `"pragma"` | stored only: the harness's own level (`crate::pragma`). The model runs at its strongest level; no request ever says the word ([`request_effort`]) |
//!
//! A request is always passed through [`ReasoningCaps::resolve`] before it reaches a provider, so a level
//! that the model does not have (an agent was moved to another model) never causes an API error.

use crate::capability::NativeFacts;
use crate::pragma::{PRAGMA, is_pragma};
use serde::{Deserialize, Serialize};

/// Every effort level in order, weakest first. `"none"` (off) is not a level but is listed for ordering.
pub const EFFORT_ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Display name of an effort value (`"xhigh"` is "Extra high").
pub fn effort_label(value: &str) -> &'static str {
    match value {
        "none" => "Off",
        "on" => "On",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra high",
        "max" => "Max",
        "ultra" => "Ultra",
        "persistent" => "Persistent",
        PRAGMA => "Pragma",
        _ => "",
    }
}

/// What a request says for a stored effort: Pragma is the harness's level, so the model is asked for `"max"` (which
/// [`ReasoningCaps::resolve`] maps to the strongest level it has); everything else is itself. Applied wherever a stored
/// effort (`AgentSpec::reasoning_effort`) becomes a `ChatRequest`, an `AgentSessionConfig` or a flag, so that no
/// provider, CLI or ADK request ever contains the word.
pub fn request_effort(stored: Option<&str>) -> Option<&str> { if is_pragma(stored) { Some("max") } else { stored } }

fn rank(level: &str) -> Option<usize> { EFFORT_ORDER.iter().position(|l| *l == level) }

/// How a model reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningCaps {
    /// The model can reason at all.
    #[serde(default)]
    pub supported: bool,
    /// Reasoning cannot be switched off.
    #[serde(default)]
    pub mandatory: bool,
    /// Reasoning is on unless the request says otherwise.
    #[serde(default)]
    pub default_enabled: bool,
    /// The effort levels the model accepts, weakest first, without `"none"`. Empty: the model only has a switch.
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    /// An explicit thinking budget in tokens is accepted.
    #[serde(default)]
    pub budget_tokens: bool,
    /// Reasoning can be turned off (`"none"` is a valid value).
    #[serde(default)]
    pub can_disable: bool,
}

/// One entry of an effort picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortChoice {
    pub value: String,
    pub label: &'static str,
}

/// What a request resolves to for one model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortResolved {
    /// Send a reasoning request at all (false: thinking is off or the model cannot reason).
    pub enabled: bool,
    /// The level to send; `None` with `enabled`: the model's own default.
    pub effort: Option<String>,
}

impl ReasoningCaps {
    /// A model that never reasons.
    pub fn none() -> Self { Self::default() }

    /// Built from the shape OpenRouter reports: `efforts` as listed (any order, may contain `"none"`).
    pub fn from_levels(supported: bool, mandatory: bool, default_enabled: Option<bool>, efforts: &[String], default_effort: Option<&str>, budget_tokens: bool) -> Self {
        let mut levels: Vec<String> = efforts.iter().filter(|e| e.as_str() != "none" && rank(e).is_some()).cloned().collect();
        levels.sort_by_key(|l| rank(l).unwrap_or(usize::MAX));
        levels.dedup();
        let has_none = efforts.iter().any(|e| e == "none");
        let supported = supported || !levels.is_empty();
        Self {
            supported,
            mandatory: mandatory && !has_none,
            default_enabled: default_enabled.unwrap_or(supported && (mandatory || !levels.is_empty() && !has_none)),
            efforts: levels,
            default_effort: default_effort.filter(|d| *d != "none").map(str::to_string),
            budget_tokens,
            can_disable: supported && (has_none || !mandatory),
        }
    }

    /// The choices to show: "Off" when it can be disabled, then each level. A switch-only model shows Off / On.
    pub fn choices(&self) -> Vec<EffortChoice> {
        if !self.supported {
            return Vec::new();
        }
        let mut v = Vec::new();
        if self.can_disable {
            v.push(EffortChoice { value: "none".into(), label: "Off" });
        }
        if self.efforts.is_empty() {
            v.push(EffortChoice { value: "on".into(), label: "On" });
        } else {
            v.extend(self.efforts.iter().map(|e| EffortChoice { value: e.clone(), label: effort_label(e) }));
        }
        v
    }

    /// The choice currently in force for `requested` (None: the model's default), as a picker value. Pragma stays
    /// `"pragma"`, whatever the model has: it is the agent's level, not the model's.
    pub fn current(&self, requested: Option<&str>) -> Option<String> {
        if is_pragma(requested) {
            return Some(PRAGMA.into());
        }
        if !self.supported {
            return None;
        }
        let r = self.resolve(requested);
        if !r.enabled {
            return Some("none".into());
        }
        Some(r.effort.or_else(|| self.default_effort.clone()).unwrap_or_else(|| "on".into()))
    }

    /// Map a requested value onto what the model accepts. Never fails.
    ///
    /// * `None` -> the model's default (`enabled` = [`Self::default_enabled`]).
    /// * `"none"` -> off if the model can be switched off, else the default.
    /// * `"on"` -> on at the default effort.
    /// * a level the model has -> that level; a level it lacks -> the nearest one it has (ties go to the cheaper).
    /// * `"pragma"` -> on at the strongest level it has ([`request_effort`]).
    pub fn resolve(&self, requested: Option<&str>) -> EffortResolved {
        if !self.supported {
            return EffortResolved { enabled: false, effort: None };
        }
        let default = || EffortResolved { enabled: self.default_enabled || self.mandatory, effort: None };
        let Some(req) = request_effort(requested).map(str::trim).filter(|r| !r.is_empty()) else { return default() };
        match req {
            "none" | "off" => {
                if self.can_disable { EffortResolved { enabled: false, effort: None } } else { default() }
            }
            "on" => EffortResolved { enabled: true, effort: self.default_effort.clone() },
            level => {
                if self.efforts.is_empty() {
                    // A switch-only model: any level means "on".
                    return EffortResolved { enabled: true, effort: None };
                }
                if self.efforts.iter().any(|e| e == level) {
                    return EffortResolved { enabled: true, effort: Some(level.to_string()) };
                }
                // Unknown to us (ultra, persistent, a typo): the model's default.
                let Some(want) = rank(level) else { return default() };
                let best = self
                    .efforts
                    .iter()
                    .filter_map(|e| rank(e).map(|r| (r.abs_diff(want), r, e)))
                    .min_by_key(|(dist, r, _)| (*dist, *r))
                    .map(|(_, _, e)| e.clone());
                EffortResolved { enabled: true, effort: best }
            }
        }
    }
}

/// Price per million tokens, USD.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    #[serde(default)]
    pub input: Option<f64>,
    #[serde(default)]
    pub output: Option<f64>,
    #[serde(default)]
    pub cache_read: Option<f64>,
}

impl ModelPrice {
    pub fn is_free(&self) -> bool { self.input == Some(0.0) && self.output == Some(0.0) }
}

/// How a provider offers a faster tier of the same model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastKind {
    /// `service_tier: "priority"` style (OpenAI).
    ServiceTier,
    /// Route to the highest-throughput endpoint (OpenRouter `provider.sort = "throughput"`, `:nitro`).
    Throughput,
    /// The `claude` CLI's own fast mode.
    ClaudeFast,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FastCaps {
    pub kind: FastKind,
    /// Shown next to the switch ("about 2x faster, higher price").
    #[serde(default)]
    pub note: Option<String>,
}

/// Everything about a model that is not its id, name and window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCaps {
    #[serde(default)]
    pub reasoning: ReasoningCaps,
    /// Tool calling: `None` = unknown (assume yes), `Some(false)` = the model cannot run an agent loop.
    #[serde(default)]
    pub tools: Option<bool>,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub price: Option<ModelPrice>,
    /// The company that made the model (OpenRouter's author prefix: `z-ai`, `qwen`, `meta-llama`).
    #[serde(default)]
    pub vendor: Option<String>,
    /// Artificial Analysis Intelligence Index when known (decides the default guardrail preset).
    #[serde(default)]
    pub intelligence: Option<f32>,
    #[serde(default)]
    pub fast: Option<FastCaps>,
    #[serde(default)]
    pub open_weight: bool,
    /// What the model reads and writes besides text, from the catalog (`text`, `image`, `audio`, `video`, `file`).
    /// Empty = unknown (treat as text only). A provider asks for non-text output only when it is listed in
    /// `output_modalities` (a text-only model answers 404 to `modalities`). Additive: older peers leave them out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_modalities: Vec<String>,
    /// Explicit native facts (override table, provider APIs, backends) laid over what the fields above imply
    /// (docs/specs/capabilities.md §2; read them with `capability::model_facts`). Additive: older peers leave it out.
    #[serde(default, skip_serializing_if = "NativeFacts::is_empty")]
    pub native: NativeFacts,
}

impl ModelCaps {
    /// Can this model drive an agent (tool calling not known to be missing)?
    pub fn can_drive_agent(&self) -> bool { self.tools != Some(false) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(efforts: &[&str], mandatory: bool) -> ReasoningCaps {
        let e: Vec<String> = efforts.iter().map(|s| s.to_string()).collect();
        ReasoningCaps::from_levels(true, mandatory, None, &e, Some("high"), false)
    }

    #[test]
    fn levels_are_sorted_weakest_first_and_none_means_can_disable() {
        let c = caps(&["max", "xhigh", "high", "medium", "low", "none"], false);
        assert_eq!(c.efforts, ["low", "medium", "high", "xhigh", "max"]);
        assert!(c.can_disable && !c.mandatory);
        assert_eq!(c.choices().first().map(|c| c.value.as_str()), Some("none"));
    }

    #[test]
    fn a_missing_level_maps_to_the_nearest_the_model_has_and_ties_go_cheaper() {
        // Three levels, like a GLM model: max / high / low.
        let c = caps(&["max", "high", "low"], true);
        assert_eq!(c.resolve(Some("xhigh")).effort.as_deref(), Some("high"), "high and max are equally near: the cheaper wins");
        assert_eq!(c.resolve(Some("medium")).effort.as_deref(), Some("low"), "tie between low and high goes to the cheaper one");
        assert_eq!(c.resolve(Some("minimal")).effort.as_deref(), Some("low"));
        assert_eq!(c.resolve(Some("high")).effort.as_deref(), Some("high"));
    }

    #[test]
    fn off_is_refused_for_mandatory_models_and_a_switch_only_model_takes_any_level() {
        let c = caps(&["high", "low"], true);
        assert!(c.resolve(Some("none")).enabled, "cannot be switched off");
        let toggle = ReasoningCaps::from_levels(true, false, Some(true), &[], None, false);
        assert!(toggle.can_disable);
        assert_eq!(toggle.resolve(Some("high")), EffortResolved { enabled: true, effort: None });
        assert!(!toggle.resolve(Some("none")).enabled);
        assert_eq!(toggle.current(Some("none")).as_deref(), Some("none"));
    }

    #[test]
    fn pragma_is_the_strongest_level_for_the_model_and_never_a_level_of_it() {
        for (efforts, strongest) in [(&["max", "xhigh", "high", "medium", "low"][..], "max"), (&["low", "medium", "high"][..], "high"), (&["minimal"][..], "minimal")] {
            let c = caps(efforts, true);
            assert_eq!(c.resolve(Some("pragma")), EffortResolved { enabled: true, effort: Some(strongest.into()) });
            assert_eq!(c.resolve(Some(" Pragma ")).effort.as_deref(), Some(strongest));
            assert_eq!(c.resolve(request_effort(Some("pragma"))), c.resolve(Some("pragma")));
            assert_eq!(c.current(Some("pragma")).as_deref(), Some("pragma"));
            assert!(c.choices().iter().all(|x| x.value != "pragma"));
        }
        let toggle = ReasoningCaps::from_levels(true, false, Some(false), &[], None, false);
        assert_eq!(toggle.resolve(Some("pragma")), EffortResolved { enabled: true, effort: None }, "switch only: on");
        assert_eq!(ReasoningCaps::none().resolve(Some("pragma")), EffortResolved { enabled: false, effort: None }, "cannot reason: nothing");
        assert_eq!(ReasoningCaps::none().current(Some("pragma")).as_deref(), Some("pragma"));
        // Not a level: data that lists it is ignored.
        assert!(!EFFORT_ORDER.contains(&"pragma"));
        assert_eq!(caps(&["low", "pragma"], true).efforts, ["low"]);
        assert_eq!(effort_label("pragma"), "Pragma");
        // Everything else goes through as it is.
        assert_eq!((request_effort(None), request_effort(Some("high")), request_effort(Some("none"))), (None, Some("high"), Some("none")));
        assert_eq!(request_effort(Some("PRAGMA")), Some("max"));
    }

    #[test]
    fn a_model_that_cannot_reason_never_gets_a_reasoning_request() {
        let c = ReasoningCaps::none();
        assert_eq!(c.resolve(Some("high")), EffortResolved { enabled: false, effort: None });
        assert!(c.choices().is_empty());
    }
}
