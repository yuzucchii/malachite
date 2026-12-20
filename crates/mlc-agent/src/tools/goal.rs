//! `goal_done{evidence}` (docs/specs/autonomy.md §3.3): the worker tool that closes the agent's goal. Offered only to
//! an agent that has an active goal ([`AgentEnv::active_goal`]). `finish_task` ends one step, never the goal.
//!
//! Registered in `tools.rs` (package P5): [`GOAL_TOOLS`] in the tool lists, [`def`] in the definitions (only when
//! [`offered`]), and [`run`] in `run_tool`.

use super::{def, obj, ok, s_arg, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::ToolDef;
use serde_json::{json, Value};

/// The goal tools, in their stable order.
pub const GOAL_TOOLS: &[&str] = &["goal_done"];

/// The tool definition.
pub(crate) fn def_goal_done() -> ToolDef {
    def(
        "goal_done",
        "Your goal is met: close it with the evidence (what is now true and the check that shows it, e.g. the command that passed or the file that exists). Call it only when the whole goal is met, not after one step; `finish_task` ends a step. The owner is told.",
        obj(
            json!({
                "evidence": {"type": "string", "description": "What is now true and how you checked it, in one or two sentences."}
            }),
            &["evidence"],
        ),
    )
}

/// Every goal tool definition.
pub(crate) fn defs() -> Vec<ToolDef> { vec![def_goal_done()] }

/// Is `goal_done` offered to this agent (it has an active goal)?
pub(crate) async fn offered(env: &dyn AgentEnv, ctx: &AgentCtx) -> bool { env.active_goal(ctx).await.is_some() }

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "goal_done" => {
            let evidence = s_arg(input, "evidence")?.trim();
            if evidence.is_empty() {
                return Err("`evidence` is empty: say what is now true and the check that shows it".into());
            }
            env.goal_done(ctx, evidence).await.map(ok).map_err(|e| format!("{e:#}"))
        }
        other => Err(format!("unknown tool `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_definition_needs_evidence() {
        let d = super::def_goal_done();
        assert_eq!(d.name, "goal_done");
        assert_eq!(d.input_schema["required"], serde_json::json!(["evidence"]));
    }
}
