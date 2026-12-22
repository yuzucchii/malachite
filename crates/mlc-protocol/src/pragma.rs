//! Pragma: the effort level above the model's own levels (docs/specs/pragma.md).
//!
//! `AgentSpec::reasoning_effort = "pragma"` puts one agent in charge of swarms: its prompt teaches it to scout, plan
//! phases and run one swarm of agents per phase (`crate::workflow`). It is the *harness's* level, never the model's:
//!
//! * [`crate::ReasoningCaps`] never lists it, and no provider, CLI or ADK request may contain the word: what a request
//!   says is [`crate::reasoning::request_effort`] of the stored value (the strongest level the model has).
//! * Only the owner sets it, on an agent people made ([`block`]); a spawned agent is never on it.
//!
//! This module is names, settings and the rule who may be on Pragma. The prompt block is `mlc-agent`'s
//! `prompts/pragma.md`; the engine is `mlc-daemon`'s `workflow.rs`.

use crate::capability::HelperModel;
use crate::model::AgentSpec;
use crate::reasoning::{EffortChoice, ReasoningCaps, effort_label};
use crate::tuning::{AgentMeta, settings};
use crate::workflow::WorkflowId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The stored effort value.
pub const PRAGMA: &str = "pragma";

/// Workers of one workflow that run at once: default and bounds of [`settings::PRAGMA_MAX_PARALLEL`].
pub const DEFAULT_MAX_PARALLEL: u8 = 8;
pub const MIN_MAX_PARALLEL: u8 = 1;
pub const MAX_MAX_PARALLEL: u8 = 16;

/// Is this stored effort Pragma? (Case and spaces around it do not matter, like for every effort.)
pub fn is_pragma(effort: Option<&str>) -> bool { effort.is_some_and(|e| e.trim().eq_ignore_ascii_case(PRAGMA)) }

// ───────────────────────────── who may be on it ───────────────────────────────

/// Why an agent cannot be on Pragma. The daemon refuses with [`Block::reason`], and the slider shows the stop disabled
/// with the same words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Block {
    /// `@chordinator`: it has no workflow, merge or file tools, and its prompt is the owner's own file.
    Coordinator,
    /// An agent another agent started (a helper or a workflow's worker): no recursion.
    Spawned,
    /// The model cannot call tools.
    NoTools,
    /// `AgentTuning::spawn == Some(false)`.
    SpawnOffForAgent,
    /// `agents.spawn.enabled` is false, or `agents.spawn.max_depth` is 0.
    SpawnOff,
}

impl Block {
    pub fn reason(self) -> &'static str {
        match self {
            Block::Coordinator => "@chordinator hands work to other agents and cannot run a swarm itself: turn Pragma on for a worker agent.",
            Block::Spawned => "An agent that another agent started cannot be on Pragma.",
            Block::NoTools => "This model cannot call tools, so it cannot run a swarm.",
            Block::SpawnOffForAgent => "This agent may not spawn agents, and Pragma is made of spawned agents: allow it in the agent's settings first.",
            Block::SpawnOff => "Spawning agents is turned off for every agent (agents.spawn.enabled), and Pragma is made of spawned agents.",
        }
    }
}

/// What keeps an agent off Pragma, if anything. `tools` is [`crate::ModelCaps::tools`] of its model (`None`: unknown,
/// taken as yes). `spawn_on`: agents may spawn agents here (`None`: not known yet, taken as yes; the daemon knows).
pub fn block(spec: &AgentSpec, meta: &AgentMeta, tools: Option<bool>, spawn_on: Option<bool>) -> Option<Block> {
    if crate::mention::matches(&spec.name, crate::lifecycle::CHORDINATOR) {
        Some(Block::Coordinator)
    } else if meta.parent.is_some() || meta.workflow.is_some() {
        Some(Block::Spawned)
    } else if tools == Some(false) {
        Some(Block::NoTools)
    } else if spec.tuning.spawn == Some(false) {
        Some(Block::SpawnOffForAgent)
    } else if spawn_on == Some(false) {
        Some(Block::SpawnOff)
    } else {
        None
    }
}

// ───────────────────────────────── settings ───────────────────────────────────

