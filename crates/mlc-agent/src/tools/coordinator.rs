//! The Chordinator's tools (docs/specs/agentic-ui.md, Part 2): who is doing
//! what, bringing agents online, handing a request to a worker with the
//! memory ids that matter, schedules, and goals, nudges and subscriptions
//! (docs/specs/autonomy.md §3.3, §8.1). Offered only to the built-in
//! coordinator ([`crate::prompt::is_coordinator`]), which in turn gets no
//! worker tools: it coordinates, it does not edit, run or commit.

use super::{authorize, def, memory_ids, obj, ok, opt_s, opt_u, s_arg, PermissionUi, TResult};
use mlc_protocol::{PermissionSubject, PolicyDecision};
use crate::env::{AgentCtx, AgentEnv, CoordinatorAction};
use mlc_protocol::ToolDef;
use serde_json::{json, Value};

/// Coordination tools, in their stable order.
pub const COORDINATOR_TOOLS: &[&str] = &[
    "agent_status", "agent_on", "assign_task", "schedule_add", "schedule_list", "schedule_remove",
    // goals, nudges and subscriptions (docs/specs/autonomy.md §3.3, §8.1)
    "goal_set", "goal_clear", "nudge_set", "nudge_off", "nudge_agent", "watch_add", "watch_rm", "watch_list",
];

