//! Agents that spawn agents (docs/specs/providers.md §8). **Owner: package G1 (`tool-spawn`).**
//!
//! `spawn_agent` creates a child with its own room, branch and conversation and hands it a task; the child's
//! `finish_task` summary comes back to the parent as a message, so the parent ends its turn and is woken when
//! the work is done instead of waiting. `list_children` shows them; `fire_child` lets an underperforming one go.
//! The daemon enforces the limits ([`mlc_protocol::SpawnLimits`]) and decides the placement; this module only
//! turns the model's arguments into an [`mlc_protocol::SpawnChild`] and the answer into text.
//!
//! Phase-0 state: the schemas are final, `run` is a stub.

use super::{def, obj, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::ToolDef;
use serde_json::{json, Value};

pub const SPAWN_TOOLS: &[&str] = &["spawn_agent", "list_children", "fire_child"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("spawn_agent",
            "Create another agent to do a task in parallel or in a different way, and hand it the task. It gets its own room and branch and does not see your conversation: write a complete, self-contained instruction. Its summary arrives as a message when it finishes, so end your turn instead of waiting. Limits on depth and number apply; the result tells you if one is hit.",
            obj(json!({
                "task": {"type": "string", "description": "The complete instruction for the new agent."},
                "name": {"type": "string", "description": "A short lowercase name. Optional; one is made up if it is missing or taken."},
                "model": {"type": "string", "description": "provider:model for the child, e.g. `z-ai:glm-5.2` or `openrouter:deepseek/deepseek-v4.1-flash`. Default: your own model. Pick a cheaper or smaller one for simple work."},
                "effort": {"type": "string", "description": "Reasoning effort for the child: none, low, medium, high, xhigh or max, as its model supports. Default: the model's own."},
                "guardrails": {"type": "string", "enum": ["basic", "moderate", "high"], "description": "How guided the child is. Default: chosen from its model."},
                "memory": {"type": "array", "items": {"type": "string"}, "maxItems": 16, "description": "Ids (mem_…) of memory records the child should read first."}
            }), &["task"])),
        def("list_children",
            "The agents you spawned, with their state and, when finished, their summary.",
            obj(json!({}), &[])),
        def("fire_child",
            "Let go of an agent you spawned that is not performing: it stops, its work and history stay, and it will not be started again. Give the reason; it is recorded.",
            obj(json!({
                "agent": {"type": "string", "description": "The child, as @name."},
                "reason": {"type": "string", "description": "Why it is let go."}
            }), &["agent", "reason"])),
    ]
}

pub(crate) async fn run(_env: &dyn AgentEnv, _ctx: &AgentCtx, name: &str, _input: &Value) -> TResult {
    Err(format!("`{name}` is not implemented yet"))
}
