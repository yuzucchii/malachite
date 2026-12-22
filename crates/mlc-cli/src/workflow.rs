//! `mlc workflow …`: phases (waves) of focused agents. The CLI reads and checks a spec, asks mlcd to run it and
//! shows what is going on; the daemon owns execution (`mlc-daemon`'s `workflow.rs`).

use crate::cli::WorkflowCmd;
use crate::commands::Ctx;
use crate::format::{ago, one_line, table, truncate};
use crate::room::{Directory, unexpected};
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Context, Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::*;
use std::io::Read;

/// A spec file is JSON of a few KB; refuse anything absurd before parsing it.
const MAX_SPEC_BYTES: u64 = 1 << 20;

/// A small valid two-phase spec to start from (`mlc workflow example`). It passes [`WorkflowSpec::validate`].
pub fn example_spec() -> WorkflowSpec {
    use mlc_protocol::workflow::{PhaseSpec, TaskSpec};
    let task = |name: &str, goal: &str, task: &str, acceptance: &str| TaskSpec {
        name: name.into(),
        goal: goal.into(),
        task: task.into(),
        acceptance: acceptance.into(),
        ..TaskSpec::default()
    };
    WorkflowSpec {
        name: "audit-todos".into(),
        goal: "Every TODO in the project is listed with a verdict, and the ones worth doing are fixed.".into(),
        requirements: vec!["List every TODO with a verdict.".into(), "Do the cheap ones, and say why the others stay.".into()],
        context: "TODO and FIXME comments both count. The lists live in notes/, one file per source folder.".into(),
        phases: vec![
            PhaseSpec {
                name: "survey".into(),
                goal: "Each source folder has a written list of its TODO comments.".into(),
                tasks: vec![
                    task(
                        "scan-src",
                        "The TODO comments under src/ are listed in notes/todos-src.md.",
                        "Search every file under src/ for TODO and FIXME comments. Write notes/todos-src.md with one line per comment: file, line number, the comment text and whether it looks cheap or costly to do.",
                        "notes/todos-src.md exists and has one line for each TODO or FIXME found under src/.",
                    ),
                    task(
                        "scan-tests",
                        "The TODO comments under tests/ are listed in notes/todos-tests.md.",
                        "Search every file under tests/ for TODO and FIXME comments. Write notes/todos-tests.md with one line per comment: file, line number, the comment text and whether it looks cheap or costly to do.",
                        "notes/todos-tests.md exists and has one line for each TODO or FIXME found under tests/.",
                    ),
                ],
                ..Default::default()
            },
            PhaseSpec {
                name: "fix".into(),
                goal: "The cheap TODOs are done and the rest are explained.".into(),
                tasks: vec![task(
                    "fix-cheap",
                    "Every TODO marked cheap in the notes is fixed or has a reason it was left.",
                    "Read notes/todos-src.md and notes/todos-tests.md. For each item marked cheap, make the change and remove the comment. For the others, add one line below the item saying why it was left alone.",
                    "Every cheap item is gone from the code, and the project's tests still pass.",
                )],
                ..Default::default()
            },
        ],
        on_failure: OnFailure::Ask,
        ..Default::default()
    }
}

/// The text `mlc workflow example` prints: the JSON spec.
pub fn example_json() -> String { serde_json::to_string_pretty(&example_spec()).unwrap_or_default() }

fn read_spec(file: &str) -> Result<String> {
    let mut buf = String::new();
    if file == "-" {
        std::io::stdin().take(MAX_SPEC_BYTES + 1).read_to_string(&mut buf).context("reading the spec from stdin")?;
    } else {
        let f = std::fs::File::open(file).with_context(|| format!("cannot open `{file}`"))?;
        f.take(MAX_SPEC_BYTES + 1).read_to_string(&mut buf).with_context(|| format!("cannot read `{file}` as text"))?;
    }
    if buf.len() as u64 > MAX_SPEC_BYTES {
        bail!("the spec is larger than {} KB; a workflow spec is a short plan, not the work itself", MAX_SPEC_BYTES / 1024);
    }
    Ok(buf)
}

/// The project to act in: the given one, else the one whose root contains the current directory (deepest wins).
async fn project(c: &Client, given: Option<&str>) -> Result<Category> {
    if let Some(p) = given {
        return crate::room::resolve_category(c, p).await;
    }
    let cats = c.categories().await?;
    let cwd = std::env::current_dir().ok().map(|d| d.canonicalize().unwrap_or(d));
    cwd.and_then(|cwd| {
        cats.iter()
            .filter(|k| cwd.starts_with(&k.root) || k.root.canonicalize().is_ok_and(|r| cwd.starts_with(r)))
            .max_by_key(|k| k.root.components().count())
            .cloned()
    })
    .ok_or_else(|| anyhow!("this directory is not inside a project; name one: `mlc workflow start <file> <project>` (see `mlc ls`)"))
}

