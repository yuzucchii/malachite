//! Workflows: phases (waves) of focused tasks (`mlc_protocol::workflow`, docs/specs/pragma-engine.md §9).
//!
//! `run_workflow` hands the daemon a [`WorkflowSpec`]; `steer_workflow` answers a running one when it asks (failed tasks, a
//! phase whose tasks are not written yet) or changes what has not started; `workflow_status` shows it; `cancel_workflow`
//! stops it.
//!
//! The descriptions are part of the harness input: they say how a workflow behaves, and what a good task looks like.
//! *When* to use one and how to plan it is the prompt's (`prompts/pragma.md`). Claude Code cuts the description of an MCP
//! tool at 2,048 characters, so none is longer. [`run`] turns the model's arguments into the contract's types (errors name
//! the place and the field, not serde), lets [`WorkflowSpec::validate`] refuse vague work with everything there is to fix,
//! expands lists, and hands the rest to the daemon.

use super::{def, obj, ok, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::usage::format_usd;
use mlc_protocol::workflow::review::REVIEWS_OFF;
use mlc_protocol::workflow::steer::{Act, MAX_NOTE_CHARS};
use mlc_protocol::workflow::{MAX_PHASES, MAX_TASKS, MAX_TASK_CHARS};
use mlc_protocol::{
    FindingState, GuardrailPreset, OnFailure, PhaseSpec, PhaseState, RequirementState, ReviewSpec, Steer, TaskDecision, TaskRole, TaskSpec, TaskState, TaskStatus, ToolDef, WorkflowSpec,
    WorkflowState, WorkflowStatus,
};
use serde_json::{json, Map, Value};
use std::borrow::Cow;

pub const WORKFLOW_TOOLS: &[&str] = &["run_workflow", "steer_workflow", "workflow_status", "cancel_workflow"];

// ─────────────────────────────── the definitions ──────────────────────────────

/// The schema of `phases`. `words`: with descriptions (`run_workflow`; `steer_workflow` points there).
fn phases_schema(words: bool, description: &str) -> Value {
    let text = |d: &str| if words { json!({"type": "string", "description": d}) } else { json!({"type": "string"}) };
    let list = |d: &str| if words { json!({"type": "array", "items": {"type": "string"}, "description": d}) } else { json!({"type": "array", "items": {"type": "string"}}) };
    let efforts = json!(["low", "medium", "high", "xhigh", "max"]);
    let effort = if words {
        json!({"type": "string", "enum": efforts, "description": "low: mechanical. medium: clear and familiar. high: normal for real code. xhigh, max: design, unknown causes, concurrency, security."})
    } else {
        json!({"type": "string", "enum": efforts})
    };
    json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "properties": {
                "name": text("Handle, unique in the workflow: `groundwork`, `build`, `integrate`."),
                "goal": text("What is true when the whole phase is done."),
                "tasks": {
                    "type": "array",
                    "description": if words { "One agent each, all at the same time. Leave out (never in the first phase) when you can only write them after seeing results." } else { "The tasks, with the fields of run_workflow." },
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": text("Handle that says what this agent is (`import-api`, `break-parser`), unique in the workflow: it becomes the agent's name."),
                            "goal": text("One sentence: what is true when this agent is done."),
                            "task": text("The complete instruction: what to do, where, the names and signatures to use, how it fits with its neighbours, what to leave alone."),
                            "acceptance": text("How anyone can tell: a command and what it must print, a file and what it must contain. For a report: the questions it must answer, with evidence."),
                            "writes": list("Files, or folders ending in /, that only this agent changes. [] when it only reports: then nothing it changes is merged."),
                            "check": text("One command Malachite runs in the agent's copy after it reports: exit code 0 = done, else the agent gets the output. Only its own part (`cargo test -p api login`), and run it once yourself first. Leave out when no command can tell."),
                            "effort": effort,
                            "each": list("The same task for many slices: one agent per entry. Write {item} in goal, task, acceptance, writes and check where the entry goes. An entry may name several files."),
                            "each_from": text("Name of another task whose agents report a list: one agent per entry, {item} as with `each`. Say in that task what one entry is."),
                            "needs": list("Tasks or phases that must be done first. Leave out: every earlier phase. []: nothing, start at once.")
                        },
                        "required": ["name", "goal", "task", "acceptance", "writes", "effort"],
                        "additionalProperties": false
                    }
                },
                "review": review_schema(
                    words,
                    "Fresh agents try to prove each task of this phase wrong before its work is merged; what they prove goes back to its agent, then others look again. {} is a good default.",
                    "How to attack, one fresh agent per angle and task: \"Send empty, huge and malformed input to every new route.\" Default: use it for real, then what its author did not mention.",
                )
            },
            "required": ["name", "goal"],
            "additionalProperties": false
        }
    })
}

fn review_schema(words: bool, description: &str, angles: &str) -> Value {
    let mut s = json!({
        "type": "object",
        "properties": {
            "angles": {"type": "array", "items": {"type": "string"}},
            "rounds": {"type": "integer", "minimum": 0, "maximum": 5},
            "effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"]}
        },
        "additionalProperties": false
    });
    if words {
        s["description"] = json!(description);
        s["properties"]["angles"]["description"] = json!(angles);
        s["properties"]["rounds"]["description"] = json!("Most looks. Default 3; it ends when nothing is left. 0: no review.");
    }
    s
}

