//! Workflows: phases (waves) of focused tasks (`mlc_protocol::workflow`). **Owner: package WF2 (`tool-workflow`).**
//!
//! `run_workflow` hands the daemon a [`mlc_protocol::WorkflowSpec`]: ordered phases, each with tasks that run in
//! parallel, one agent per task with one clear goal; the next phase starts when the previous one is done and is told
//! what it produced. `workflow_status` shows progress, `cancel_workflow` stops one.
//!
//! The SCHEMAS below are final (the contracts package fixed them so the daemon, the CLI and the GUI could be built in
//! parallel). The DESCRIPTIONS are part of the harness input: they are where an agent learns to design a workflow as
//! waves of targeted tasks, so they are written to teach. [`run`] turns the model's arguments into a
//! [`WorkflowSpec`] (errors name the field, not serde), lets [`WorkflowSpec::validate`] refuse vague work with its
//! teaching message, and hands the rest to the daemon through `AgentEnv::start_workflow`.

use super::{def, obj, ok, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::{
    GuardrailPreset, OnFailure, PhaseSpec, PhaseState, TaskSpec, TaskState, ToolDef, WorkflowSpec, WorkflowState, WorkflowStatus,
};
use serde_json::{json, Map, Value};

pub const WORKFLOW_TOOLS: &[&str] = &["run_workflow", "workflow_status", "cancel_workflow"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("run_workflow",
            "Run a job as a WORKFLOW: PHASES (waves) of focused agents, each task one new agent. Use it when the work splits into independent pieces or into stages (survey several areas, then build on the findings, then verify). \
Design it as phases. One phase is a set of tasks that can run at the same time. The next phase starts only when the WHOLE previous phase is done, and by default it is told what the previous phase produced (each task's summary), so put work that needs earlier results in a later phase. \
Give EVERY task: ONE role (the task name says what the agent is, e.g. `map-routes`, `write-tests`); ONE goal (a sentence stating what is true when it is done); a self-contained `task` instruction (the agent sees nothing of your conversation or of its siblings: name the files to read and to change, the commands to run, what not to touch, the constraints); and `acceptance` (how anyone can tell it is done: files that exist, tests that pass, output to produce). \
Never give two tasks of one phase the same files to edit: they would overwrite each other; split by file or module, or put one in a later phase. Prefer many targeted agents over a few vague ones: a task like \"work on the backend\" is rejected, \"in crates/api/src/routes.rs add a /health route returning 200 and a test for it\" is not. Do not use it for one small job (do it yourself, or use spawn_agent for a single helper). \
Vague, thin or copy-pasted tasks are refused with a message saying what to fix; rewrite the spec and call again. Limits: 8 phases, 16 tasks per phase, 40 tasks. Workers start from your last commit, so commit first. When a phase is done its work is merged into your branch, and the next phase starts from there; a merge that needs a decision waits for you. After it starts, END YOUR TURN: you do not wait or poll, the workflow's report arrives here as a message when every phase is done (`workflow_status` shows progress, `cancel_workflow` stops it).",
            obj(json!({
                "name": {"type": "string", "description": "Short handle for the workflow: lowercase letters, digits and `-`, at most 32 characters."},
                "goal": {"type": "string", "description": "One sentence: what is true when the whole workflow is done."},
                "phases": {
                    "type": "array", "minItems": 1, "maxItems": 8,
                    "description": "The waves, in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Handle of the phase, unique in the workflow (e.g. `survey`, `build`, `verify`)."},
                            "goal": {"type": "string", "description": "What is true when every task of this phase is done."},
                            "pass_results": {"type": "boolean", "description": "Tell the next phase's tasks what this phase produced (each task's summary). Default true."},
                            "tasks": {
                                "type": "array", "minItems": 1, "maxItems": 16,
                                "description": "Tasks that run in parallel, one agent each.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "name": {"type": "string", "description": "Handle of the task, unique across the whole workflow; it becomes the agent's name."},
                                        "goal": {"type": "string", "description": "One sentence (at least 12 characters): what is true when this agent is done."},
                                        "task": {"type": "string", "description": "The complete instruction (at least 60 characters): what to do, where, what to use and not to touch. The agent sees nothing else."},
                                        "acceptance": {"type": "string", "description": "How the agent and the next phase can tell it is done: files, tests, output."},
                                        "model": {"type": "string", "description": "Not used: the owner chooses the workers' model."},
                                        "effort": {"type": "string", "description": "Set it for every task, by difficulty: low for mechanical work, medium for clear work, high or xhigh for hard parts, max for design and review. Default: high."},
                                        "guardrails": {"type": "string", "enum": ["basic", "moderate", "high"], "description": "How guided the agent is. Default: chosen from its model."}
                                    },
                                    "required": ["name", "goal", "task", "acceptance"],
                                    "additionalProperties": false
                                }
                            }
                        },
                        "required": ["name", "goal", "tasks"],
                        "additionalProperties": false
                    }
                },
                "on_failure": {"type": "string", "enum": ["stop_all", "continue"], "description": "What a failed task does: stop_all (default) cancels the rest and ends the workflow; continue lets the phase finish and tells the next one what failed."}
            }), &["name", "goal", "phases"])),
        def("workflow_status",
            "Progress of the workflows you started: for each, its phases and tasks with their state and, when done, a one-line summary. Give an id for one workflow. You do not need to poll: the report arrives as a message when the workflow is done.",
            obj(json!({ "id": {"type": "string", "description": "Workflow id (wf_...). Default: all of yours."} }), &[])),
        def("cancel_workflow",
            "Stop a workflow you started: its running agents are cancelled and later phases never start. Work they already committed stays.",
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

/// Effort values a model can be asked for; which ones a given model accepts is the daemon's to resolve.
const EFFORTS: &[&str] = &["none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];

const WORKFLOW_KEYS: &[&str] = &["name", "goal", "phases", "on_failure"];
const PHASE_KEYS: &[&str] = &["name", "goal", "tasks", "pass_results"];
const TASK_KEYS: &[&str] = &["name", "goal", "task", "acceptance", "model", "effort", "guardrails"];

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "run_workflow" => run_workflow(env, ctx, input).await,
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
    let status = env.start_workflow(ctx, spec.clone()).await.map_err(|e| refusal(&e))?;
    Ok(ok(render_started(&status, &spec)))
}

fn render_started(status: &WorkflowStatus, spec: &WorkflowSpec) -> String {
    let id = &status.id;
    let mut out = format!(
        "Started workflow {id} \"{}\" with {} tasks in {} phases. Goal: {}\n",
        spec.name,
        spec.task_count(),
        spec.phases.len(),
        clip(&one_line(&spec.goal), 300),
    );
    for (i, p) in spec.phases.iter().enumerate() {
        out.push_str(&format!("Phase {} \"{}\" ({} tasks): {}\n", i + 1, p.name, p.tasks.len(), clip(&one_line(&p.goal), 200)));
        for t in &p.tasks {
            out.push_str(&format!("  - {}: {}\n", t.name, clip(&one_line(&t.goal), 200)));
        }
    }
    if let Some(m) = &status.worker_model {
        let at_once = status.max_parallel.map(|n| format!(", at most {n} at once")).unwrap_or_default();
        out.push_str(&format!("The agents run on {m}{at_once}.\n"));
    }
    for n in &status.notes {
        out.push_str(&format!("Note: {}\n", clip(&one_line(n), 400)));
    }
    out.push_str("Its report will arrive here as a message when every phase is done; end your turn now instead of waiting or polling. `workflow_status` shows progress and `cancel_workflow` stops it.");
    cut(out, MAX_TEXT)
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

fn parse_spec(input: &Value) -> Result<WorkflowSpec, String> {
    let top = input.as_object().ok_or("the arguments must be an object with `name`, `goal` and `phases`")?;
    check_keys(top, WORKFLOW_KEYS, "the workflow")?;
    let phases = match top.get("phases") {
        None | Some(Value::Null) => return Err("the workflow has no `phases`: give an array of phases, each with a `name`, a `goal` and `tasks`".into()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("the workflow's `phases` must be an array of phases".into()),
    };
    let on_failure = match opt_text(top, "on_failure", "the workflow")? {
        None => OnFailure::StopAll,
        Some(s) => match s.trim().to_ascii_lowercase().as_str() {
            "stop_all" => OnFailure::StopAll,
            "continue" => OnFailure::Continue,
            _ => return Err(format!("the workflow's `on_failure` must be `stop_all` or `continue`, got `{}`", clip(s, 30))),
        },
    };
    let mut spec = WorkflowSpec {
        name: handle(top, "the workflow")?,
        goal: text(top, "goal", "the workflow")?,
        phases: Vec::new(),
        on_failure,
        max_parallel: None,
    };
    // The caps are checked again by validate; this one bounds what a runaway call can make us walk.
    if phases.len() > mlc_protocol::workflow::MAX_PHASES {
        return Err(format!("a workflow has at most {} phases, this one has {}. Merge phases that do not depend on each other's results.", mlc_protocol::workflow::MAX_PHASES, phases.len()));
    }
    for (i, p) in phases.iter().enumerate() {
        spec.phases.push(parse_phase(i, p)?);
    }
    Ok(spec)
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
    let tasks = match o.get("tasks") {
        None | Some(Value::Null) => return Err(format!("{at}: the phase has no `tasks`: give an array with at least one task, one agent with one goal each")),
        Some(Value::Array(a)) => a,
        Some(_) => return Err(format!("{at}: `tasks` must be an array of tasks")),
    };
    if tasks.len() > mlc_protocol::workflow::MAX_TASKS_PER_PHASE {
        return Err(format!("{at}: {} tasks, at most {} run in one phase. Put the rest in a following phase.", tasks.len(), mlc_protocol::workflow::MAX_TASKS_PER_PHASE));
    }
    let mut phase = PhaseSpec { name: handle(o, &at)?, goal: text(o, "goal", &at)?, tasks: Vec::new(), pass_results };
    for (j, t) in tasks.iter().enumerate() {
        phase.tasks.push(parse_task(&at, j, t)?);
    }
    Ok(phase)
}

fn parse_task(phase_at: &str, index: usize, v: &Value) -> Result<TaskSpec, String> {
    let o = v.as_object().ok_or_else(|| format!("{phase_at}: task {} must be an object with `name`, `goal`, `task` and `acceptance`", index + 1))?;
    let at = match o.get("name") {
        Some(Value::String(_)) => format!("{phase_at}, task \"{}\"", shown(o.get("name"))),
        _ => format!("{phase_at}, task {}", index + 1),
    };
    check_keys(o, TASK_KEYS, &at)?;
    let model = opt_text(o, "model", &at)?.map(|m| model_ref(m, &at)).transpose()?;
    let effort = opt_text(o, "effort", &at)?.map(|e| effort(e, &at)).transpose()?;
    let guardrails = opt_text(o, "guardrails", &at)?.map(|g| guardrails(g, &at)).transpose()?;
    Ok(TaskSpec {
        name: handle(o, &at)?,
        goal: text(o, "goal", &at)?,
        task: text(o, "task", &at)?,
        acceptance: text(o, "acceptance", &at)?,
        model,
        effort,
        guardrails,
    })
}

/// A key the schema does not have is almost always a misspelt one (`accept`, `passResults`): silently ignoring it
/// would drop the setting, so name it and list the right ones.
fn check_keys(o: &Map<String, Value>, allowed: &[&str], at: &str) -> Result<(), String> {
    match o.keys().find(|k| !allowed.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) => Err(format!("{at}: unknown field `{}`. The fields are: {}.", clip(k, 30), allowed.iter().map(|a| format!("`{a}`")).collect::<Vec<_>>().join(", "))),
    }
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
        Err(format!("{at}: `model` must look like `provider:model` (e.g. `z-ai:glm-5.2`), got `{}`", clip(raw, 60)))
    }
}

fn effort(raw: &str, at: &str) -> Result<String, String> {
    let e = raw.trim().to_ascii_lowercase();
    if EFFORTS.contains(&e.as_str()) { Ok(e) } else {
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
    let full: Vec<String> = all.iter().map(|w| render_one(w, true)).collect();
    let total: usize = full.iter().map(|s| s.len() + 1).sum();
    if total <= MAX_TEXT {
        return full.join("\n");
    }
    // Too much for one answer: the newest keeps its tasks, the others shrink to their phases; a lone workflow
    // that is still too long is cut by lines.
    let mut parts: Vec<String> = all.iter().enumerate().map(|(i, w)| if i == 0 { full[0].clone() } else { render_one(w, false) }).collect();
    if all.len() > 1 {
        parts.push("(give an id to see one workflow with its tasks)".into());
    }
    cut(parts.join("\n"), MAX_TEXT)
}

fn render_one(w: &WorkflowStatus, tasks: bool) -> String {
    let (done, all) = w.progress();
    let mut out = format!("{} \"{}\" [{}] {done}/{all} tasks done: {}\n", w.id, one_line(&w.name), word_workflow(w.state), clip(&one_line(&w.goal), 160));
    if let Some(wait) = &w.waiting {
        let merge = wait.merge.as_deref().map(|m| format!(" (merge {m})")).unwrap_or_default();
        out.push_str(&format!("  waiting: {}{merge}\n", clip(&one_line(&wait.text), 300)));
    }
    for n in &w.notes {
        out.push_str(&format!("  note: {}\n", clip(&one_line(n), 400)));
    }
    for (i, p) in w.phases.iter().enumerate() {
        let cur = if i == w.current_phase && w.state == WorkflowState::Running { " <- now" } else { "" };
        out.push_str(&format!("  phase {} \"{}\" [{}]{cur}: {}\n", i + 1, one_line(&p.name), word_phase(p.state), clip(&one_line(&p.goal), 120)));
        if tasks {
            for t in &p.tasks {
                out.push_str(&format!("    - {} [{}]{}\n", one_line(&t.name), word_task(&t.state), task_note(&t.state)));
            }
        }
    }
    if let Some(r) = w.report.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push_str(&format!("  report: {}\n", clip(&one_line(r), REPORT_CHARS)));
    }
    out.trim_end().to_string()
}

fn task_note(s: &TaskState) -> String {
    match s {
        TaskState::Done { summary } if !summary.trim().is_empty() => format!(": {}", clip(&one_line(summary), SUMMARY_CHARS)),
        TaskState::Failed { error } => format!(": {}", clip(&one_line(error), SUMMARY_CHARS)),
        _ => String::new(),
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

fn word_task(s: &TaskState) -> &'static str {
    match s {
        TaskState::Waiting => "waiting",
        TaskState::Running => "running",
        TaskState::Done { .. } => "done",
        TaskState::Failed { .. } => "failed",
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
