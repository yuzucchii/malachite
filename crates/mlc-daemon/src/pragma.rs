//! Pragma, server side (docs/specs/pragma.md): who may be on it, what an agent's turn on it gets, and the model its
//! workers run on. The engine that runs the swarms is `workflow.rs`.
//!
//! * [`refusal`]: why an agent cannot be put on Pragma (`UpdateAgent`, `SpawnAgent`).
//! * [`turn`]: `EffectiveTuning::pragma`, `Some` only while Pragma is stored *and* works for the agent. An agent whose
//!   Pragma stopped working (spawning was turned off) keeps the stored value and runs like any other agent.
//! * [`worker_model`]: the preset of Settings, else a copy of the orchestrator's own model. A preset that cannot be used
//!   right now is an error that names the setting, never another model.

use crate::core::Core;
use mlc_protocol::pragma::{self, Block};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;

/// Agents may spawn agents here (`agents.spawn.enabled`, and a depth of at least 1).
pub(crate) fn spawn_on(core: &Core) -> bool {
    let l = crate::tuning::spawn_limits(core);
    l.enabled && l.max_depth > 0
}

/// Workers of one workflow at once (`agents.pragma.max_parallel`).
pub(crate) fn max_parallel(core: &Core) -> u8 { pragma::parallel(core.store.get_setting(settings::PRAGMA_MAX_PARALLEL).ok().flatten().as_ref()) }

/// Why an agent with this spec and bookkeeping cannot be on Pragma. `model`: its model, when known.
pub(crate) fn refusal(core: &Core, spec: &AgentSpec, meta: &AgentMeta, model: Option<&ModelInfo>) -> Option<Block> {
    pragma::block(spec, meta, model.and_then(|m| m.caps.tools), Some(spawn_on(core)))
}

/// Pragma is stored and nothing the daemon knows without asking a provider speaks against it.
pub(crate) fn is_on(core: &Core, info: &AgentInfo) -> bool {
    is_pragma(info.spec.reasoning_effort.as_deref()) && refusal(core, &info.spec, &crate::tuning::load_meta(core, info.id), None).is_none()
}

/// What an agent's turn gets when it is on Pragma and it works for it (`EffectiveTuning::pragma`).
pub(crate) fn turn(core: &Core, info: &AgentInfo, model: Option<&ModelInfo>) -> Option<PragmaTurn> {
    if !is_pragma(info.spec.reasoning_effort.as_deref()) || refusal(core, &info.spec, &crate::tuning::load_meta(core, info.id), model).is_some() {
        return None;
    }
    let preset = pragma::worker_model(core.store.get_setting(settings::PRAGMA_MODEL).ok().flatten().as_ref()).ok().flatten();
    Some(PragmaTurn { max_parallel: max_parallel(core), worker: preset.map(|m| format!("{}:{}", m.provider, m.model)) })
}

/// The provider and model of `orchestrator`'s workers. Errors are for the orchestrator and the owner: they name the
/// setting and say what is wrong.
pub(crate) async fn worker_model(core: &Core, orchestrator: &AgentInfo) -> Result<(ProviderId, String), String> {
    let stored = core.store.get_setting(settings::PRAGMA_MODEL).map_err(|e| format!("the setting {} could not be read: {e}", settings::PRAGMA_MODEL))?;
    let Some(preset) = pragma::worker_model(stored.as_ref())? else {
        return Ok((orchestrator.spec.provider.clone(), orchestrator.spec.model.clone()));
    };
    let name = format!("{}:{}", preset.provider, preset.model);
    let unusable = |why: String| {
        format!(
            "the workers' model set in Settings > Agents & context > Pragma ({} = {name}) cannot be used right now: {why}. The owner can choose another model there, or \"Same as the agent\".",
            settings::PRAGMA_MODEL
        )
    };
    if core.backend(&preset.provider).is_none() {
        return Err(unusable(format!("provider `{}` is not set up here", preset.provider)));
    }
    if !crate::spawn::has_usable_key(core, &preset.provider) {
        return Err(unusable(match &preset.provider {
            p if crate::adk::is_adk(p) => crate::adk::note(core),
            p if p.is_grok_cli() => crate::grok::note(),
            p => format!("provider `{p}` has no usable API key or sign-in"),
        }));
    }
    let model = crate::spawn::resolve_model(core, &preset.provider, preset.model.trim()).await.map_err(|e| unusable(e.to_string()))?;
    if crate::spawn::makes_media(core, &preset.provider, &model).await {
        return Err(unusable("it makes images, audio or video and cannot do a worker's task".into()));
    }
    if crate::tuning::model_info(core, &preset.provider, &model).await.is_some_and(|m| m.caps.tools == Some(false)) {
        return Err(unusable("it cannot call tools".into()));
    }
    Ok((preset.provider, model))
}
