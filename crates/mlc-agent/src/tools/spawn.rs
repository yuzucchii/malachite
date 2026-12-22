//! Agents that spawn agents (docs/specs/providers.md §8). **Owner: package G1 (`tool-spawn`).**
//!
//! `spawn_agent` creates a child with its own room, branch and conversation and hands it a task; the child's
//! `finish_task` summary comes back to the parent as a message, so the parent ends its turn and is woken when
//! the work is done instead of waiting. `list_children` shows them; `fire_child` lets an underperforming one go.
//! `ask_child` sends a live child its next request (an image agent's next picture, with reference files); for image
//! agents it waits for the answer and shows the saved images to the parent.
//! The daemon enforces the limits ([`mlc_protocol::SpawnLimits`]) and decides the placement; this module only
//! turns the model's arguments into an [`mlc_protocol::SpawnChild`] and the answer into text.

use super::{def, human_size, memory_ids, obj, ok, resolve_path, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::tuning::{ASK_WAIT_MAX_S, MAX_REQUEST_FILES, MAX_VARIANTS};
use mlc_protocol::{AskChild, ChildInfo, ChildReport, GuardrailPreset, SavedFile, SpawnChild, ToolDef};
use serde_json::{json, Value};
use std::path::Path;

pub const SPAWN_TOOLS: &[&str] = &["spawn_agent", "ask_child", "list_children", "fire_child"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("spawn_agent",
            "Create another agent and hand it ONE targeted task: a single role, a goal (what is true when it is done), acceptance criteria, and the files it alone may edit. It gets its own room and branch and does not see your conversation, so the instruction must be complete and self-contained (files, commands, constraints). Vague helpers (\"work on the backend\") are useless. For big work, plan phases: spawn every task of a phase that can run at once in one turn, then end your turn; each summary arrives as a message, and when the whole phase has reported, spawn the next one. Limits on depth and number apply; the result tells you if one is hit. Images: spawn ONE image agent, then send every further image request to it with ask_child.",
            obj(json!({
                "task": {"type": "string", "description": "The complete instruction for the new agent: its goal, acceptance criteria, the files it may edit, and everything it needs to know."},
                "name": {"type": "string", "description": "A short lowercase name. Optional; one is made up if it is missing or taken."},
                "model": {"type": "string", "description": "provider:model for the child, e.g. `openrouter:deepseek/deepseek-v4.1-flash`. Default: your own model. Pick a cheaper or smaller one for simple work. Use a provider and model you have seen offered (an unknown one is refused with the list of what is available); never guess ids from memory. An image model (`google-vertex:gemini-3.1-flash-image`) only makes images: never give it coding or shell work. Its images are saved in YOUR workspace and the result gives the paths."},
                "effort": {"type": "string", "description": "Reasoning effort for the child: none, low, medium, high, xhigh or max, as its model supports. Default: the model's own."},
                "guardrails": {"type": "string", "enum": ["basic", "moderate", "high"], "description": "How guided the child is. Default: chosen from its model."},
                "memory": {"type": "array", "items": {"type": "string"}, "maxItems": 16, "description": "Ids (mem_…) of memory records the child should read first."},
                "files": FILES_SCHEMA.clone(),
                "save_as": SAVE_AS_SCHEMA.clone(),
                "variants": VARIANTS_SCHEMA.clone(),
                "wait": {"type": "boolean", "description": "Wait for the answer and get it as this result. Default: yes for image agents, no for others."},
                "remove_background": REMOVE_BG_SCHEMA.clone()
            }), &["task"])),
        def("ask_child",
            "Send an agent you spawned its next request. For image agents: attach every reference image with files (it forgets images between requests), name the result with save_as, ask for variants to pick from; the call waits and shows you the saved images. Ask for a plain flat light background (not green) when you will cut it out.",
            obj(json!({
                "agent": {"type": "string", "description": "Your child, as @name (see list_children)."},
                "text": {"type": "string", "description": "The complete request. For an image: describe the whole picture and what to keep from the references."},
                "files": FILES_SCHEMA.clone(),
                "save_as": SAVE_AS_SCHEMA.clone(),
                "variants": VARIANTS_SCHEMA.clone(),
                "wait": {"type": "boolean", "description": "Wait for the answer. Default: yes for image agents."},
                "timeout_s": {"type": "integer", "minimum": 1, "maximum": ASK_WAIT_MAX_S, "description": "How long to wait, in seconds. Default 600."},
                "remove_background": REMOVE_BG_SCHEMA.clone()
            }), &["agent", "text"])),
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

static FILES_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"type": "array", "items": {"type": "string"}, "maxItems": MAX_REQUEST_FILES, "description": "Files of your workspace sent along, e.g. reference images or the image to change."})
});
static SAVE_AS_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"type": "string", "description": "Image agents: where the image goes in your workspace, e.g. art/eye_left.png. A taken name gets -2."})
});
static VARIANTS_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"type": "integer", "minimum": 1, "maximum": MAX_VARIANTS, "description": "Image agents: how many versions to make. Default 1."})
});
static REMOVE_BG_SCHEMA: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"type": "boolean", "description": "Image agents: cut each image out onto transparency (the uncut one stays as <name>-raw)."})
});

