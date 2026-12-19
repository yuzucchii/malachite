//! Per-agent tuning: what the daemon resolves for a turn (docs/specs/providers.md §5, §7). **Owner: package N3
//! (`effort-tuning`).**
//!
//! * [`effective`]: the [`EffectiveTuning`] `mlc-agent` follows: the agent's tuning, the settings, the model's
//!   capabilities (effort clamped to what the model offers, fast mode only where it exists), the preset from
//!   [`crate::guardrails`].
//! * Hooks at spawn and update: a changed model re-clamps the effort; the tuning is persisted in the settings table
//!   (`agent.<id>.tuning`) next to the spec.
//! * [`record_stats`]: one turn's numbers added to the agent's `AgentMeta::stats`.
//!
//! Phase-0 state: stubs.

use crate::core::Core;
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) async fn effective(_core: &Arc<Core>, _ctx: &AgentCtx) -> EffectiveTuning { EffectiveTuning::default() }

pub(crate) async fn record_stats(_core: &Arc<Core>, _ctx: &AgentCtx, _delta: AgentStats) {}