pub(crate) fn defs() -> Vec<ToolDef> {
    let run = format!(
        "Start a swarm: PHASES in order, each with tasks that run at the same time, one new agent per task. A task starts when every earlier phase is done (or what its `needs` names), from your branch with all finished work merged in. So `commit` first, and put work that needs a result into a later phase.\n\
An agent sees the `requirements`, `context` and its own task: nothing of this conversation, nothing of the other tasks.\n\
A task is done when its agent has reported, its `check` passes and its work is on your branch. An agent that crashes, goes silent or fails its check is sent back, then replaced once; what is left is asked of you.\n\
The same job over many files or cases: ONE task with `each`, not many copies. A list that another task finds: `each_from`.\n\
A phase you cannot write yet: give its `name` and `goal` and leave `tasks` out. The workflow wakes you there with the results; answer with steer_workflow.\n\
Two tasks that can run at the same time must not own the same file in `writes`. A file everybody needs (a registry, a manifest) belongs to one task, or to an earlier or later phase.\n\
A thin task is refused, with a list of everything to fix. \"Work on the backend\" is not a task; \"In crates/api/src/routes.rs add GET /health that returns 200, with a test next to the others\" is one.\n\
One workflow at a time, at most {MAX_PHASES} phases and {MAX_TASKS} agents. After it started, END YOUR TURN: never wait or poll, its messages arrive here."
    );
    vec![
        def("run_workflow", &run,
            obj(json!({
                "name": {"type": "string", "description": "Short handle: a-z, 0-9 and `-`, at most 32 characters."},
                "goal": {"type": "string", "description": "One sentence: what is true when all of it is done."},
                "requirements": {"type": "array", "items": {"type": "string"}, "description": "What the owner asked for, in the owner's own words, one demand per entry. Every agent gets them, and at the end each one is shown to be met or not."},
                "context": {"type": "string", "description": "What every agent must know, sent to each before its task: the facts you found (paths, names, commands that work, what was broken before), the conventions, the limits. Say it here once, not in every task."},
                "phases": phases_schema(true, "In order."),
                "review": review_schema(
                    true,
                    "How fresh agents attack the whole result after the last phase; what they prove is repaired, then others look again. Runs by default when anything was merged.",
                    "How to attack, one fresh agent per angle; give ones that fit this job: \"Import real spreadsheets: quotes, accents, 100,000 rows.\" Default: use it like the owner, and break it. One more agent always rules on each of the `requirements`.",
                )
            }), &["name", "goal", "requirements", "context", "phases"])),
        def("steer_workflow",
            "Answer your workflow when it asks you, or change what has not started yet while it runs. Everything is optional; with nothing at all it goes on as planned.\n\
Decide a failed task only after you found the cause: read its room, the output of its check, its files. A retry with the same words fails the same way.\n\
`phases` replaces EVERY phase that has not started: give all that should still run, in order, with new task names (a phase you write tasks for now keeps its name); [] plans nothing more. Leave it out to keep the plan.\n\
Commit your own edits first: new agents start from your last commit. Then END YOUR TURN.",
            obj(json!({
                "decide": {"type": "array", "description": "What becomes of tasks that wait for a decision (or still run).", "items": {
                    "type": "object",
                    "properties": {
                        "task": {"type": "string", "description": "Name of the task."},
                        "do": {"type": "string", "enum": ["retry", "accept", "skip"], "description": "retry: a fresh agent does it, from your branch as it is now. accept: its result is taken as it is and merged. skip: the workflow does without it, and what needs it starts anyway."},
                        "note": {"type": "string", "description": "retry: what was wrong or missing, for the next agent. accept, skip: why."},
                        "effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"], "description": "retry: another effort."}
                    },
                    "required": ["task", "do", "note"],
                    "additionalProperties": false
                }},
                "phases": phases_schema(false, "Everything that should still run, in order; the fields mean what they mean in run_workflow."),
                "context": {"type": "string", "description": "What you decided, and facts later agents need: added to what each of them is told."},
                "review": review_schema(false, "", "")
            }), &[])),
        def("workflow_status",
            "Your workflows: phases, tasks, what each one does or waits for, what reviews found. You do not need it to wait: you are woken when you are needed, and at the end. Give an id for one workflow.",
            obj(json!({ "id": {"type": "string", "description": "Workflow id (wf_...). Default: all of yours."} }), &[])),
        def("cancel_workflow",
            "Stop a workflow you started: its running agents are cancelled and later phases never start. Work they already committed stays on their branches. Use it when the whole direction is wrong; to change only what comes next, use steer_workflow.",
            obj(json!({ "id": {"type": "string", "description": "Workflow id (wf_...)."} }), &["id"])),
    ]
}

/// What a workflow tool returns is read by a model: enough to act on, not a dump. The success text of
/// `workflow_status` is cut to this many characters.
const MAX_TEXT: usize = 6_000;
/// A task's summary in the status; the full summary is in the agent's room.
const SUMMARY_CHARS: usize = 160;
/// The closing report in the status of a finished workflow.
const REPORT_CHARS: usize = 1_200;
/// Longest id we pass to the daemon; ids are `wf_` and a 26-character ULID.
const MAX_ID_CHARS: usize = 64;
/// A retry without words is the same try again.
const MIN_NOTE_CHARS: usize = 20;

