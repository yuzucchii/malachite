//! What goes into the model's context at the start of a turn and each step, and how fast it gets there
//! (docs/specs/providers.md §9). **Owner: package CTX1 (`inject`).**
//!
//! Goals, in order: nothing is rebuilt that has not changed (the system prompt is assembled once per agent and
//! preset and reused byte for byte, so providers can cache the prefix); nothing is loaded that is not needed (small
//! models get a short window of recent turns plus the rolling summary, not 200 raw messages, and the repository map
//! is fetched on demand instead of up front); what has to be sent is small (budgets per preset).
//!
//! Phase-0 state: behaviour is what it was before presets.

use crate::env::AgentCtx;
use crate::prompt::{coordinator_system_prompt, PromptOptions};
use mlc_protocol::EffectiveTuning;

/// Cache of the assembled static part of the system prompt (owner decides the key and the contents).
#[derive(Default)]
pub(crate) struct InjectCache {}

/// The system prompt for one step. `role`: the Chordinator's role prompt (it replaces the worker prompt).
pub(crate) fn system(
    repo_map: Option<&str>,
    _cache: &mut InjectCache,
    ctx: &AgentCtx,
    spec_prompt: Option<&str>,
    opts: &PromptOptions,
    role: Option<&str>,
    eff: &EffectiveTuning,
) -> String {
    let mut s = match role {
        Some(role) => coordinator_system_prompt(ctx, role),
        None => crate::preset::system_prompt(eff.preset, ctx, opts),
    };
    if let Some(p) = spec_prompt.filter(|p| !p.trim().is_empty()) {
        s.push_str("\n\n## Your role (from the user who created you)\n");
        s.push_str(p.trim());
    }
    if let Some(map) = repo_map {
        s.push_str("\n\n## Repository map (snapshot of the project index; may be slightly stale)\n");
        s.push_str(map);
    }
    s
}

/// Tokens of repository map to inject at the start of the first turn (`None`: none). `configured` is
/// [`crate::AgentOptions::repo_map_budget`].
pub(crate) fn repo_map_budget(_eff: &EffectiveTuning, configured: Option<u32>, window: u32) -> Option<u32> {
    let budget = configured.unwrap_or_else(|| (window / 32).clamp(500, 4000));
    (budget > 0).then_some(budget)
}

/// Messages of the room to load into a fresh transcript (`configured` is [`crate::AgentOptions::history_limit`]).
pub(crate) fn history_limit(_eff: &EffectiveTuning, configured: u32) -> u32 { configured }