/// The owner's Pragma settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PragmaSettings {
    /// The model workers run on ([`settings::PRAGMA_MODEL`]); `None`: a copy of the orchestrator's own model.
    pub model: Option<HelperModel>,
    /// Workers of one workflow at once ([`settings::PRAGMA_MAX_PARALLEL`]).
    pub max_parallel: u8,
    /// Ask before an agent goes to Pragma ([`settings::PRAGMA_ASK`]; the GUI's own preference).
    pub ask: bool,
}

impl Default for PragmaSettings {
    fn default() -> Self { Self { model: None, max_parallel: DEFAULT_MAX_PARALLEL, ask: true } }
}

impl PragmaSettings {
    /// Read the three stored values. An unreadable one is its default here; the daemon, which must never fall back to
    /// another model silently, reads the model with [`worker_model`] instead.
    pub fn from_values(model: Option<&Value>, max_parallel: Option<&Value>, ask: Option<&Value>) -> Self {
        Self { model: worker_model(model).unwrap_or(None), max_parallel: parallel(max_parallel), ask: ask.and_then(Value::as_bool).unwrap_or(true) }
    }
}

/// The stored [`settings::PRAGMA_MODEL`]: `None` when unset or `null` (a copy of the orchestrator's model). A value that
/// cannot be read is an error, not "unset".
pub fn worker_model(value: Option<&Value>) -> Result<Option<HelperModel>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match HelperModel::deserialize(v) {
            Ok(m) if !m.model.trim().is_empty() => Ok(Some(m)),
            _ => Err(format!(
                "{} must be null (a copy of the agent's own model) or a model: {{\"provider\": \"claude-code\", \"model\": \"sonnet\"}}",
                settings::PRAGMA_MODEL
            )),
        },
    }
}

/// The stored [`settings::PRAGMA_MAX_PARALLEL`]: clamped to 1..=16, the default when unset or not a number.
pub fn parallel(value: Option<&Value>) -> u8 {
    match value.and_then(Value::as_f64).filter(|n| n.is_finite()) {
        Some(n) => (n.round().clamp(f64::from(MIN_MAX_PARALLEL), f64::from(MAX_MAX_PARALLEL))) as u8,
        None => DEFAULT_MAX_PARALLEL,
    }
}

/// `SetSetting` of a Pragma key: refuse a value that would not be read as meant. Every other key is `Ok`.
pub fn check_setting(key: &str, value: &Value) -> Result<(), String> {
    match key {
        settings::PRAGMA_MODEL => worker_model(Some(value)).map(drop),
        settings::PRAGMA_MAX_PARALLEL => match value {
            Value::Null => Ok(()),
            v if v.as_u64().is_some_and(|n| (u64::from(MIN_MAX_PARALLEL)..=u64::from(MAX_MAX_PARALLEL)).contains(&n)) => Ok(()),
            _ => Err(format!("{key} must be a whole number from {MIN_MAX_PARALLEL} to {MAX_MAX_PARALLEL}")),
        },
        settings::PRAGMA_ASK => match value {
            Value::Null | Value::Bool(_) => Ok(()),
            _ => Err(format!("{key} must be true or false")),
        },
        _ => Ok(()),
    }
}

// ─────────────────────────── one turn, one worker ─────────────────────────────

/// An agent's turn on Pragma ([`crate::EffectiveTuning::pragma`]): what its prompt block and tools need. The daemon
/// fills it only when Pragma works for the agent now (it is stored, and nothing [`block`]s it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PragmaTurn {
    pub max_parallel: u8,
    /// The preset worker model as `provider:model`; `None`: a copy of the agent's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

/// An agent's place in a workflow ([`AgentMeta::workflow`]): written before the worker gets its task, so a restarted
/// daemon finds the worker of a task again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRole {
    pub id: WorkflowId,
    /// [`crate::workflow::TaskSpec::name`].
    pub task: String,
}

// ───────────────────────────── the slider's stops ─────────────────────────────

/// The stops of the effort slider for one model, weakest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortStops {
    /// The model's choices ([`ReasoningCaps::choices`]: Off where it can be switched off, then its levels, or Off / On),
    /// then Pragma when asked for. A model that does not reason has one stop with the value `""` before it.
    pub stops: Vec<EffortChoice>,
    /// The stop in force. `None`: the model's own default, which its data does not name.
    pub selected: Option<usize>,
}

