//! The system prompt per guardrail preset (docs/specs/providers.md §7). **Owner: package GR1 (`preset-prompts`);
//! the harness guide of the High preset is written by GR2 as `prompts/high/*.md`.**
//!
//! * Basic: lean. Who you are, where you work, the facts the harness needs said once, the tool list. No process.
//! * Moderate: terse and directive for small models: one step at a time, read before you edit, verify, finish.
//! * High: Moderate plus the harness guide for building widgets and the GUI, as one stable (cacheable) block.
//!
//! The text is data (`prompts/*.md`, `include_str!`), assembled here. Phase-0 state: every preset still gets the
//! single prompt that existed before presets.

use crate::env::AgentCtx;
use crate::prompt::{external_system_prompt_with, harness_system_prompt_with, PromptOptions};
use mlc_protocol::GuardrailPreset;

/// System prompt of a chat-loop agent.
pub fn system_prompt(_preset: GuardrailPreset, ctx: &AgentCtx, opts: &PromptOptions) -> String {
    let _ = crate::guide::harness_guide; // High appends it (GR1)
    harness_system_prompt_with(ctx, opts)
}

/// Text appended to the system prompt of an external (Claude Code) agent.
pub fn external_prompt(_preset: GuardrailPreset, ctx: &AgentCtx, opts: &PromptOptions) -> String { external_system_prompt_with(ctx, opts) }