/// Effort values a model can be asked for; which ones a given model accepts is the daemon's to resolve.
const EFFORTS: &[&str] = &["none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `on_failure`, `max_parallel`, `pass_results`, `model` and `guardrails` are understood but not offered: the defaults are
/// right for a model, and a spec file may set them.
const WORKFLOW_KEYS: &[&str] = &["name", "goal", "requirements", "context", "phases", "review", "on_failure", "max_parallel"];
const PHASE_KEYS: &[&str] = &["name", "goal", "tasks", "review", "pass_results"];
const TASK_KEYS: &[&str] = &["name", "goal", "task", "acceptance", "writes", "check", "effort", "each", "each_from", "needs", "model", "guardrails"];
const REVIEW_KEYS: &[&str] = &["angles", "rounds", "effort"];
/// `decide` is also taken under the names models give it.
const DECIDE: &[&str] = &["decide", "decisions", "tasks"];
const STEER_KEYS: &[&str] = &["decide", "phases", "context", "review", "decisions", "tasks", "id"];
const DECISION_KEYS: &[&str] = &["task", "do", "note", "effort"];

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "run_workflow" => run_workflow(env, ctx, input).await,
        "steer_workflow" => steer_workflow(env, ctx, input).await,
        "workflow_status" => workflow_status(env, ctx, input).await,
        "cancel_workflow" => cancel_workflow(env, ctx, input).await,
        other => Err(format!("unknown tool `{other}`")),
    }
}

// ─────────────────────────────── run_workflow ─────────────────────────────────

async fn run_workflow(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let spec = parse_spec(input)?;
    // The teaching message is the tool error as it is: the model reads it and rewrites the spec.
    spec.validate()?;
    let status = env.start_workflow(ctx, spec.clone().expand()).await.map_err(|e| refusal(&e))?;
    Ok(ok(render_started(&status, &spec)))
}

fn plural(n: usize, one: &str) -> String { format!("{n} {one}{}", if n == 1 { "" } else { "s" }) }

/// The plan as it was written: a list is one line.
fn render_started(status: &WorkflowStatus, spec: &WorkflowSpec) -> String {
    let id = &status.id;
    let mut out = format!(
        "Started workflow {id} \"{}\": {} in {}. Goal: {}\n",
        spec.name,
        plural(spec.agent_count(), "agent"),
        plural(spec.phases.len(), "phase"),
        clip(&one_line(&spec.goal), 300),
    );
    let mut tail = String::new();
    if let Some(m) = &status.worker_model {
        let at_once = status.max_parallel.map(|n| format!(", at most {n} at once (how many really run follows this Mac's memory and the provider)")).unwrap_or_default();
        tail.push_str(&format!("The agents run on {m}{at_once}.\n"));
    }
    let off = status.notes.iter().any(|n| n.starts_with(REVIEWS_OFF));
    if !off && spec.review.as_ref().is_none_or(|r| r.rounds > 0) && spec.tasks().any(|t| !t.reports_only()) {
        tail.push_str("After the last phase fresh agents try to prove the whole result wrong, and what they prove is repaired.\n");
    }
    if spec.requirements.is_empty() {
        tail.push_str("Note: you gave no `requirements`, so nobody holds the result against the owner's words. Do it yourself before you report.\n");
    }
    for n in &status.notes {
        tail.push_str(&format!("Note: {}\n", clip(&one_line(n), 400)));
    }
    tail.push_str("Tell the owner in one or two lines what runs, then end your turn instead of waiting or polling: its messages will arrive here, when it needs you and when it is done. Edit no files meanwhile, the work of the agents is merged into your branch, and do not call finish_task: the job is not done yet. `workflow_status` shows progress, `steer_workflow` changes what has not started, `cancel_workflow` stops it.");
    for (i, p) in spec.phases.iter().enumerate() {
        if p.tasks.is_empty() {
            out.push_str(&format!("Phase {} \"{}\" (you write its tasks when the phases before are done): {}\n", i + 1, p.name, clip(&one_line(&p.goal), 200)));
            continue;
        }
        let review = if !off && p.review.as_ref().is_some_and(|r| r.rounds > 0) { ", each looked at by fresh agents" } else { "" };
        out.push_str(&format!("Phase {} \"{}\" ({}{review}): {}\n", i + 1, p.name, plural(p.tasks.len(), "task"), clip(&one_line(&p.goal), 200)));
        for t in &p.tasks {
            let many = match (&t.each_from, t.each.len()) {
                (Some(from), _) => format!(" (one agent per entry `{from}` reports)"),
                (None, n) if n > 0 => format!(" ({})", plural(n, "agent")),
                _ => String::new(),
            };
            out.push_str(&format!("  - {}{many}: {}\n", t.name, clip(&one_line(&t.goal), 200)));
        }
    }
    // The plan gives way, what to do now stays.
    format!("{}\n{tail}", cut(out.trim_end().to_string(), MAX_TEXT.saturating_sub(tail.len() + 1)))
}

/// Daemon refusals as they are, plus one line on what to do about it.
fn refusal(e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    let l = msg.to_lowercase();
    let hint = if l.contains("not available") || l.contains("disabled") || l.contains("not allowed") || l.contains("forbidden") {
        "You may not run workflows here: do the work yourself."
    } else if l.contains("limit") || l.contains("too many") || l.contains("at most") || l.contains("depth") {
        "Wait for running agents or workflows to finish (their results arrive as messages), or do the work yourself."
    } else {
        "Fix what the message says and call run_workflow again, or do the work yourself."
    };
    format!("{msg}\n{hint}")
}

