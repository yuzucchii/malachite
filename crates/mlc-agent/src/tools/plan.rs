//! `submit_plan` and `ask_user` (docs/specs/skills.md section 8; the design is round3-plan.md section P in its
//! Standard/Open form).
//!
//! Neither tool waits. The daemon posts a card and answers `HELD:` at once; the owner's answer comes back later as a
//! system message that resumes the agent. The model never writes UI: it sends small declarative JSON that
//! [`mlc_protocol::PlanInput`] and [`mlc_protocol::Form`] validate, with an error text that names the field and
//! shows the shape.

use super::{def, obj, ToolRun, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::decision::IfNoAnswer;
use mlc_protocol::{Form, FormTier, PlanInput, ToolDef};
use serde_json::{json, Value};

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("submit_plan",
            "Give the owner a short plan. With skill=name it completes that skill's load. Returns HELD when the owner must decide: end your turn.",
            obj(json!({
                "goal": {"type": "string", "maxLength": 300, "description": "One sentence, at most 300 characters; details go in the steps."},
                "steps": {"type": "array", "maxItems": 12, "items": {"type": "object", "properties": {
                    "what": {"type": "string", "maxLength": 300},
                    "tools": {"type": "array", "items": {"type": "string"}, "maxItems": 8},
                    "files": {"type": "array", "items": {"type": "string"}, "maxItems": 8}
                }, "required": ["what"]}},
                "skill": {"type": "string", "description": "The skill this plan is for."},
                "network": {"type": "boolean"},
                "if_no_answer": {"type": "string", "enum": ["approve", "reject"], "description": "What happens if the owner doesn't answer in time (default approve). Use reject for a risky plan."}
            }), &["goal", "steps"])),
        def("ask_user",
            "Ask the owner a few short questions as a card. Returns HELD at once; the answers arrive as a message. Give a question a `recommended` answer when you have one: it is taken if the owner doesn't answer in time.",
            obj(json!({
                "title": {"type": "string"},
                "questions": {"type": "array", "minItems": 1, "maxItems": 6, "items": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "snake_case"},
                    "type": {"type": "string", "enum": ["choice", "multi", "yes_no", "text", "number"]},
                    "label": {"type": "string"},
                    "options": {"type": "array", "items": {"type": "string"}, "description": "choice and multi only, 2 to 12."},
                    "help": {"type": "string"},
                    "min": {"type": "number"},
                    "max": {"type": "number"},
                    "required": {"type": "boolean"}
                }, "required": ["id", "type", "label"]}}
            }), &["questions"])),
    ]
}

/// Cut `ask_user`'s schema down to what `tier` accepts, so a mid-size model is not offered what the daemon would
/// refuse (and the definition costs fewer tokens).
pub(crate) fn narrow_ask_user(d: &mut ToolDef, tier: FormTier) {
    if tier == FormTier::Open {
        return;
    }
    let q = &mut d.input_schema["properties"]["questions"];
    q["maxItems"] = json!(tier.max_questions());
    let item = &mut q["items"]["properties"];
    item["type"]["enum"] = json!(["choice", "yes_no", "text"]);
    if let Some(o) = item.as_object_mut() {
        for k in ["min", "max", "default"] {
            o.remove(k);
        }
    }
}

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "submit_plan" => {
            let if_no_answer = match input.get("if_no_answer").and_then(Value::as_str).map(|s| s.trim().to_lowercase()) {
                None => IfNoAnswer::Approve,
                Some(s) if s == "approve" => IfNoAnswer::Approve,
                Some(s) if s == "reject" => IfNoAnswer::Reject,
                Some(other) => return Err(format!("if_no_answer is \"approve\" or \"reject\", not \"{other}\"")),
            };
            let mut input = input.clone();
            if let Some(o) = input.as_object_mut() {
                o.remove("if_no_answer");
            }
            let plan = PlanInput::from_tool_input(&input)?;
            let r = env.submit_plan_with(ctx, plan, if_no_answer).await.map_err(|e| format!("{e:#}"))?;
            Ok(ToolRun::from_reply(r))
        }
        "ask_user" => {
            let form = Form::from_tool_input(input, env.form_tier())?;
            let r = env.ask_user(ctx, form).await.map_err(|e| format!("{e:#}"))?;
            Ok(ToolRun::from_reply(r))
        }
        other => Err(format!("unknown tool `{other}`")),
    }
}
