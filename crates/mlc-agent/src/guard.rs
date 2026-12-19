//! Guardrails of one agent turn (docs/specs/providers.md §7). **Owner: package GR3 (`guard`).**
//!
//! The chat loop asks this module before it does anything an agent could get wrong: which tools to offer, whether a
//! call may run (and in what shape), how long a result may be, and whether the agent is going in circles. What is
//! allowed depends on the preset in [`EffectiveTuning::preset`]; the core capabilities ([`CORE_TOOLS`]: version
//! control, spawning agents, finishing a task, rooms, memory) are offered in every preset. The policy engine's
//! hard locks sit below all of this and never change.
//!
//! Phase-0 state: every function is a pass-through, so behaviour is unchanged until GR3 fills them in.

use mlc_protocol::{AgentStats, EffectiveTuning, ToolDef};
use serde_json::Value;

/// Tools every agent keeps whatever its preset (docs/specs/providers.md §7.1).
pub const CORE_TOOLS: &[&str] = &[
    "vcs_status", "vcs_diff", "commit",
    "merge_conflicts", "show_version", "resolve_conflict", "ask_about_conflict", "finish_merge",
    "finish_task",
    "spawn_agent", "list_children", "fire_child",
    "list_channels", "read_channel", "post_message",
    "memory_search", "memory_get", "memory_write",
];

/// What the guard keeps between calls of one agent (reset per turn where it says so).
#[derive(Default)]
pub(crate) struct GuardState {
    // Owner (GR3) adds what it needs: recent calls for loop detection, files read this session, counters.
    pub tool_calls: u32,
    pub tool_errors: u32,
    pub loops: u32,
}

impl GuardState {
    /// A new turn starts: per-turn counters reset.
    pub fn begin_turn(&mut self) {
        self.tool_calls = 0;
        self.tool_errors = 0;
        self.loops = 0;
    }
}

/// What to do with a tool call.
#[allow(dead_code)] // GR3 returns `Rewrite` and `Deny`
pub(crate) enum Verdict {
    Allow,
    /// Run it with these (repaired or tightened) arguments instead.
    Rewrite(Value),
    /// Do not run it; the text is the tool result the model sees (say what to do instead).
    Deny(String),
}

/// The tools offered this turn: `defs` filtered for the preset (core tools always stay).
pub(crate) fn tools_for(_eff: &EffectiveTuning, defs: Vec<ToolDef>) -> Vec<ToolDef> { defs }

/// Model steps per turn for this preset (`default` is [`crate::AgentOptions::max_steps`]).
pub(crate) fn max_steps(_eff: &EffectiveTuning, default: u32) -> u32 { default }

/// Malformed tool arguments (small models write bad JSON): a repaired value, or `None` to report the error.
pub(crate) fn repair_arguments(_eff: &EffectiveTuning, _tool: &str, _raw: &str) -> Option<Value> { None }

/// The text of the result for arguments that could not be parsed or repaired.
pub(crate) fn invalid_arguments_message(_eff: &EffectiveTuning, _tool: &str, error: &str) -> String { format!("invalid JSON arguments: {error}") }

/// Before a call runs.
pub(crate) fn before_call(st: &mut GuardState, _eff: &EffectiveTuning, _tool: &str, _input: &Value) -> Verdict {
    st.tool_calls += 1;
    Verdict::Allow
}

/// After a call ran. `Some(text)` is appended to the result as a nudge ("you have read this file three times").
pub(crate) fn after_call(st: &mut GuardState, _eff: &EffectiveTuning, _tool: &str, is_error: bool, _output: &str) -> Option<String> {
    if is_error {
        st.tool_errors += 1;
    }
    None
}

/// Cut a tool result to what the preset allows into the transcript.
pub(crate) fn clip_result(_eff: &EffectiveTuning, output: String) -> String { output }

/// The turn's numbers for `AgentStats` (the compaction part is added by the caller).
pub(crate) fn take_stats(st: &mut GuardState, failed: bool) -> AgentStats {
    AgentStats { turns: 1, failed_turns: u32::from(failed), tool_calls: st.tool_calls, tool_errors: st.tool_errors, loops: st.loops, ..Default::default() }
}