// Parsing is done by hand rather than with serde so every error names the place (phase, task) and the field: the
// reader is a model that has to fix its call, and "invalid type: integer, expected a string at line 1" does not help.
// What a model means but writes in another shape (one string for a list, a list as a JSON string) is taken as meant.

fn parse_spec(input: &Value) -> Result<WorkflowSpec, String> {
    let top = input.as_object().ok_or("the arguments must be an object with `name`, `goal`, `requirements`, `context` and `phases`")?;
    let at = "the workflow";
    check_keys(top, WORKFLOW_KEYS, at)?;
    let on_failure = match opt_text(top, "on_failure", at)? {
        None => OnFailure::Ask,
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "ask" => OnFailure::Ask,
            "stop_all" => OnFailure::StopAll,
            "continue" => OnFailure::Continue,
            _ => return Err(format!("the workflow's `on_failure` must be `ask`, `continue` or `stop_all`, got `{}`", clip(s, 30))),
        },
    };
    let max_parallel = match top.get("max_parallel") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or("the workflow's `max_parallel` must be a whole number from 1")?),
    };
    if matches!(top.get("phases"), None | Some(Value::Null)) {
        return Err("the workflow has no `phases`: give an array of phases, each with a `name`, a `goal` and `tasks`".into());
    }
    Ok(WorkflowSpec {
        name: handle(top, at)?,
        goal: text(top, "goal", at)?,
        requirements: strings(top, "requirements", at)?.unwrap_or_default(),
        context: opt_text(top, "context", at)?.unwrap_or_default().trim().to_string(),
        phases: parse_phases(top, at)?,
        on_failure,
        max_parallel,
        review: review(top, at)?,
    })
}

fn parse_phases(o: &Map<String, Value>, at: &str) -> Result<Vec<PhaseSpec>, String> {
    let phases = list(o, "phases", at)?.unwrap_or_default();
    // Validation counts again; this bounds what a runaway call can make us walk.
    if phases.len() > 4 * MAX_PHASES {
        return Err(format!("a workflow has at most {MAX_PHASES} phases, this one has {}. Merge phases that do not depend on each other's results.", phases.len()));
    }
    phases.iter().enumerate().map(|(i, p)| parse_phase(i, p)).collect()
}

fn parse_phase(index: usize, v: &Value) -> Result<PhaseSpec, String> {
    let at0 = format!("phase {}", index + 1);
    let o = v.as_object().ok_or_else(|| format!("{at0} must be an object with `name`, `goal` and `tasks`"))?;
    let at = format!("phase {} (\"{}\")", index + 1, shown(o.get("name")));
    check_keys(o, PHASE_KEYS, &at)?;
    let pass_results = match o.get("pass_results") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(format!("{at}: `pass_results` must be true or false")),
    };
    // No tasks: the orchestrator writes them later (validation refuses that for the first phase).
    let tasks = list(o, "tasks", &at)?.unwrap_or_default();
    if tasks.len() > 2 * MAX_TASKS {
        return Err(format!("{at}: {} tasks, at most {MAX_TASKS} in the whole workflow. Give each agent a bigger, still single-purpose slice.", tasks.len()));
    }
    let tasks = tasks.iter().enumerate().map(|(j, t)| parse_task(&at, j, t)).collect::<Result<Vec<_>, _>>()?;
    Ok(PhaseSpec { name: handle(o, &at)?, goal: text(o, "goal", &at)?, tasks, pass_results, review: review(o, &at)? })
}

fn parse_task(phase_at: &str, index: usize, v: &Value) -> Result<TaskSpec, String> {
    let o = v.as_object().ok_or_else(|| format!("{phase_at}: task {} must be an object with `name`, `goal`, `task` and `acceptance`", index + 1))?;
    let at = match o.get("name") {
        Some(Value::String(_)) => format!("{phase_at}, task \"{}\"", shown(o.get("name"))),
        _ => format!("{phase_at}, task {}", index + 1),
    };
    check_keys(o, TASK_KEYS, &at)?;
    let model = opt_text(o, "model", &at)?.map(|m| model_ref(m, &at)).transpose()?;
    let guardrails = opt_text(o, "guardrails", &at)?.map(|g| guardrails(g, &at)).transpose()?;
    let each = strings(o, "each", &at)?;
    if each.as_ref().is_some_and(Vec::is_empty) {
        return Err(format!("{at}: `each` is an empty list: give one entry per agent, or leave it out for one agent"));
    }
    let name_list = |key: &str| -> Result<Option<Vec<String>>, String> { Ok(strings(o, key, &at)?.map(|l| l.iter().map(|n| n.trim_start_matches('@').to_ascii_lowercase()).collect())) };
    Ok(TaskSpec {
        name: handle(o, &at)?,
        goal: text(o, "goal", &at)?,
        task: text(o, "task", &at)?,
        acceptance: text(o, "acceptance", &at)?,
        model,
        effort: opt_text(o, "effort", &at)?.map(|e| effort(e, &at)).transpose()?,
        guardrails,
        needs: name_list("needs")?,
        each: each.unwrap_or_default(),
        each_from: opt_text(o, "each_from", &at)?.map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase()).filter(|s| !s.is_empty()),
        writes: strings(o, "writes", &at)?,
        check: opt_text(o, "check", &at)?.map(|c| c.trim().trim_matches('`').to_string()).filter(|c| !c.is_empty()),
        ..Default::default()
    })
}