/// A task is a prompt, not a document; beyond this it is almost certainly a pasted file.
const MAX_TASK_CHARS: usize = 20_000;
const MAX_NAME_CHARS: usize = 32;
const MAX_MEMORY: usize = 16;
const MAX_REASON_CHARS: usize = 1_000;
/// Width of the summary column in `list_children`.
const SUMMARY_CHARS: usize = 100;
/// Rows of `list_children`; the daemon caps children far below this, it is a bound on untrusted data.
const MAX_ROWS: usize = 64;
/// Longest path accepted in `files` and `save_as`.
const MAX_PATH_CHARS: usize = 512;
/// Saved images shown to the parent model in an `ask_child` result (about 1.6k tokens each).
const MAX_SHOWN: usize = 4;
/// The child's own words in a report.
const WORDS_CHARS: usize = 1_500;
/// Rows of saved files in a report; the daemon writes far fewer, it is a bound on untrusted data.
const MAX_FILE_ROWS: usize = 32;

/// Effort values a model can be asked for (`mlc_protocol::reasoning`); which ones a given model accepts is the
/// daemon's to resolve, so an unsupported-but-known level is not refused here.
const EFFORTS: &[&str] = &["none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    match name {
        "spawn_agent" => spawn_agent(env, ctx, input).await,
        "ask_child" => ask_child(env, ctx, input).await,
        "list_children" => list_children(env, ctx).await,
        "fire_child" => fire_child(env, ctx, input).await,
        other => Err(format!("unknown tool `{other}`")),
    }
}

// ───────────────────────────────── spawn_agent ────────────────────────────────

async fn spawn_agent(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let req = parse_spawn(input, &ctx.workdir)?;
    let child = env.spawn_child(ctx, req).await.map_err(|e| refusal("spawn_agent", &e))?;
    Ok(ok(render_spawned(&child)))
}

pub(crate) fn parse_spawn(input: &Value, workdir: &Path) -> Result<SpawnChild, String> {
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
    let opts = RequestOpts::parse(input, workdir)?;
    Ok(SpawnChild {
        name,
        task: task.to_string(),
        model,
        effort,
        guardrails,
        memory,
        files: opts.files,
        save_as: opts.save_as,
        variants: opts.variants,
        wait: opts.wait,
        remove_background: opts.remove_background,
    })
}

/// `files`, `save_as`, `variants`, `wait` and `remove_background`, shared by `spawn_agent` and `ask_child`.
struct RequestOpts {
    files: Vec<String>,
    save_as: Option<String>,
    variants: Option<u8>,
    wait: Option<bool>,
    remove_background: Option<bool>,
}