/// Everything the Chordinator is offered: its own tools plus rooms and memory.
pub(crate) const COORDINATOR_OFFERED: &[&str] = &[
    "list_channels", "read_channel", "post_message", "memory_search", "memory_get", "memory_write",
    "agent_status", "agent_on", "assign_task", "schedule_add", "schedule_list", "schedule_remove",
    "goal_set", "goal_clear", "nudge_set", "nudge_off", "nudge_agent", "watch_add", "watch_rm", "watch_list",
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
            "Schedule a RECURRING bash command, at most every 5 minutes, in local time. Its output is posted to the target: a #channel, an @agent's inbox, or the system channel when omitted. It keeps running until removed, so never use it to run something once or to look at something now: hand that to an agent with assign_task. Duplicates of an existing schedule are refused.",
            obj(json!({
                "when": {"type": "string", "description": "When it runs, in plain English: \"every 15 minutes\", \"every weekday at 9:30\", \"every day at 6pm\", \"every monday at 9\"."},
                "command": {"type": "string", "description": "The bash command line."},
                "target": {"type": "string", "description": "#channel or @agent. Omit for the system channel."},
                "label": {"type": "string", "description": "A short name people recognize."}
            }), &["when", "command", "label"])),
        def("schedule_list", "List the schedules with their number, timetable, command, target, state and last run.", obj(json!({}), &[])),
        def("schedule_remove",
            "Remove a schedule by its number (see schedule_list).",
            obj(json!({ "id": {"type": "integer", "minimum": 1} }), &["id"])),
        // ── goals, nudges and subscriptions (docs/specs/autonomy.md §3.3, §8.1) ──
        def("goal_set",
            "Give an agent of this project a goal to keep working toward. It gets the goal at once (it is turned on if offline), and each time it stops before the goal is met it is nudged to continue, with no tokens spent by you. It ends when the agent calls goal_done, with goal_clear, or at `until`. You are told when it finishes a step, fails, runs out of credit or waits 10 minutes for the owner. One goal per agent: a new one replaces the old.",
            obj(json!({
                "agent": {"type": "string", "description": "The agent, as @name."},
                "goal": {"type": "string", "description": "What must be true when it is done, complete and self-contained."},
                "until": {"type": "string", "description": "Optional end, in plain English: \"tomorrow at 6pm\", \"in 3 hours\"."}
            }), &["agent", "goal"])),
        def("goal_clear", "End an agent's goal.", obj(json!({ "agent": {"type": "string", "description": "The agent, as @name."} }), &["agent"])),
        def("nudge_set",
            "Check in with an agent on a timetable: it gets a short message (yours, or \"keep working on your current task\") at each time, when it is idle. At least 5 minutes apart. One per agent: a new one replaces the old.",
            obj(json!({
                "agent": {"type": "string", "description": "The agent, as @name."},
                "every": {"type": "string", "description": "In plain English: \"every 15 minutes\", \"every hour\", \"every weekday at 9:30\"."},
                "message": {"type": "string", "description": "Optional text of the check-in."}
            }), &["agent", "every"])),
        def("nudge_off", "Stop the timed check-ins of an agent.", obj(json!({ "agent": {"type": "string", "description": "The agent, as @name."} }), &["agent"])),
        def("nudge_agent",
            "Send an agent one specific next step now (posted in its room as you, and delivered to it). Use it when an agent is stuck or idle and you know what it should do next.",
            obj(json!({
                "agent": {"type": "string", "description": "The agent, as @name."},
                "text": {"type": "string", "description": "The next step, short and specific."}
            }), &["agent", "text"])),
        def("watch_add",
            "Be told when something happens to an agent of this project. Events within 20 seconds come to you as one message. You are already told automatically about agents you hand work to (assign_task, spawn_agent, goal_set): when they finish, fail, run out of credit or wait 10 minutes for the owner.",
            obj(json!({
                "agent": {"type": "string", "description": "The agent, as @name."},
                "on": {"type": "string", "description": "One of: idle, finished, failed, out_of_credit, online, offline, silent:<minutes> (at least 5), waiting:<minutes> (waits that long for the owner)."},
                "note": {"type": "string", "description": "Optional reminder to yourself, shown with the event."}
            }), &["agent", "on"])),
        def("watch_rm", "Stop being told about an agent, or end a goal or nudge you set, by its number (see watch_list).", obj(json!({ "id": {"type": "integer", "minimum": 1} }), &["id"])),
        def("watch_list",
            "The goals, timed check-ins and your subscriptions in this project (or for one agent), with their numbers.",
            obj(json!({ "agent": {"type": "string", "description": "Optional: only this agent, as @name."} }), &[])),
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
            // `when` in English (or a cron, which the daemon reads too); `cron` is still accepted (autonomy.md §1.6).
            let when = opt_s(input, "when").or_else(|| opt_s(input, "cron")).ok_or("missing `when`: say when it runs, like \"every weekday at 9:30\"")?;
            CoordinatorAction::ScheduleAdd {
                cron: when.trim().to_string(),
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
        "goal_set" => {
            let goal = s_arg(input, "goal")?.trim().to_string();
            if goal.is_empty() {
                return Err("`goal` is empty: say what must be true when it is done".into());
            }
            CoordinatorAction::GoalSet { agent: s_arg(input, "agent")?.to_string(), goal, until: opt_s(input, "until").map(|s| s.trim().to_string()) }
        }
        "goal_clear" => CoordinatorAction::GoalClear { agent: s_arg(input, "agent")?.to_string() },
        "nudge_set" => CoordinatorAction::NudgeSet {
            agent: s_arg(input, "agent")?.to_string(),
            every: opt_s(input, "every").map(|s| s.trim().to_string()).unwrap_or_else(|| "every 10 minutes".into()),
            message: opt_s(input, "message").map(|s| s.trim().to_string()),
        },
        "nudge_off" => CoordinatorAction::NudgeOff { agent: s_arg(input, "agent")?.to_string() },
        "nudge_agent" => {
            let text = s_arg(input, "text")?.trim().to_string();
            if text.is_empty() {
                return Err("`text` is empty: write the next step for the agent".into());
            }
            CoordinatorAction::NudgeAgent { agent: s_arg(input, "agent")?.to_string(), text }
        }
        "watch_add" => CoordinatorAction::WatchAdd {
            agent: s_arg(input, "agent")?.to_string(),
            on: mlc_protocol::watch::WatchOn::parse(s_arg(input, "on")?)?,
            note: opt_s(input, "note").map(|s| s.trim().to_string()),
        },
        "watch_rm" => {
            let id = opt_u(input, "id")
                .or_else(|| opt_s(input, "id").and_then(|s| s.trim().trim_start_matches('#').parse().ok()))
                .ok_or("missing watch number `id` (see watch_list)")?;
            CoordinatorAction::WatchRemove { id }
        }
        "watch_list" => CoordinatorAction::WatchList { agent: opt_s(input, "agent").map(|s| s.trim().to_string()) },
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