/// `review`: an object, or what models write for one: `true`, `false`, one angle, a list of angles.
fn review(o: &Map<String, Value>, at: &str) -> Result<Option<ReviewSpec>, String> {
    let r = match o.get("review") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Bool(true)) => return Ok(Some(ReviewSpec::default())),
        Some(Value::Bool(false)) => return Ok(Some(ReviewSpec { rounds: 0, ..Default::default() })),
        Some(Value::Object(r)) => r,
        Some(Value::String(_) | Value::Array(_)) => return Ok(Some(ReviewSpec { angles: strings(o, "review", at)?.unwrap_or_default(), ..Default::default() })),
        Some(_) => return Err(format!("{at}: `review` must be an object with `angles`, `rounds` and `effort` ({{}} takes the defaults)")),
    };
    let at = format!("{at}, `review`");
    check_keys(r, REVIEW_KEYS, &at)?;
    let rounds = match r.get("rounds") {
        None | Some(Value::Null) => ReviewSpec::default().rounds,
        Some(v) => v.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or_else(|| format!("{at}: `rounds` must be a whole number from 0 to 5"))?,
    };
    Ok(Some(ReviewSpec { angles: strings(r, "angles", &at)?.unwrap_or_default(), rounds, effort: opt_text(r, "effort", &at)?.map(|e| effort(e, &at)).transpose()? }))
}

/// A key the schema does not have is almost always a misspelt one (`accept`, `passResults`): silently ignoring it
/// would drop the setting, so name it and list the right ones.
fn check_keys(o: &Map<String, Value>, allowed: &[&str], at: &str) -> Result<(), String> {
    match o.keys().find(|k| !allowed.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) => Err(format!("{at}: unknown field `{}`. The fields are: {}.", clip(k, 30), allowed.iter().map(|a| format!("`{a}`")).collect::<Vec<_>>().join(", "))),
    }
}

/// An array, also when it was sent as a JSON string.
fn list<'a>(o: &'a Map<String, Value>, key: &str, at: &str) -> Result<Option<Cow<'a, [Value]>>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => Ok(Some(Cow::Borrowed(a))),
        Some(Value::String(s)) if s.trim_start().starts_with('[') => match serde_json::from_str::<Vec<Value>>(s) {
            Ok(a) => Ok(Some(Cow::Owned(a))),
            Err(_) => Err(format!("{at}: `{key}` is a string that is not a complete JSON array: give the array itself")),
        },
        Some(_) => Err(format!("{at}: `{key}` must be an array")),
    }
}

/// A list of strings: trimmed, blank ones dropped; one string is a list of one.
fn strings(o: &Map<String, Value>, key: &str, at: &str) -> Result<Option<Vec<String>>, String> {
    let items = match o.get(key) {
        Some(Value::String(s)) if !s.trim_start().starts_with('[') => Cow::Owned(vec![Value::String(s.clone())]),
        _ => match list(o, key, at)? {
            None => return Ok(None),
            Some(l) => l,
        },
    };
    let mut out = Vec::with_capacity(items.len());
    for i in items.iter() {
        let s = i.as_str().ok_or_else(|| format!("{at}: every entry of `{key}` must be a string"))?.trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(Some(out))
}

/// A required string. Absent: an error that says what the field is for. Not a string: an error naming it. Blank
/// text passes through so `validate` can refuse it with its own message (which says what a good one looks like).
fn text(o: &Map<String, Value>, key: &str, at: &str) -> Result<String, String> {
    match o.get(key) {
        None | Some(Value::Null) => Err(format!("{at}: missing `{key}`. {}", what_for(key))),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => Err(format!("{at}: `{key}` must be a string. {}", what_for(key))),
    }
}

/// An optional string: absent or null is `None`; blank is kept so `validate` refuses it by name.
fn opt_text<'a>(o: &'a Map<String, Value>, key: &str, at: &str) -> Result<Option<&'a str>, String> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{at}: `{key}` must be a string")),
    }
}

/// A `name`: trimmed, lower-cased and a leading `@` dropped (agents are written that way elsewhere): a retry round
/// trip costs more than the correction. Anything else wrong with it is `validate`'s to say.
fn handle(o: &Map<String, Value>, at: &str) -> Result<String, String> {
    Ok(text(o, "name", at)?.trim_start_matches('@').to_ascii_lowercase())
}

fn what_for(key: &str) -> &'static str {
    match key {
        "name" => "It is a short lowercase handle of letters, digits and `-`, e.g. `map-routes`.",
        "goal" => "One sentence: what is true when the work is done.",
        "task" => "The complete instruction: what to do, where (files), what to use and not to touch. The agent sees nothing else.",
        "acceptance" => "How to tell it is done: files, tests, output.",
        "do" => "One of retry, accept, skip.",
        _ => "",
    }
}