/// Who runs the workflow: the named agent, else the one agent of the project that is on Pragma. mlcd says no when the
/// named one is not on it.
async fn runner(c: &Client, given: Option<&str>, project_name: Option<&str>) -> Result<(Category, AgentInfo)> {
    if let Some(q) = given {
        let a = crate::room::resolve_agent(c, q).await?;
        let cat = match project_name {
            Some(p) => crate::room::resolve_category(c, p).await?,
            None => c.categories().await?.into_iter().find(|k| k.id == a.category).ok_or_else(|| anyhow!("the project of @{} is gone", a.spec.name))?,
        };
        if a.category != cat.id {
            bail!("@{} is not an agent of {}", a.spec.name, cat.name);
        }
        return Ok((cat, a));
    }
    let cat = project(c, project_name).await?;
    let mut on: Vec<AgentInfo> = c.agents(Some(cat.id)).await?.into_iter().filter(|a| is_pragma(a.spec.reasoning_effort.as_deref())).collect();
    match on.len() {
        1 => Ok((cat, on.remove(0))),
        0 => Err(anyhow!("no agent of {} is on Pragma, and one has to run the workflow: turn it on with `mlc agent set @name --effort pragma`, then start again (`--agent @name` picks one)", cat.name)),
        _ => {
            let names: Vec<String> = on.iter().map(|a| format!("@{}", a.spec.name)).collect();
            Err(anyhow!("{} agents of {} are on Pragma ({}): say which one runs the workflow with `--agent @name`", on.len(), cat.name, names.join(", ")))
        }
    }
}

/// One workflow by id, or by a prefix of it when that is unambiguous.
async fn find(c: &Client, q: &str) -> Result<WorkflowStatus> {
    let q = q.trim();
    let all = list(c, None).await?;
    if let Some(w) = all.iter().find(|w| w.id == q) {
        return Ok(w.clone());
    }
    let hits: Vec<_> = all.iter().filter(|w| !q.is_empty() && w.id.starts_with(q)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(anyhow!("no workflow `{q}` (see `mlc workflow ls`)")),
        _ => Err(anyhow!("`{q}` matches {} workflows; give more of the id", hits.len())),
    }
}

async fn list(c: &Client, category: Option<CategoryId>) -> Result<Vec<WorkflowStatus>> {
    match c.call(Request::ListWorkflows { category }).await? {
        Response::Workflows(w) => Ok(w),
        other => Err(unexpected(&other)),
    }
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: WorkflowCmd) -> Result<i32> {
    match cmd {
        WorkflowCmd::Start { file, project: p, agent } => {
            let text = read_spec(&file)?;
            let spec: WorkflowSpec = match serde_json::from_str(&text) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: not a workflow spec: {e}\nStart from `mlc workflow example`.");
                    return Ok(2);
                }
            };
            // Same check the daemon makes, so the teaching message arrives before anything is sent.
            if let Err(why) = spec.validate() {
                eprintln!("error: this workflow is not ready to start: {why}");
                return Ok(2);
            }
            let (cat, by) = runner(c, agent.as_deref(), p.as_deref()).await?;
            let w = match c.call(Request::StartWorkflow { category: cat.id, spec, owner: Some(by.id) }).await? {
                Response::Workflow(w) => w,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&w);
            } else {
                out(&format!("{} {} in {}, run by {}\n{}", green("started"), bold(&w.id), cat.name, name_color(&by.spec.name), plan(&w)));
                for n in &w.notes {
                    outln(&dim(&format!("note: {}", one_line(n))));
                }
                outln(&dim(&format!("follow it with `mlc workflow show {}`", w.id)));
            }
        }
        WorkflowCmd::Ls { project: p } => {
            let cat = match p.as_deref() {
                Some(p) => Some(crate::room::resolve_category(c, p).await?),
                None => None,
            };
            let mut ws = list(c, cat.as_ref().map(|k| k.id)).await?;
            ws.sort_by_key(|w| std::cmp::Reverse(w.created_ms));
            if ctx.json {
                out_json(&ws);
            } else if ws.is_empty() {
                outln("No workflows. Print a spec to start from with `mlc workflow example`.");
            } else {
                out(&ls_table(&ws, now_ms()));
            }
        }
        WorkflowCmd::Show { id } => {
            let w = find(c, &id).await?;
            if ctx.json {
                out_json(&w);
            } else {
                out(&show_text(&w, now_ms()));
            }
        }
        WorkflowCmd::Cancel { id } => {
            let w = find(c, &id).await?;
            if w.state.is_finished() {
                if ctx.json {
                    out_json(&serde_json::json!({ "id": w.id, "cancelled": false, "state": w.state }));
                } else {
                    outln(&format!("{} already finished ({}); nothing to cancel", w.id, state_word(w.state)));
                }
                return Ok(0);
            }
            c.call_ok(Request::CancelWorkflow { id: w.id.clone() }).await?;
            if ctx.json {
                out_json(&serde_json::json!({ "id": w.id, "cancelled": true }));
            } else {
                outln(&format!("{} {}", red("cancelled"), w.id));
            }
        }
    }
    Ok(0)
}

