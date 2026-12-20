//! Agents that spawn agents (docs/specs/providers.md §8). **Owner: package G1 (`tool-spawn`).**
//!
//! `spawn_agent` creates a child with its own room, branch and conversation and hands it a task; the child's
//! `finish_task` summary comes back to the parent as a message, so the parent ends its turn and is woken when
//! the work is done instead of waiting. `list_children` shows them; `fire_child` lets an underperforming one go.
//! The daemon enforces the limits ([`mlc_protocol::SpawnLimits`]) and decides the placement; this module only
//! turns the model's arguments into an [`mlc_protocol::SpawnChild`] and the answer into text.

use super::{def, memory_ids, obj, ok, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::{ChildInfo, GuardrailPreset, SpawnChild, ToolDef};
use serde_json::{json, Value};

pub const SPAWN_TOOLS: &[&str] = &["spawn_agent", "list_children", "fire_child"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("spawn_agent",
            "Create another agent and hand it ONE targeted task: a single role, a goal (what is true when it is done), acceptance criteria, and the files it alone may edit. It gets its own room and branch and does not see your conversation, so the instruction must be complete and self-contained (files, commands, constraints). Vague helpers (\"work on the backend\") are useless. For big work, plan phases: spawn every task of a phase that can run at once in one turn, then end your turn; each summary arrives as a message, and when the whole phase has reported, spawn the next one. Limits on depth and number apply; the result tells you if one is hit.",
            obj(json!({
                "task": {"type": "string", "description": "The complete instruction for the new agent: its goal, acceptance criteria, the files it may edit, and everything it needs to know."},
                "name": {"type": "string", "description": "A short lowercase name. Optional; one is made up if it is missing or taken."},
                "model": {"type": "string", "description": "provider:model for the child, e.g. `openrouter:deepseek/deepseek-v4.1-flash`. Default: your own model. Pick a cheaper or smaller one for simple work. Use a provider and model you have seen offered (an unknown one is refused with the list of what is available); never guess ids from memory. A model that generates images (`google-vertex:gemini-3.1-flash-image`, `google-vertex:gemini-2.5-flash-image`) only makes images from the task's prompt: use it for that and never for coding, shell or npm work. It has no tools; its images are saved into YOUR working copy under generated/<its name>/ and its report gives you the paths."},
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

/// A task is a prompt, not a document; beyond this it is almost certainly a pasted file.
const MAX_TASK_CHARS: usize = 20_000;
const MAX_NAME_CHARS: usize = 32;
const MAX_MEMORY: usize = 16;
const MAX_REASON_CHARS: usize = 1_000;
/// Width of the summary column in `list_children`.
const SUMMARY_CHARS: usize = 100;
/// Rows of `list_children`; the daemon caps children far below this, it is a bound on untrusted data.
const MAX_ROWS: usize = 64;

/// Effort values a model can be asked for (`mlc_protocol::reasoning`); which ones a given model accepts is the
/// daemon's to resolve, so an unsupported-but-known level is not refused here.
const EFFORTS: &[&str] = &["none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "spawn_agent" => spawn_agent(env, ctx, input).await,
        "list_children" => list_children(env, ctx).await,
        "fire_child" => fire_child(env, ctx, input).await,
        other => Err(format!("unknown tool `{other}`")),
    }
}

// ───────────────────────────────── spawn_agent ────────────────────────────────

async fn spawn_agent(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let req = parse_spawn(input)?;
    let child = env.spawn_child(ctx, req).await.map_err(|e| refusal("spawn_agent", &e))?;
    Ok(ok(render_spawned(&child)))
}

fn parse_spawn(input: &Value) -> Result<SpawnChild, String> {
    let task = str_arg(input, "task")?.ok_or("missing required string argument `task`")?;
    let task = task.trim();
    if task.is_empty() {
        return Err("`task` is empty: write the complete instruction for the new agent, it does not see your conversation".into());
    }
    let chars = task.chars().count();
    if chars > MAX_TASK_CHARS {
        return Err(format!("`task` is {chars} characters, the limit is {MAX_TASK_CHARS}: put the details in a file or a memory record and point the agent to it"));
    }
    let name = str_arg(input, "name")?.map(handle).transpose()?;
    let model = str_arg(input, "model")?.map(model_ref).transpose()?;
    let effort = str_arg(input, "effort")?.map(effort).transpose()?;
    let guardrails = str_arg(input, "guardrails")?.map(guardrails).transpose()?;
    let memory = memory_ids(input, "memory")?;
    if memory.len() > MAX_MEMORY {
        return Err(format!("`memory` lists {} ids, at most {MAX_MEMORY} are allowed", memory.len()));
    }
    // `{:?}` is the `mem_<ulid>` form the schema promises.
    let memory = memory.iter().map(|m| format!("{m:?}")).collect();
    Ok(SpawnChild { name, task: task.to_string(), model, effort, guardrails, memory, ..Default::default() })
}

/// A short lowercase handle. A leading `@` is accepted (agents are written that way everywhere else) and case is
/// folded rather than refused: a retry round trip costs more than the correction.
fn handle(raw: &str) -> Result<String, String> {
    let n = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    let valid = !n.is_empty()
        && n.chars().count() <= MAX_NAME_CHARS
        && n.starts_with(|c: char| c.is_ascii_alphanumeric())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid { Ok(n) } else {
        Err(format!("`name` must be a short handle of lowercase letters, digits, `-` and `_` (at most {MAX_NAME_CHARS} characters, starting with a letter or digit), got `{}`", clip(raw, 40)))
    }
}

/// `provider:model`. The model part may itself contain `:` (`ollama:llama3:8b`) and `/` (`openrouter:vendor/m`).
fn model_ref(raw: &str) -> Result<String, String> {
    let m = raw.trim();
    let shaped = m.split_once(':').is_some_and(|(p, model)| {
        !p.is_empty() && !model.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') && !m.chars().any(char::is_whitespace)
    });
    if shaped { Ok(m.to_string()) } else {
        Err(format!("`model` must look like `provider:model` (e.g. `z-ai:glm-5.2`), got `{}`", clip(raw, 60)))
    }
}

fn effort(raw: &str) -> Result<String, String> {
    let e = raw.trim().to_ascii_lowercase();
    if EFFORTS.contains(&e.as_str()) { Ok(e) } else {
        Err(format!("`effort` must be one of {}, got `{}`", EFFORTS.join(", "), clip(raw, 30)))
    }
}

fn guardrails(raw: &str) -> Result<GuardrailPreset, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "basic" => Ok(GuardrailPreset::Basic),
        "moderate" => Ok(GuardrailPreset::Moderate),
        "high" => Ok(GuardrailPreset::High),
        _ => Err(format!("`guardrails` must be basic, moderate or high, got `{}`", clip(raw, 30))),
    }
}

fn render_spawned(c: &ChildInfo) -> String {
    format!(
        "Spawned @{name}, a thread in the `spawned` forum of your project, running {provider}:{model}. It has started on the task and does not see your conversation. \
         Its finish_task summary will arrive as a message in your room mentioning you: end your turn now instead of waiting or polling, and you will be woken when it is done. \
         Until then `list_children` shows its state and `fire_child` lets it go if it gets stuck.",
        name = c.name, provider = c.provider, model = c.model,
    )
}

// ───────────────────────────────── list_children ──────────────────────────────

async fn list_children(env: &dyn AgentEnv, ctx: &AgentCtx) -> TResult {
    let children = env.children(ctx).await.map_err(|e| format!("could not list your children: {e:#}"))?;
    Ok(ok(render_children(&children)))
}

fn render_children(children: &[ChildInfo]) -> String {
    if children.is_empty() {
        return "You have not spawned any agents.".into();
    }
    let shown = &children[..children.len().min(MAX_ROWS)];
    let rows: Vec<[String; 4]> = shown
        .iter()
        .map(|c| {
            let summary = c.summary.as_deref().map(|s| clip(&one_line(s), SUMMARY_CHARS)).filter(|s| !s.is_empty());
            [format!("@{}", one_line(&c.name)), one_line(&format!("{}:{}", c.provider, c.model)), one_line(&c.status), summary.unwrap_or_else(|| "-".into())]
        })
        .collect();
    let head = ["NAME", "MODEL", "STATUS", "SUMMARY"];
    let mut w = head.map(str::len);
    for r in &rows {
        for (i, cell) in r.iter().enumerate() { w[i] = w[i].max(cell.chars().count()); }
    }
    let line = |cells: [&str; 4]| format!("{:<w0$}  {:<w1$}  {:<w2$}  {}", cells[0], cells[1], cells[2], cells[3], w0 = w[0], w1 = w[1], w2 = w[2]);
    let mut out = vec![line(head)];
    out.extend(rows.iter().map(|r| line([&r[0], &r[1], &r[2], &r[3]])));
    if children.len() > shown.len() { out.push(format!("... and {} more", children.len() - shown.len())); }
    out.join("\n")
}

// ───────────────────────────────── fire_child ─────────────────────────────────

async fn fire_child(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let agent = str_arg(input, "agent")?.map(|a| a.trim().trim_start_matches('@')).filter(|a| !a.is_empty());
    let agent = agent.ok_or("missing required string argument `agent`: the child as @name (see list_children)")?;
    let reason = str_arg(input, "reason")?.map(str::trim).filter(|r| !r.is_empty());
    let reason = reason.ok_or("missing required string argument `reason`: say why it is let go, the reason is recorded")?;
    let n = reason.chars().count();
    if n > MAX_REASON_CHARS {
        return Err(format!("`reason` is {n} characters, the limit is {MAX_REASON_CHARS}: one or two sentences are enough"));
    }
    let child = env.fire_child(ctx, &format!("@{agent}"), reason).await.map_err(|e| refusal("fire_child", &e))?;
    Ok(ok(format!(
        "Let go of @{name} ({provider}:{model}, was {status}). Reason recorded: {reason}\nIt has stopped and will not be started again; its work and history stay.",
        name = child.name, provider = child.provider, model = child.model, status = child.status,
    )))
}

// ───────────────────────────────── helpers ────────────────────────────────────

/// An optional string argument: absent, null or blank is `None`; anything but a string is an error naming it.
fn str_arg<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str()).filter(|s| !s.trim().is_empty())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// The daemon's refusal text unchanged, then one line on what to do about it.
fn refusal(tool: &str, e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    let l = msg.to_lowercase();
    let hint = if tool == "fire_child" {
        "Only the agent that spawned a child can let it go; `list_children` shows the names of yours."
    } else if l.contains("provider `") || l.contains("has no model") {
        // The model was the problem, not spawning: "not available" here must not read as "you may not spawn".
        "Spawning works: pick a provider:model from the list in this message and call spawn_agent again."
    } else if l.contains("depth") {
        "You are too deep in the chain of spawned agents: do this task yourself, or finish and report to the agent that spawned you."
    } else if l.contains("limit") || l.contains("too many") || l.contains("at most") || l.contains("max") {
        "Wait for a child to finish (its summary arrives as a message) or let a stuck one go with `fire_child`, then try again; or do the task yourself."
    } else if l.contains("forbidden") || l.contains("not allowed") || l.contains("disabled") || l.contains("not available") {
        "You may not spawn agents here: do the task yourself."
    } else {
        "Fix what the message says and try again, or do the task yourself."
    };
    format!("{msg}\n{hint}")
}

fn one_line(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }

/// At most `max` characters, with an ellipsis when cut (on a character boundary).
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_string(); }
    let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
    t.push_str("...");
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_model_is_not_read_as_a_ban_on_spawning() {
        let e = anyhow::anyhow!("provider `hosted:z-ai` is not available (it has no key, or there is no such provider); available: openrouter, xai");
        let r = refusal("spawn_agent", &e);
        assert!(r.contains("Spawning works") && !r.contains("You may not spawn"), "{r}");
        let e = anyhow::anyhow!("openrouter has no model `google/x` (477 models, for example a/b). Write provider:model with one of its models.");
        assert!(refusal("spawn_agent", &e).contains("Spawning works"));
        let e = anyhow::anyhow!("spawning is disabled in this project");
        assert!(refusal("spawn_agent", &e).contains("You may not spawn agents here"));
    }
}