impl RequestOpts {
    fn parse(input: &Value, workdir: &Path) -> Result<RequestOpts, String> {
        let files = match input.get("files") {
            None | Some(Value::Null) => vec![],
            Some(Value::String(s)) if s.trim().is_empty() => vec![],
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| v.as_str().map(str::to_string).ok_or_else(|| "`files` must be a list of paths of your workspace".to_string()))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("`files` must be a list of paths of your workspace, like [\"refs/front.png\"]".into()),
        };
        let mut out: Vec<String> = Vec::with_capacity(files.len());
        for f in &files {
            let rel = workspace_path(workdir, "files", f)?;
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
        if out.len() > MAX_REQUEST_FILES {
            return Err(format!("`files` lists {} files, at most {MAX_REQUEST_FILES} go with one request: send the ones that matter most", out.len()));
        }
        let save_as = str_arg(input, "save_as")?.map(|p| workspace_path(workdir, "save_as", p)).transpose()?;
        if let Some(p) = &save_as {
            let name = p.rsplit('/').next().unwrap_or(p);
            if name.is_empty() || (name.starts_with('.') && !name[1..].contains('.')) {
                return Err(format!("`save_as` must be a file name like art/fox.png, got `{}`", clip(p, 60)));
            }
        }
        let variants = match int_arg(input, "variants")? {
            None => None,
            Some(n) if (1..=u64::from(MAX_VARIANTS)).contains(&n) => Some(n as u8),
            Some(n) => return Err(format!("`variants` must be 1 to {MAX_VARIANTS}, got {n}")),
        };
        Ok(RequestOpts { files: out, save_as, variants, wait: bool_arg(input, "wait")?, remove_background: bool_arg(input, "remove_background")? })
    }
}

/// A path of the agent's workspace as the daemon wants it: relative, with `/`. An absolute path inside the workspace
/// is made relative (models often write them); anything outside it, or climbing out with `..`, is refused.
fn workspace_path(workdir: &Path, key: &str, raw: &str) -> Result<String, String> {
    let p = raw.trim();
    if p.is_empty() {
        return Err(format!("`{key}` has an empty path"));
    }
    if p.chars().count() > MAX_PATH_CHARS || p.chars().any(char::is_control) {
        return Err(format!("`{key}`: `{}` is not a usable path", clip(p, 60)));
    }
    if p.starts_with("attachment:") {
        return Err(format!("`{key}` takes files of your workspace, not attachment handles: save it first (read_file shows where attachments are)"));
    }
    let outside = || format!("`{key}`: `{}` is outside your workspace; give a path inside it like refs/front.png", clip(p, 60));
    let r = resolve_path(workdir, p).map_err(|_| outside())?;
    match r.rel {
        Some(rel) if !rel.is_empty() && !p.ends_with('/') => Ok(rel),
        Some(_) => Err(format!("`{key}`: `{}` is a folder; give a file", clip(p, 60))),
        None => Err(outside()),
    }
}

/// An optional whole number: a JSON number or a string of digits (small models send both).
fn int_arg(input: &Value, key: &str) -> Result<Option<u64>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match (n.as_u64(), n.as_f64()) {
            (Some(u), _) => Ok(Some(u)),
            (None, Some(f)) if f.fract() == 0.0 && f >= 0.0 => Ok(Some(f as u64)),
            _ => Err(format!("`{key}` must be a whole number, got {n}")),
        },
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => s.trim().parse().map(Some).map_err(|_| format!("`{key}` must be a whole number, got `{}`", clip(s, 20))),
        Some(_) => Err(format!("`{key}` must be a whole number")),
    }
}

/// An optional true/false: a JSON boolean or the words.
fn bool_arg(input: &Value, key: &str) -> Result<Option<bool>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" => Ok(None),
            "true" | "yes" => Ok(Some(true)),
            "false" | "no" => Ok(Some(false)),
            _ => Err(format!("`{key}` must be true or false")),
        },
        Some(_) => Err(format!("`{key}` must be true or false")),
    }
}