fn model_ref(raw: &str, at: &str) -> Result<String, String> {
    let m = raw.trim();
    let shaped = m.split_once(':').is_some_and(|(p, model)| {
        !p.is_empty() && !model.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') && !m.chars().any(char::is_whitespace)
    });
    if shaped { Ok(m.to_string()) } else if m.is_empty() {
        Err(format!("{at}: `model` is empty: leave it out, the owner chooses the workers' model"))
    } else {
        Err(format!("{at}: `model` must look like `provider:model` (e.g. `z-ai:glm-5.2`), got `{}`. Better leave it out: the owner chooses the workers' model", clip(raw, 60)))
    }
}

fn effort(raw: &str, at: &str) -> Result<String, String> {
    let e = raw.trim().to_ascii_lowercase();
    if EFFORTS.contains(&e.as_str()) || e == mlc_protocol::PRAGMA { Ok(e) } else {
        Err(format!("{at}: `effort` must be one of {}, got `{}`", EFFORTS.join(", "), clip(raw, 30)))
    }
}

fn guardrails(raw: &str, at: &str) -> Result<GuardrailPreset, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "basic" => Ok(GuardrailPreset::Basic),
        "moderate" => Ok(GuardrailPreset::Moderate),
        "high" => Ok(GuardrailPreset::High),
        _ => Err(format!("{at}: `guardrails` must be basic, moderate or high, got `{}`", clip(raw, 30))),
    }
}

// ─────────────────────────────── steer_workflow ───────────────────────────────

async fn steer_workflow(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let top = input.as_object().ok_or("the arguments must be an object with `decide`, `phases`, `context` or `review`")?;
    let at = "steer_workflow";
    if let Some(k) = top.keys().find(|k| !STEER_KEYS.contains(&k.as_str())) {
        return Err(format!("{at}: unknown field `{}`. The fields are: `decide`, `phases`, `context`, `review`.", clip(k, 30)));
    }
    let id = id_arg(input, false)?;
    let key = DECIDE.iter().find(|k| top.contains_key(**k)).copied().unwrap_or(DECIDE[0]);
    let decided = match top.get(key) {
        // One decision without the list around it.
        Some(v @ Value::Object(_)) => vec![parse_decision(0, v)?],
        _ => list(top, key, at)?.unwrap_or_default().iter().enumerate().map(|(i, d)| parse_decision(i, d)).collect::<Result<Vec<_>, _>>()?,
    };
    let phases = if matches!(top.get("phases"), None | Some(Value::Null)) { None } else { Some(parse_phases(top, at)?) };
    let steer = Steer {
        tasks: decided,
        phases,
        context: opt_text(top, "context", at)?.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
        review: review(top, at)?,
    };
    let status = env
        .steer_workflow(ctx, id.as_deref(), steer.clone())
        .await
        .map_err(|e| format!("{e:#}\nNothing was changed. `workflow_status` shows how it stands; call steer_workflow again with all of it."))?;
    Ok(ok(render_steered(&status, &steer)))
}

fn parse_decision(index: usize, v: &Value) -> Result<TaskDecision, String> {
    let at = format!("`decide` {}", index + 1);
    let o = v.as_object().ok_or_else(|| format!("{at} must be an object with `task`, `do` and `note`"))?;
    if o.contains_key("acceptance") || o.contains_key("goal") {
        return Err(format!("{at} looks like a new task: new tasks go into a phase of `phases`; `decide` says what becomes of one that failed"));
    }
    check_keys(o, DECISION_KEYS, &at)?;
    let task = opt_text(o, "task", &at)?.unwrap_or_default().trim().trim_start_matches('@').to_ascii_lowercase();
    if task.is_empty() {
        return Err(format!("{at}: missing `task`: the name of the task you decide about"));
    }
    let at = format!("{at} (\"{}\")", clip(&task, 40));
    let act = match text(o, "do", &at)?.to_ascii_lowercase().as_str() {
        "retry" => Act::Retry,
        "accept" => Act::Accept,
        "skip" => Act::Skip,
        other => return Err(format!("{at}: `do` must be retry, accept or skip, got `{}`", clip(other, 30))),
    };
    let note = opt_text(o, "note", &at)?.unwrap_or_default().trim().to_string();
    if act == Act::Retry && note.chars().count() < MIN_NOTE_CHARS {
        return Err(format!("{at}: say in `note` what was wrong or missing (at least {MIN_NOTE_CHARS} characters). The next agent gets the same task and these words: without them it fails the same way."));
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(format!("{at}: `note` is longer than {MAX_NOTE_CHARS} characters: say what was missing, not the whole task again (a new task in `phases` takes {MAX_TASK_CHARS})."));
    }
    Ok(TaskDecision { task, act, note, effort: opt_text(o, "effort", &at)?.map(|e| effort(e, &at)).transpose()? })
}

