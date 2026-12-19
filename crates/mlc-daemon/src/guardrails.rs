//! Which guardrail preset an agent runs with (docs/specs/providers.md §7.3). **Owner: package GR4
//! (`preset-default`).**
//!
//! Order: the agent's own choice, then the global default setting (`agents.guardrails.default`), then the system
//! category (agents that build Malachite's own features get High), then the model's intelligence
//! ([`GuardrailPreset::for_intelligence`]: 27 and up run free, the rest are guarded), and for a model with no known
//! intelligence a guess from its name, size and price ([`mlc_providers::intelligence`]). Phase-0 state: a stub.

use crate::core::Core;
use mlc_protocol::*;

pub(crate) fn resolve(_core: &Core, _info: &AgentInfo, _model: Option<&ModelInfo>) -> (GuardrailPreset, PresetSource) { (GuardrailPreset::Basic, PresetSource::Setting) }