fn state_word(s: WorkflowState) -> &'static str {
    match s {
        WorkflowState::Running => "running",
        WorkflowState::Done => "done",
        WorkflowState::Failed => "failed",
        WorkflowState::Cancelled => "cancelled",
    }
}

fn state_colored(s: WorkflowState) -> String {
    let w = state_word(s);
    match s {
        WorkflowState::Running => cyan(w),
        WorkflowState::Done => green(w),
        WorkflowState::Failed => red(w),
        WorkflowState::Cancelled => yellow(w),
    }
}

fn glyph(s: &TaskState) -> String {
    match s {
        TaskState::Waiting => dim("·"),
        TaskState::Running => cyan("▶"),
        TaskState::Done { .. } => green("✓"),
        TaskState::Failed { .. } => red("✗"),
        TaskState::Skipped => dim("–"),
        TaskState::Cancelled => yellow("⊘"),
    }
}

/// The phase plan printed when a workflow starts.
fn plan(w: &WorkflowStatus) -> String {
    let mut s = String::new();
    for (i, p) in w.phases.iter().enumerate() {
        let names: Vec<_> = p.tasks.iter().map(|t| t.name.as_str()).collect();
        s.push_str(&format!("  {} {} {}\n", dim(&format!("phase {}/{}", i + 1, w.phases.len())), bold(&p.name), dim(&format!("({})", names.join(", ")))));
    }
    s
}

fn ls_table(ws: &[WorkflowStatus], now: Millis) -> String {
    let rows: Vec<Vec<String>> = ws
        .iter()
        .map(|w| {
            let (done, all) = w.progress();
            let phase = (w.current_phase + 1).min(w.phases.len());
            vec![
                w.id.clone(),
                w.name.clone(),
                match (&w.waiting, w.state) {
                    (Some(_), WorkflowState::Running) => yellow("waiting"),
                    _ => state_colored(w.state),
                },
                format!("{phase}/{}", w.phases.len()),
                format!("{done}/{all}"),
                ago(w.created_ms, now),
            ]
        })
        .collect();
    table(&["ID", "NAME", "STATE", "PHASE", "TASKS", "AGE"], &rows)
}

fn show_text(w: &WorkflowStatus, now: Millis) -> String {
    let (done, all) = w.progress();
    let mut s = format!("{} {}  {}\n", bold(&w.name), state_colored(w.state), dim(&format!("{}  {done}/{all} tasks  started {}", w.id, ago(w.created_ms, now))));
    s.push_str(&format!("goal: {}\n", one_line(&w.goal)));
    if let Some(m) = &w.worker_model {
        let at_once = w.max_parallel.map(|n| format!(", up to {n} at once")).unwrap_or_default();
        s.push_str(&format!("workers: {m}{at_once}\n"));
    }
    if let Some(wait) = w.waiting.as_ref().filter(|_| !w.state.is_finished()) {
        s.push_str(&format!("{} {}\n", yellow("waiting:"), one_line(&wait.text)));
        if wait.kind == mlc_protocol::workflow::WaitKind::Merge {
            s.push_str(&dim("  see the files with `mlc vcs conflicts`\n"));
        }
    }
    for n in &w.notes {
        s.push_str(&format!("{}\n", dim(&format!("note: {}", one_line(n)))));
    }
    for (i, p) in w.phases.iter().enumerate() {
        let state = match p.state {
            PhaseState::Waiting => "waiting",
            PhaseState::Running => "running",
            PhaseState::Done => "done",
            PhaseState::Failed => "failed",
        };
        s.push_str(&format!("\n{} {}  {}\n  goal: {}\n", bold(&format!("phase {}/{}", i + 1, w.phases.len())), bold(&p.name), dim(state), one_line(&p.goal)));
        for t in &p.tasks {
            let who = t.agent.map(|a| format!("  agent {}", crate::format::short_id(&a.to_string()))).unwrap_or_default();
            let effort = t.effort.as_deref().map(|e| format!("  effort {e}")).unwrap_or_default();
            s.push_str(&format!("  {} {}{}\n", glyph(&t.state), bold(&t.name), dim(&format!("{who}{effort}"))));
            s.push_str(&format!("      goal: {}\n", one_line(&t.goal)));
            match &t.state {
                TaskState::Done { summary } if !summary.trim().is_empty() => s.push_str(&format!("      {}\n", truncate(&one_line(summary), 160))),
                TaskState::Failed { error } => s.push_str(&format!("      {}\n", red(&truncate(&one_line(error), 160)))),
                _ => {}
            }
        }
    }
    if let Some(r) = w.report.as_deref().filter(|r| !r.trim().is_empty()) {
        s.push_str(&format!("\n{}\n{}\n", bold("report"), r.trim_end()));
    }
    s
}