fn render_steered(w: &WorkflowStatus, s: &Steer) -> String {
    let mut out = String::new();
    for d in &s.tasks {
        out.push_str(&match d.act {
            Act::Retry => format!("{}: a fresh agent does it again, with your words.\n", d.task),
            Act::Accept => format!("{}: its result is taken as it is and merged.\n", d.task),
            Act::Skip => format!("{}: the workflow does without it.\n", d.task),
        });
    }
    if s.context.is_some() {
        out.push_str("Every agent that starts from now on is told what you decided.\n");
    }
    let open: Vec<&str> = w.tasks().filter(|t| t.ask.is_some()).map(|t| t.name.as_str()).collect();
    if !open.is_empty() {
        out.push_str(&format!("Still waiting for a decision: {}. What needs them does not start before that.\n", open.join(", ")));
    }
    let running: Vec<&str> = w.phases.iter().filter(|p| p.state == PhaseState::Running).map(|p| p.name.as_str()).collect();
    if !running.is_empty() {
        out.push_str(&format!("Running now: {}.\n", running.iter().map(|n| format!("phase \"{n}\"")).collect::<Vec<_>>().join(", ")));
    }
    let next: Vec<String> = w
        .phases
        .iter()
        .filter(|p| p.state == PhaseState::Waiting && !p.tasks.iter().any(|t| t.state.is_finished()))
        .map(|p| if p.tasks.is_empty() { format!("\"{}\" (you write its tasks then)", p.name) } else { format!("\"{}\" ({})", p.name, plural(p.tasks.len(), "task")) })
        .collect();
    out.push_str(&if next.is_empty() {
        "Nothing more is planned after that: the workflow ends when what runs has ended, with a review of the whole result when anything was merged.\n".to_string()
    } else {
        format!("Next: {}.\n", next.join(", then "))
    });
    out.push_str("End your turn now: you are woken when you are needed, and at the end.");
    cut(out, MAX_TEXT)
}

// ─────────────────────────────── workflow_status ──────────────────────────────

async fn workflow_status(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let id = id_arg(input, false)?;
    let mut all = env.workflows(ctx).await.map_err(|e| format!("could not read your workflows: {e:#}"))?;
    if let Some(id) = id {
        return match all.iter().find(|w| w.id == id) {
            Some(w) => Ok(ok(render_status(std::slice::from_ref(w)))),
            None => Err(format!(
                "none of your workflows has the id `{}`. {}",
                clip(&id, 40),
                if all.is_empty() { "You have not started any.".to_string() } else { format!("Yours: {}.", all.iter().take(8).map(|w| w.id.as_str()).collect::<Vec<_>>().join(", ")) }
            )),
        };
    }
    if all.is_empty() {
        return Ok(ok("You have not started any workflows."));
    }
    // Newest first: that is the one being asked about.
    all.sort_by_key(|w| std::cmp::Reverse(w.created_ms));
    Ok(ok(render_status(&all)))
}

fn render_status(all: &[WorkflowStatus]) -> String {
    let full: Vec<String> = all.iter().map(|w| render_one(w, Detail::Tasks)).collect();
    let total: usize = full.iter().map(|s| s.len() + 1).sum();
    if total <= MAX_TEXT {
        return full.join("\n");
    }
    // Too much for one answer: the newest keeps its tasks (what went well in one line per phase when it is a big one), the
    // others shrink to their phases; a lone workflow that is still too long is cut by lines.
    let first = if full[0].len() > MAX_TEXT / 2 { render_one(&all[0], Detail::Open) } else { full[0].clone() };
    let mut parts: Vec<String> = all.iter().enumerate().map(|(i, w)| if i == 0 { first.clone() } else { render_one(w, Detail::Phases) }).collect();
    if all.len() > 1 {
        parts.push("(give an id to see one workflow with its tasks)".into());
    }
    cut(parts.join("\n"), MAX_TEXT)
}

/// How much of a workflow is shown.
#[derive(Clone, Copy, PartialEq)]
enum Detail {
    Tasks,
    /// Tasks that are not done, and a count of the others.
    Open,
    Phases,
}

fn render_one(w: &WorkflowStatus, detail: Detail) -> String {
    let (done, all) = w.progress();
    let mut out = format!("{} \"{}\" [{}] {done}/{all} tasks done: {}\n", w.id, one_line(&w.name), word_workflow(w.state), clip(&one_line(&w.goal), 160));
    if let Some(p) = &w.paused {
        out.push_str(&format!("  paused: {}\n", clip(&one_line(&p.why), 300)));
    }
    if let Some(wait) = &w.waiting {
        let merge = wait.merge.as_deref().map(|m| format!(" (merge {m})")).unwrap_or_default();
        out.push_str(&format!("  waiting: {}{merge}\n", clip(&one_line(&wait.text), 300)));
    }
    if let Some(p) = &w.pace {
        out.push_str(&format!("  pace: {}\n", clip(&one_line(p), 200)));
    }
    if w.spend.agents > 0 {
        let cost = if w.spend.micro_usd > 0 { format!(", {}", format_usd(w.spend.micro_usd)) } else { String::new() };
        out.push_str(&format!("  used: {}, {} tokens{cost}\n", plural(w.spend.agents as usize, "agent"), w.spend.tokens));
    }
    let open: Vec<_> = w.findings.iter().filter(|f| f.state == FindingState::Open).collect();
    if !w.findings.is_empty() {
        out.push_str(&format!("  reviews proved {}, {} open\n", plural(w.findings.len(), "defect"), open.len()));
        for f in open.iter().take(8) {
            out.push_str(&format!("    {} {}: {}\n", f.id, one_line(&f.place), clip(&one_line(&f.title), 120)));
        }
    }
    if !w.requirements.is_empty() {
        let n = |s: RequirementState| w.requirements.iter().filter(|r| r.state == s).count();
        out.push_str(&format!("  requirements: {} met, {} not met, {} not checked yet\n", n(RequirementState::Met), n(RequirementState::Open), n(RequirementState::Unchecked)));
    }
    for n in &w.notes {
        out.push_str(&format!("  note: {}\n", clip(&one_line(n), 400)));
    }
    for (i, p) in w.phases.iter().enumerate() {
        let cur = if i == w.current_phase && w.state == WorkflowState::Running { " <- now" } else { "" };
        let empty = if p.tasks.is_empty() { " (no tasks yet: you write them)" } else { "" };
        out.push_str(&format!("  phase {} \"{}\" [{}]{cur}: {}{empty}\n", i + 1, one_line(&p.name), word_phase(p.state), clip(&one_line(&p.goal), 120)));
        if detail == Detail::Phases {
            continue;
        }
        let mut well = 0;
        for t in &p.tasks {
            if detail == Detail::Open && (t.is_done() || t.state == TaskState::Waiting) && t.ask.is_none() {
                well += 1;
                continue;
            }
            let inset = if t.role == TaskRole::Checker { "      " } else { "    " };
            out.push_str(&format!("{inset}- {} [{}]{}\n", one_line(&t.name), word_task(t), task_note(t)));
        }
        if well > 0 {
            out.push_str(&format!("    ({well} more: done or not started)\n"));
        }
    }
    if let Some(r) = w.report.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push_str(&format!("  report: {}\n", clip(&one_line(r), REPORT_CHARS)));
    }
    out.trim_end().to_string()
}