/// The stops for a model with the stored effort `requested`. `pragma`: add the Pragma stop (the daemon has
/// `pragma.v1`); an agent that is on Pragma always has it.
pub fn effort_stops(caps: &ReasoningCaps, requested: Option<&str>, pragma: bool) -> EffortStops {
    let mut stops = caps.choices();
    if stops.is_empty() {
        stops.push(EffortChoice { value: String::new(), label: "Standard" });
    }
    let on = is_pragma(requested);
    if pragma || on {
        stops.push(EffortChoice { value: PRAGMA.into(), label: effort_label(PRAGMA) });
    }
    let selected = if on {
        Some(stops.len() - 1)
    } else {
        // `None` for a model that does not reason: its one stop.
        let value = caps.current(requested).unwrap_or_default();
        stops.iter().position(|s| s.value == value)
    };
    EffortStops { stops, selected }
}

/// What choosing the stop `value` stores in `AgentSpec::reasoning_effort`: `None` when it is what the model does on its
/// own, else the value.
pub fn stored_effort(caps: &ReasoningCaps, value: &str) -> Option<String> {
    if is_pragma(Some(value)) {
        return Some(PRAGMA.into());
    }
    if value.is_empty() || caps.current(None).as_deref() == Some(value) { None } else { Some(value.to_string()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AgentId;
    use crate::model::{PermissionMode, ProviderId};
    use serde_json::json;

    fn spec(name: &str) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: Some(PRAGMA.into()),
            tuning: Default::default(),
        }
    }

    fn levels(efforts: &[&str], default: Option<&str>) -> ReasoningCaps {
        let e: Vec<String> = efforts.iter().map(|s| s.to_string()).collect();
        ReasoningCaps::from_levels(true, !efforts.contains(&"none"), None, &e, default, false)
    }

    #[test]
    fn who_may_be_on_pragma() {
        let (ok, meta) = (spec("builder"), AgentMeta::default());
        assert_eq!(block(&ok, &meta, None, None), None, "unknown facts do not block");
        assert_eq!(block(&ok, &meta, Some(true), Some(true)), None);
        assert_eq!(block(&ok, &meta, Some(false), Some(true)), Some(Block::NoTools));
        assert_eq!(block(&ok, &meta, Some(true), Some(false)), Some(Block::SpawnOff));
        assert_eq!(block(&spec("Chordinator"), &meta, None, None), Some(Block::Coordinator));
        let child = AgentMeta { parent: Some(AgentId::new()), depth: 1, ..Default::default() };
        assert_eq!(block(&ok, &child, None, None), Some(Block::Spawned));
        let worker = AgentMeta { workflow: Some(WorkflowRole { id: "wf_x".into(), task: "map".into() }), ..Default::default() };
        assert_eq!(block(&ok, &worker, None, None), Some(Block::Spawned));
        let mut no = spec("careful");
        no.tuning.spawn = Some(false);
        assert_eq!(block(&no, &meta, None, None), Some(Block::SpawnOffForAgent));
        for b in [Block::Coordinator, Block::Spawned, Block::NoTools, Block::SpawnOffForAgent, Block::SpawnOff] {
            assert!(b.reason().ends_with('.'));
        }
    }

    #[test]
    fn settings_are_read_with_defaults_and_a_broken_model_is_an_error() {
        assert_eq!(PragmaSettings::from_values(None, None, None), PragmaSettings::default());
        assert_eq!(PragmaSettings::default(), PragmaSettings { model: None, max_parallel: 8, ask: true });
        let s = PragmaSettings::from_values(Some(&json!({"provider": "openrouter", "model": "z-ai/glm-5.2"})), Some(&json!(40)), Some(&json!(false)));
        assert_eq!(s.model, Some(HelperModel::new(ProviderId::OpenRouter, "z-ai/glm-5.2")));
        assert_eq!((s.max_parallel, s.ask), (16, false));
        assert_eq!((parallel(Some(&json!(0))), parallel(Some(&json!("x")))), (1, 8));
        assert_eq!(worker_model(Some(&Value::Null)), Ok(None));
        assert!(worker_model(Some(&json!("gpt"))).unwrap_err().contains(settings::PRAGMA_MODEL));
        assert!(worker_model(Some(&json!({"provider": "openrouter", "model": " "}))).is_err());
    }

    #[test]
    fn a_setting_that_would_not_be_read_as_meant_is_refused() {
        for ok in [json!(1), json!(16), Value::Null] {
            assert_eq!(check_setting(settings::PRAGMA_MAX_PARALLEL, &ok), Ok(()));
        }
        for bad in [json!(0), json!(17), json!(2.5), json!("8")] {
            assert!(check_setting(settings::PRAGMA_MAX_PARALLEL, &bad).unwrap_err().contains("1 to 16"), "{bad}");
        }
        assert!(check_setting(settings::PRAGMA_MODEL, &json!("auto")).is_err());
        assert!(check_setting(settings::PRAGMA_MODEL, &json!({"provider": "claude-code", "model": "opus"})).is_ok());
        assert!(check_setting(settings::PRAGMA_ASK, &json!("yes")).is_err());
        assert!(check_setting("ui.layout", &json!(3)).is_ok());
    }

    #[test]
    fn the_stops_are_the_models_choices_then_pragma() {
        let values = |s: &EffortStops| s.stops.iter().map(|c| c.value.clone()).collect::<Vec<_>>();
        let caps = levels(&["none", "low", "high", "max"], Some("high"));
        let s = effort_stops(&caps, Some("max"), true);
        assert_eq!(values(&s), ["none", "low", "high", "max", "pragma"]);
        assert_eq!((s.selected, s.stops[4].label), (Some(3), "Pragma"));
        assert_eq!(effort_stops(&caps, Some("pragma"), true).selected, Some(4));
        assert_eq!(effort_stops(&caps, None, false).stops.len(), 4, "an older daemon: no Pragma stop");
        assert_eq!(effort_stops(&caps, Some("pragma"), false).selected, Some(4), "an agent on it always shows it");
        // Switch only: Off / On, then Pragma.
        let switch = ReasoningCaps::from_levels(true, false, Some(true), &[], None, false);
        let s = effort_stops(&switch, None, true);
        assert_eq!((values(&s), s.selected), (vec!["none".to_string(), "on".into(), "pragma".into()], Some(1)));
        // No reasoning at all: one stop, then Pragma.
        let s = effort_stops(&ReasoningCaps::none(), None, true);
        assert_eq!((values(&s), s.selected), (vec![String::new(), "pragma".into()], Some(0)));
        assert_eq!(effort_stops(&ReasoningCaps::none(), Some("pragma"), true).selected, Some(1));
        // A default the data does not name.
        assert_eq!(effort_stops(&levels(&["low", "high"], None), None, true).selected, None);
    }

    #[test]
    fn a_stop_stores_none_for_the_default_and_the_value_otherwise() {
        let caps = levels(&["low", "high"], Some("high"));
        assert_eq!(stored_effort(&caps, "high"), None);
        let off_by_default = levels(&["none", "low", "high"], Some("high"));
        assert_eq!((stored_effort(&off_by_default, "none"), stored_effort(&off_by_default, "high").as_deref()), (None, Some("high")));
        assert_eq!(stored_effort(&caps, "low").as_deref(), Some("low"));
        assert_eq!(stored_effort(&caps, "pragma").as_deref(), Some("pragma"));
        assert_eq!(stored_effort(&ReasoningCaps::none(), ""), None);
        assert_eq!(stored_effort(&ReasoningCaps::none(), "pragma").as_deref(), Some("pragma"));
    }

    #[test]
    fn wire_shapes_are_small_and_old_json_parses() {
        let t = PragmaTurn { max_parallel: 8, worker: None };
        assert_eq!(serde_json::to_value(&t).unwrap(), json!({"max_parallel": 8}));
        let m: AgentMeta = serde_json::from_value(json!({"depth": 1})).unwrap();
        assert!(m.workflow.is_none());
        assert!(serde_json::to_value(AgentMeta::default()).unwrap().get("workflow").is_none());
    }
}
