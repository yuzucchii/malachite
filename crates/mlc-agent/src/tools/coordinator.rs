//! The Chordinator's tools (docs/specs/agentic-ui.md, Part 2): who is doing
//! what, bringing agents online, handing a request to a worker with the
//! memory ids that matter, and schedules. Offered only to the built-in
//! coordinator ([`crate::prompt::is_coordinator`]), which in turn gets no
//! worker tools: it coordinates, it does not edit, run or commit.

use super::{authorize, def, memory_ids, obj, ok, opt_s, opt_u, s_arg, PermissionUi, TResult};
use mlc_protocol::{PermissionSubject, PolicyDecision};
use crate::env::{AgentCtx, AgentEnv, CoordinatorAction};
use mlc_protocol::ToolDef;
use serde_json::{json, Value};

/// Coordination tools, in their stable order.
pub const COORDINATOR_TOOLS: &[&str] = &["agent_status", "agent_on", "assign_task", "schedule_add", "schedule_list", "schedule_remove"];

/// Everything the Chordinator is offered: its own tools plus rooms and memory.
pub(crate) const COORDINATOR_OFFERED: &[&str] = &[
    "list_channels", "read_channel", "post_message", "memory_search", "memory_get", "memory_write",
    "agent_status", "agent_on", "assign_task", "schedule_add", "schedule_list", "schedule_remove",
    // Making workers (when spawning is on): the Chordinator may hand work to agents that do not exist yet.
    "spawn_agent", "ask_child", "list_children", "fire_child",
];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("agent_status",
            "Every agent of this project with its state (busy, online, error, offline), what it is working on and when it was last active. Use it to answer \"who is doing what\" and to pick a worker; it is live state, not memory.",
            obj(json!({}), &[])),
        def("agent_on",
            "Bring an agent of this project online (like `/agent on @name`). Optionally hand it a message of this project once it is online (each agent gets a message at most once).",
            obj(json!({
                "agent": {"type": "string", "description": "The agent, as @name."},
                "message": {"type": "string", "description": "Id (msg_…) of a message to deliver once it is online."}
            }), &["agent"])),
        def("assign_task",
            "Hand the request you are answering to a worker agent (it must be online: use agent_on first). Search memory first (memory_search) and pass the ids of the records that matter: the worker reads them with memory_get instead of re-deriving them. An agent that already got the message (it was mentioned in it) is refused: it already does the work.",
            obj(json!({
                "agent": {"type": "string", "description": "The worker, as @name."},
                "task": {"type": "string", "description": "The complete, self-contained instruction (the worker does not see your conversation)."},
                "memory": {"type": "array", "items": {"type": "string"}, "maxItems": 16, "description": "Ids (mem_…) of relevant memory records; empty if none applies."}
            }), &["agent", "task", "memory"])),
        def("schedule_add",
            "Schedule a RECURRING bash command (5-field cron, local time, at most every 5 minutes). Its output is posted to the target: a #channel, an @agent's inbox, or the system channel when omitted. It keeps running until removed, so never use it to run something once or to look at something now: hand that to an agent with assign_task. Duplicates of an existing schedule are refused.",
            obj(json!({
                "cron": {"type": "string", "description": "5 fields: minute hour day-of-month month day-of-week, e.g. \"*/15 * * * *\"."},
                "command": {"type": "string", "description": "The bash command line."},
                "target": {"type": "string", "description": "#channel or @agent. Omit for the system channel."},
                "label": {"type": "string", "description": "A short name people recognize."}
            }), &["cron", "command", "label"])),
        def("schedule_list", "List the schedules with their number, cron, command, target, state and last run.", obj(json!({}), &[])),
        def("schedule_remove",
            "Remove a schedule by its number (see schedule_list).",
            obj(json!({ "id": {"type": "integer", "minimum": 1} }), &["id"])),
    ]
}

pub(crate) async fn run(
    env: &dyn AgentEnv,
    ctx: &AgentCtx,
    name: &str,
    input: &Value,
    ui: Option<&mut dyn PermissionUi>,
) -> TResult {
    let action = match name {
        "agent_status" => CoordinatorAction::Status,
        "agent_on" => {
            let deliver = match opt_s(input, "message") {
                Some(m) => Some(m.trim().parse().map_err(|_| format!("`{m}` is not a message id (msg_…)"))?),
                None => None,
            };
            CoordinatorAction::AgentOn { agent: s_arg(input, "agent")?.to_string(), deliver }
        }
        "assign_task" => {
            let task = s_arg(input, "task")?.trim().to_string();
            if task.is_empty() {
                return Err("`task` is empty: write the complete instruction for the worker".into());
            }
            CoordinatorAction::Assign { agent: s_arg(input, "agent")?.to_string(), task, memory: memory_ids(input, "memory")? }
        }
        "schedule_add" => {
            let command = s_arg(input, "command")?.to_string();
            authorize_schedule(env, ctx, &command, ui).await?;
            CoordinatorAction::ScheduleAdd {
                cron: s_arg(input, "cron")?.to_string(),
                command,
                target: opt_s(input, "target").map(str::to_string),
                label: s_arg(input, "label")?.to_string(),
            }
        }
        "schedule_list" => CoordinatorAction::ScheduleList,
        "schedule_remove" => {
            let id = opt_u(input, "id")
                .or_else(|| opt_s(input, "id").and_then(|s| s.trim().trim_start_matches('#').parse().ok()))
                .ok_or("missing schedule number `id`")?;
            CoordinatorAction::ScheduleRemove { id }
        }
        other => return Err(format!("unknown tool `{other}`")),
    };
    env.coordinate(ctx, action).await.map(ok).map_err(|e| format!("{e:#}"))
}

/// A scheduled command runs as the user, outside the sandbox, on a timer
/// (DECISIONS 91). Hard-locked commands are refused; anything else needs the
/// person's approval for this exact command (no "always allow" by prefix).
async fn authorize_schedule(env: &dyn AgentEnv, ctx: &AgentCtx, command: &str, ui: Option<&mut dyn PermissionUi>) -> Result<(), String> {
    let decision = match env.check_command(ctx, command).await {
        deny @ PolicyDecision::Deny { .. } => deny,
        _ => PolicyDecision::Ask {
            reason: "a scheduled command runs as you, outside the agent sandbox, every time it fires".into(),
            signature: format!("schedule_add {command}"),
        },
    };
    let subject = PermissionSubject::Tool { name: "schedule_add".into(), input: serde_json::json!({ "command": command }) };
    authorize(env, ctx, decision, subject, ui).await
}