fn task_note(t: &TaskStatus) -> String {
    if let Some(a) = &t.ask {
        return format!(": {} {}: {}", if a.owner { "the owner decides," } else { "YOU decide," }, a.fault.words(), clip(&one_line(&a.why), SUMMARY_CHARS));
    }
    match &t.state {
        TaskState::Done { summary } if !summary.trim().is_empty() => format!(": {}", clip(&one_line(summary), SUMMARY_CHARS)),
        TaskState::Failed { error } => format!(": {}", clip(&one_line(error), SUMMARY_CHARS)),
        _ => t.note.as_deref().map(|n| format!(": {}", clip(&one_line(n), SUMMARY_CHARS))).unwrap_or_default(),
    }
}

fn word_workflow(s: WorkflowState) -> &'static str {
    match s {
        WorkflowState::Running => "running",
        WorkflowState::Done => "done",
        WorkflowState::Failed => "failed",
        WorkflowState::Cancelled => "cancelled",
    }
}

fn word_phase(s: PhaseState) -> &'static str {
    match s {
        PhaseState::Waiting => "waiting",
        PhaseState::Running => "running",
        PhaseState::Done => "done",
        PhaseState::Failed => "failed",
    }
}

fn word_task(t: &TaskStatus) -> &'static str {
    match t.state {
        TaskState::Waiting => "waiting",
        TaskState::Running => "running",
        TaskState::Done { .. } => "done",
        TaskState::Failed { .. } if t.ask.is_some() => "needs a decision",
        TaskState::Failed { .. } => "failed",
        TaskState::Skipped if t.waived => "left out",
        TaskState::Skipped => "skipped",
        TaskState::Cancelled => "cancelled",
    }
}

// ─────────────────────────────── cancel_workflow ──────────────────────────────

async fn cancel_workflow(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let id = id_arg(input, true)?.ok_or("missing required string argument `id`: the workflow id (wf_...), see workflow_status")?;
    env.cancel_workflow(ctx, &id).await.map_err(|e| format!("{e:#}\nOnly the agent that started a workflow can cancel it; `workflow_status` lists yours."))?;
    Ok(ok(format!("Cancelled workflow {id}: its running agents are stopped and its later phases will not start. Work they already committed stays.")))
}

/// The `id` argument: absent or blank is `None`; a string with whitespace or an absurd length is refused before it
/// reaches the daemon.
fn id_arg(input: &Value, required: bool) -> Result<Option<String>, String> {
    let id = match input.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim()).filter(|s| !s.is_empty()),
        Some(_) => return Err("`id` must be a string (wf_...)".into()),
    };
    match id {
        Some(id) if id.chars().count() > MAX_ID_CHARS || id.chars().any(|c| c.is_whitespace() || c.is_control()) => {
            Err(format!("`id` `{}` is not a workflow id: ids look like wf_01J... (see workflow_status)", clip(id, 40)))
        }
        Some(id) => Ok(Some(id.to_string())),
        None if required => Err("missing required string argument `id`: the workflow id (wf_...), see workflow_status".into()),
        None => Ok(None),
    }
}

// ───────────────────────────────── helpers ────────────────────────────────────

fn one_line(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }

/// At most `max` characters, with an ellipsis when cut (on a character boundary).
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_string(); }
    let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
    t.push_str("...");
    t
}

/// A name from untrusted arguments, for an error message: bounded, one line.
fn shown(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.chars().filter(|c| !c.is_control()).take(40).collect(),
        _ => String::new(),
    }
}

/// At most `max` bytes, cut at whole lines with a note, so a long answer stays readable.
fn cut(s: String, max: usize) -> String {
    if s.len() <= max { return s; }
    const NOTE: &str = "... (cut: too long)";
    let mut out = String::new();
    for line in s.lines() {
        if out.len() + line.len() + 1 + NOTE.len() > max { break; }
        out.push_str(line);
        out.push('\n');
    }
    if out.is_empty() {
        // A single enormous line: cut on a character boundary.
        let mut end = max.saturating_sub(NOTE.len());
        while !s.is_char_boundary(end) { end -= 1; }
        out.push_str(&s[..end]);
    }
    out.push_str(NOTE);
    out
}