/// Does `model` (the id after `provider:`) make images? The daemon decides from the model's facts; this is the
/// same fallback it uses by name, for wording only.
pub(crate) fn image_model(model: &str) -> bool {
    let l = model.to_ascii_lowercase();
    ["-image", "nano-banana", "imagen", "gpt-image", "dall-e"].iter().any(|k| l.contains(k))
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
    if image_model(&c.model) {
        let next = format!(
            "For every further image, call ask_child with agent=\"@{name}\" (do not spawn another image agent). Attach the references with files each time: it forgets images between requests.",
            name = c.name
        );
        let summary = c.summary.as_deref().map(str::trim).filter(|s| !s.is_empty());
        return match summary {
            Some(s) => format!("@{name} ({provider}:{model}) answered:\n{s}\n\n{next}", name = c.name, provider = c.provider, model = c.model, s = clip(s, 6_000)),
            None => format!(
                "@{name}, an image agent ({provider}:{model}), has the request. Its images will arrive as a message in your room with the saved paths: end your turn now and you will be woken. {next}",
                name = c.name, provider = c.provider, model = c.model,
            ),
        };
    }
    let note = c.note.as_deref().map(|n| format!("\nNote: {}", one_line(n))).unwrap_or_default();
    format!(
        "Spawned @{name}, a thread in the `spawned` forum of your project, running {provider}:{model}. It has started on the task and does not see your conversation. \
         Its finish_task summary will arrive as a message in your room mentioning you: end your turn now instead of waiting or polling, and you will be woken when it is done. \
         Until then `list_children` shows its state and `fire_child` lets it go if it gets stuck.{note}",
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
            let status = if image_model(&c.model) { format!("{} (image: use ask_child)", one_line(&c.status)) } else { one_line(&c.status) };
            [format!("@{}", one_line(&c.name)), one_line(&format!("{}:{}", c.provider, c.model)), status, summary.unwrap_or_else(|| "-".into())]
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

// ───────────────────────────────── ask_child ──────────────────────────────────

async fn ask_child(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let req = parse_ask(input, &ctx.workdir)?;
    let asked = req.variant_count();
    let report = env.ask_child(ctx, req).await.map_err(|e| refusal("ask_child", &e))?;
    let images: Vec<_> = report.attachments.iter().filter(|a| a.mime.starts_with("image/")).cloned().collect();
    let shown = super::media::show_inline(env, ctx, &images, MAX_SHOWN).await;
    let mut run = ok(render_report(&report, asked, shown.as_ref().map(Vec::len)));
    run.media = shown.unwrap_or_default();
    Ok(run)
}

pub(crate) fn parse_ask(input: &Value, workdir: &Path) -> Result<AskChild, String> {
    let agent = str_arg(input, "agent")?.ok_or("missing required string argument `agent`: your child as @name (see list_children)")?;
    let agent = handle(agent).map_err(|_| format!("`agent` must be one of your children as @name (see list_children), got `{}`", clip(agent, 40)))?;
    let text = str_arg(input, "text")?.map(str::trim).ok_or("missing required string argument `text`: the complete request for the child")?;
    let chars = text.chars().count();
    if chars > MAX_TASK_CHARS {
        return Err(format!("`text` is {chars} characters, the limit is {MAX_TASK_CHARS}: put the details in a file and send it with files"));
    }
    let timeout_s = int_arg(input, "timeout_s")?.map(|t| t.clamp(1, u64::from(ASK_WAIT_MAX_S)) as u32);
    let o = RequestOpts::parse(input, workdir)?;
    Ok(AskChild {
        agent: format!("@{agent}"),
        text: text.to_string(),
        files: o.files,
        save_as: o.save_as,
        variants: o.variants,
        wait: o.wait,
        timeout_s,
        remove_background: o.remove_background,
    })
}

/// One line per saved file, the child's words, failures, and what to do next. `asked`: variants requested; `shown`:
/// how many images the model sees below the result (`None`: it cannot see them here).
pub(crate) fn render_report(r: &ChildReport, asked: u8, shown: Option<usize>) -> String {
    let who = format!("@{}", one_line(&r.child.name));
    let words = r.words.trim();
    let nothing = r.files.is_empty() && r.failed.is_empty() && words.is_empty();
    let mut out: Vec<String> = Vec::new();
    if !r.complete && nothing {
        return format!(
            "Request {n} went to {who}. Its answer is not here yet; it will arrive as a message in your room. End your turn now and you will be woken; do not ask again.",
            n = r.request
        );
    }
    if r.worker {
        // A worker answers with its finish summary: no files are expected of it.
        out.push(format!("{who} answered request {}:", r.request));
        if !words.is_empty() {
            out.push(clip(words, WORDS_CHARS));
        }
        for f in r.failed.iter().take(MAX_FILE_ROWS) {
            out.push(format!("Failed: {}", clip(&one_line(f), 300)));
        }
        return out.join("\n");
    }
    let head = match r.files.len() {
        0 => format!("{who} answered request {} without a file.", r.request),
        1 => format!("{who} answered request {}. Saved in your workspace:", r.request),
        n => format!("{who} answered request {}. {n} files saved in your workspace:", r.request),
    };
    out.push(head);
    for f in r.files.iter().take(MAX_FILE_ROWS) {
        out.push(format!("- {}", file_line(f)));
    }
    if r.files.len() > MAX_FILE_ROWS {
        out.push(format!("- ... and {} more", r.files.len() - MAX_FILE_ROWS));
    }
    for f in r.failed.iter().take(MAX_FILE_ROWS) {
        out.push(format!("Failed: {}", clip(&one_line(f), 300)));
    }
    if !words.is_empty() {
        out.push(format!("{who} said: {}", clip(words, WORDS_CHARS)));
    }
    // Still waiting for some versions (the daemon says how many): they come as a message, so the turn must end.
    if r.pending > 0 {
        out.push("Not finished: the rest will arrive as a message in your room. End your turn now and you will be woken.".into());
    }
    let images = r.files.iter().filter(|f| f.mime.starts_with("image/")).count();
    if images > 0 {
        match shown {
            Some(n) if n >= images => out.push("The images are shown below.".into()),
            Some(n) if n > 0 => out.push(format!("The first {n} images are shown below; read_file the others to look at them.")),
            _ => out.push("To look at one, read_file it.".into()),
        }
        if images > 1 || asked > 1 {
            out.push("Pick one by copying it to its final name (bash cp). To change one, ask_child again with it in files.".into());
        } else {
            out.push("To change it, ask_child again with it in files.".into());
        }
    } else if r.files.is_empty() && r.complete && r.pending == 0 {
        out.push(format!("Ask {who} again and say plainly that you want an image."));
    }
    out.join("\n")
}

/// "art/eye-v2.png (PNG 864x1184, no transparency, 1.1 MB)".
fn file_line(f: &SavedFile) -> String {
    let mut facts = vec![format_word(&f.mime)];
    if f.width > 0 && f.height > 0 {
        facts[0] = format!("{} {}x{}", facts[0], f.width, f.height);
    }
    match f.alpha {
        Some(true) => facts.push("transparent".into()),
        Some(false) => facts.push("no transparency".into()),
        None => {}
    }
    facts.push(human_size(f.size));
    let raw = f.raw_path.as_deref().map(|p| format!("; uncut: {}", one_line(p))).unwrap_or_default();
    format!("{} ({}{raw})", one_line(&f.path), facts.join(", "))
}

/// "PNG", "JPEG", "WEBP"; "file" for something unknown.
fn format_word(mime: &str) -> String {
    let sub = mime.rsplit('/').next().unwrap_or("").split(['+', ';']).next().unwrap_or("");
    let sub = sub.strip_prefix("x-").unwrap_or(sub);
    match sub {
        "" => "file".into(),
        "jpg" => "JPEG".into(),
        s if s.len() <= 12 => s.to_ascii_uppercase(),
        _ => "file".into(),
    }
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
    } else if tool == "ask_child" && (l.contains("fired") || l.contains("let go")) {
        "That agent was let go: spawn a new one with spawn_agent."
    } else if tool == "ask_child" && (l.contains("not your") || l.contains("not spawned by you") || l.contains("no child") || l.contains("no such")) {
        "ask_child only reaches agents you spawned: `list_children` shows yours, or spawn one with spawn_agent."
    } else if tool == "ask_child" && (l.contains("file") || l.contains("path")) {
        "Fix the files or save_as the message names and call ask_child again."
    } else if tool == "ask_child" {
        "Fix what the message says and call ask_child again, or end your turn and tell the owner."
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
    /// Answers `ask_child` with five saved images and prepares any attachment as a small PNG.
    struct ShowEnv;

    fn att(i: u8) -> mlc_protocol::Attachment {
        mlc_protocol::Attachment {
            id: mlc_protocol::AttachmentId::parse(&format!("{:064x}", i)).unwrap(),
            name: format!("{i}.png"),
            size: 10,
            mime: "image/png".into(),
            kind: mlc_protocol::AttachmentKind::Image,
            language: None,
        }
    }

    #[async_trait::async_trait]
    impl AgentEnv for ShowEnv {
        fn emit(&self, _: mlc_protocol::Event) {}
        async fn history(&self, _: &AgentCtx, _: mlc_protocol::Room, _: u32) -> anyhow::Result<Vec<mlc_protocol::Message>> { Ok(vec![]) }
        async fn check_command(&self, _: &AgentCtx, _: &str) -> mlc_protocol::PolicyDecision { mlc_protocol::PolicyDecision::Allow }
        async fn request_permission(&self, _: mlc_protocol::PermissionRequest) -> mlc_protocol::PermissionResolution {
            mlc_protocol::PermissionResolution::Denied { reason: None }
        }
        async fn exec(&self, _: &AgentCtx, _: crate::env::ExecRequest) -> anyhow::Result<crate::env::ExecOutput> { unreachable!() }
        async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
        async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::GrepHit>> { Ok(vec![]) }
        async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> anyhow::Result<(String, u32)> { Ok((String::new(), 0)) }
        async fn outline(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
        async fn list_channels(&self, _: &AgentCtx) -> anyhow::Result<Vec<crate::env::ChannelListing>> { Ok(vec![]) }
        async fn post_message(&self, _: &AgentCtx, _: mlc_protocol::Room, _: &str) -> anyhow::Result<mlc_protocol::Message> { unreachable!() }
        async fn vcs_status(&self, _: &AgentCtx) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
        async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
        async fn commit(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Option<mlc_protocol::ChangesetInfo>> { Ok(None) }
        async fn delete_file(&self, _: &AgentCtx, _: &str) -> anyhow::Result<()> { Ok(()) }
        async fn ask_child(&self, _: &AgentCtx, _: AskChild) -> anyhow::Result<ChildReport> {
            let child = ChildInfo { agent: mlc_protocol::AgentId::new(), name: "painter".into(), provider: "google-vertex".into(), model: "gemini-3.1-flash-image".into(), status: "idle".into(), summary: None, note: None };
            let files = (1..=5)
                .map(|i| SavedFile { path: format!("out/e-v{i}.png"), mime: "image/png".into(), size: 10, width: 8, height: 8, alpha: Some(false), raw_path: None })
                .collect();
            Ok(ChildReport { child, request: 1, complete: true, files, failed: vec![], words: String::new(), attachments: (1..=5).map(att).collect(), pending: 0, worker: false })
        }
        async fn attachment_media(&self, _: &AgentCtx, a: &mlc_protocol::Attachment) -> anyhow::Result<mlc_llm::MediaInput> {
            Ok(mlc_llm::MediaInput::new("image/png", a.name.clone(), vec![0u8; 100]))
        }
    }

    fn ctx() -> AgentCtx {
        AgentCtx {
            agent: mlc_protocol::AgentId::new(),
            name: "boss".into(),
            category: mlc_protocol::CategoryId::new(),
            room: mlc_protocol::Room::channel(mlc_protocol::ChannelId::new()),
            branch: "agent/boss".into(),
            workdir: "/w".into(),
            mode: mlc_protocol::PermissionMode::WorkspaceWrite,
        }
    }

    #[tokio::test]
    async fn a_seeing_parent_gets_up_to_four_saved_images_right_after_the_result() {
        use crate::tools::perceive::{scoped, MediaScope, Route, Routes};
        let input = json!({"agent": "@painter", "text": "eyes", "variants": 4});
        let seeing = MediaScope::new(Routes { image: Route::Native, ..Default::default() }, &[]);
        let r = scoped(seeing, run(&ShowEnv, &ctx(), "ask_child", &input)).await.unwrap();
        assert_eq!(r.media.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["1.png", "2.png", "3.png", "4.png"]);
        assert!(r.output.output.contains("The first 4 images are shown below") && r.output.output.contains("Pick one"), "{}", r.output.output);
        assert!(r.parts.is_empty() && r.attachments.is_empty(), "the daemon posts the report itself");

        // A model that does not see images natively gets none and is told to read_file them.
        let blind = MediaScope::new(Routes::default(), &[]);
        let r = scoped(blind, run(&ShowEnv, &ctx(), "ask_child", &input)).await.unwrap();
        assert!(r.media.is_empty() && r.output.output.contains("To look at one, read_file it."), "{}", r.output.output);
    }
}
