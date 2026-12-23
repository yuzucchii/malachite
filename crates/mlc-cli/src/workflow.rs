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
use mlc_protocol::usage::{format_usd, parse_usd};
use mlc_protocol::workflow::{TaskStep, fields};
use mlc_protocol::workflow::show::{self, Entry, Line};
use mlc_protocol::workflow::steer::{Act, PausedBy, TaskDecision, WorkflowAction};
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
            let unknown = fields::unknown(&serde_json::from_str(&text)?);
            if !unknown.is_empty() {
                eprintln!("error: nothing was started:\n{}", unknown.iter().map(|w| format!("  {w}")).collect::<Vec<_>>().join("\n"));
                return Ok(2);
            }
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
        WorkflowCmd::Show { id, all } => {
            let w = find(c, &id).await?;
            if ctx.json {
                out_json(&w);
            } else {
                let by = match c.call(Request::ListAgents { category: Some(w.category) }).await? {
                    Response::Agents(l) => l.into_iter().find(|a| Some(a.id) == w.owner).map(|a| format!("@{}", a.spec.name)),
                    other => return Err(unexpected(&other)),
                };
                out(&show_text(&w, by.as_deref().unwrap_or("the orchestrator"), all, now_ms()));
            }
        }
        WorkflowCmd::Pause { id } => return steer(ctx, c, &id, WorkflowAction::Pause).await,
        WorkflowCmd::Resume { id } => return steer(ctx, c, &id, WorkflowAction::Resume).await,
        WorkflowCmd::Limit { id, at_once, budget } => {
            let budget_micro_usd = match budget.as_deref().map(str::trim) {
                None => None,
                Some(b) if b.eq_ignore_ascii_case("none") => Some(None),
                Some(b) => match parse_usd(b).filter(|m| *m > 0) {
                    Some(m) => Some(Some(m)),
                    None => {
                        eprintln!("error: `{b}` is not an amount of money: give dollars (`--budget 50`, `--budget 12.50`), or `--budget none` for no limit");
                        return Ok(2);
                    }
                },
            };
            return steer(ctx, c, &id, WorkflowAction::Limits { max_parallel: at_once, budget_micro_usd }).await;
        }
        WorkflowCmd::Decide { id, task, answer, note, effort } => {
            let act = match answer.as_str() {
                "retry" => Act::Retry,
                "accept" => Act::Accept,
                _ => Act::Skip,
            };
            if effort.is_some() && act != Act::Retry {
                eprintln!("error: --effort is the effort of the next agent: it goes with `retry` only");
                return Ok(2);
            }
            let decision = TaskDecision { task, act, note: note.trim().to_string(), effort };
            return steer(ctx, c, &id, WorkflowAction::Decide { tasks: vec![decision] }).await;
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

/// Send one action of the owner, and say how the workflow stands after it.
async fn steer(ctx: &Ctx, c: &Client, id: &str, action: WorkflowAction) -> Result<i32> {
    let w = find(c, id).await?;
    let said = match &action {
        WorkflowAction::Pause => format!("{} {}", yellow("paused"), w.id),
        WorkflowAction::Resume => format!("{} {}", green("goes on"), w.id),
        WorkflowAction::Limits { max_parallel, budget_micro_usd } => {
            let at_once = max_parallel.map(|n| format!("up to {n} agents at once"));
            let budget = budget_micro_usd.map(|b| b.map_or("no budget".into(), |b| format!("a budget of {}", format_usd(b))));
            format!("{} now has {}", w.id, [at_once, budget].into_iter().flatten().collect::<Vec<_>>().join(" and "))
        }
        WorkflowAction::Decide { tasks } => tasks
            .iter()
            .map(|d| match d.act {
                Act::Retry => format!("a fresh agent does {}", bold(&d.task)),
                Act::Accept => format!("the work of {} is taken as it is", bold(&d.task)),
                Act::Skip => format!("the workflow goes on without {}", bold(&d.task)),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let working = w.tasks().filter(|t| t.state == TaskState::Running && !t.queued && matches!(t.step, TaskStep::Work | TaskStep::Other)).count();
    let lowered = matches!(&action, WorkflowAction::Limits { max_parallel: Some(n), .. } if usize::from(*n) < working);
    match c.call(Request::SteerWorkflow { id: w.id.clone(), action }).await? {
        Response::Workflow(w) if ctx.json => out_json(&w),
        Response::Workflow(w) => {
            outln(&said);
            if lowered {
                outln(&dim("agents above that finish their turn, then wait, and go on as places get free"));
            }
            if let Some(p) = &w.paused {
                outln(&dim(&format!("it is paused: {}", one_line(&p.why))));
            }
        }
        other => return Err(unexpected(&other)),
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
                    (_, WorkflowState::Running) if w.paused.is_some() => yellow("paused"),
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

/// What the card in the chat shows (`show`), as text. `by`: who runs it, as `@name`. `all`: long lists agent by agent, and
/// the agents that checked each task.
fn show_text(w: &WorkflowStatus, by: &str, all: bool, now: Millis) -> String {
    let (done, tasks) = w.progress();
    let running = !w.state.is_finished();
    let mut s = format!("{} {}  {}\n", bold(&w.name), state_colored(w.state), dim(&format!("{}  {done} of {tasks} tasks done  started {}", w.id, ago(w.created_ms, now))));
    let cost = show::cost_words(w, true).map(|c| format!(", {c}")).unwrap_or_default();
    let phase = if running { format!("{}, ", show::progress_words(w, true)) } else { String::new() };
    let agents = if w.spend.agents == 1 { "1 agent so far".to_string() } else { format!("{} agents so far", w.spend.agents) };
    s.push_str(&format!("{phase}{agents}{cost}\ngoal: {}\n", one_line(&w.goal)));
    if let Some(m) = &w.worker_model {
        let at_once = w.max_parallel.map(|n| format!(", up to {n} at once")).unwrap_or_default();
        s.push_str(&format!("workers: {m}{at_once}\n"));
    }
    let asks = show::owner_asks(w);
    for tasks in &asks {
        let Some(ask) = &tasks[0].ask else { continue };
        let what = if tasks.len() == 1 { format!("{} {}.", tasks[0].name, ask.fault.words()) } else { format!("{} failed for the same reason.", show::names(tasks)) };
        s.push_str(&format!("{} {what} {}\n", yellow("needs you:"), truncate(&one_line(&ask.why), 300)));
        let answers = if show::may_accept(tasks[0]) { "retry|accept|skip" } else { "retry|skip" };
        for t in tasks {
            s.push_str(&dim(&format!("  mlc workflow decide {} {} {answers}\n", w.id, t.name)));
        }
    }
    if let Some(p) = w.paused.as_ref().filter(|_| running) {
        s.push_str(&format!("{} {}\n", yellow("paused:"), one_line(&p.why)));
        let how = if p.by == PausedBy::Budget { format!("limit {} --budget USD|none", w.id) } else { format!("resume {}", w.id) };
        s.push_str(&dim(&format!("  mlc workflow {how}\n")));
    }
    // A pause and a question to the owner have their lines above.
    let said = |k: WaitKind| k == WaitKind::Paused && w.paused.is_some() || k == WaitKind::Owner && !asks.is_empty();
    if let Some(wait) = w.waiting.as_ref().filter(|x| running && !said(x.kind)) {
        s.push_str(&format!("{} {}\n", yellow("waiting:"), one_line(&wait.text)));
        if wait.kind == WaitKind::Merge {
            s.push_str(&dim("  see the files with `mlc vcs conflicts`\n"));
        }
    }
    if let Some(p) = w.pace.as_ref().filter(|_| running && w.paused.is_none()) {
        s.push_str(&format!("{}\n", dim(&one_line(p))));
    }
    for n in &w.notes {
        s.push_str(&format!("{}\n", dim(&format!("note: {}", one_line(n)))));
    }
    let to_write = show::to_write(w);
    for (i, p) in w.phases.iter().enumerate() {
        let (words, bad) = show::phase_words(p, to_write == Some(i), by);
        let words = if bad { red(&words) } else { dim(&words) };
        s.push_str(&format!("\n{} {}  {words}\n  goal: {}\n", bold(&format!("phase {}/{}", i + 1, w.phases.len())), bold(&p.name), one_line(&p.goal)));
        for line in show::lines(p) {
            match line {
                Line::Task(e) => entry_text(&mut s, &e, by, all, "  ", now),
                Line::List { name, tasks } => {
                    let (words, bad) = show::count(tasks.iter().map(|e| e.task));
                    s.push_str(&format!("  {} {}\n", bold(&format!("{name}:")), if bad { red(&words) } else { words }));
                    // Without a word more it says who needs somebody and who is at work: not 200 lines.
                    let open = |t: &TaskStatus| t.ask.is_some() || matches!(t.state, TaskState::Failed { .. } | TaskState::Running);
                    let shown = |e: &&Entry| all || open(e.task);
                    for e in tasks.iter().filter(shown) {
                        entry_text(&mut s, e, by, all, "    ", now);
                    }
                    let hidden = tasks.iter().filter(|e| !shown(e)).count();
                    if hidden > 0 {
                        s.push_str(&dim(&format!("    {hidden} more, done or not begun: --all shows them\n")));
                    }
                }
            }
        }
    }
    if let Some((words, open)) = show::findings_words(w) {
        s.push_str(&format!("\n{}\n", if open { yellow(&words) } else { bold(&words) }));
        for f in &w.findings {
            let place = if f.place.is_empty() { String::new() } else { format!("  {}", f.place) };
            s.push_str(&format!("  {} {}{}  {}\n", f.id, one_line(&f.title), dim(&place), show::finding_word(f.state)));
        }
    }
    if let Some((words, open)) = show::requirements_words(w) {
        s.push_str(&format!("\n{}\n", if open { yellow(&words) } else { bold(&words) }));
        for (i, r) in w.requirements.iter().enumerate() {
            s.push_str(&format!("  R{} {}  {}\n", i + 1, one_line(&r.text), show::requirement_word(r.state)));
        }
    }
    if let Some(r) = w.report.as_deref().filter(|r| !r.trim().is_empty()) {
        s.push_str(&format!("\n{}\n{}\n", bold("report"), r.trim_end()));
    }
    s
}

/// A task in two lines (who and how far, what came of it), and with `checks` the agents that looked at it.
fn entry_text(s: &mut String, e: &Entry, by: &str, checks: bool, pad: &str, now: Millis) {
    let t = e.task;
    let word = match &t.ask {
        Some(a) if a.owner => yellow("waits for you"),
        Some(_) => yellow(&format!("{by} decides")),
        None => show::state_word(t).to_lowercase(),
    };
    let mut more = show::marks(t);
    more.extend(t.effort.as_deref().map(|e| format!("effort {e}")));
    more.extend(t.agent.map(|a| format!("agent {}", crate::format::short_id(&a.to_string()))));
    match (&t.state, t.started_ms) {
        (TaskState::Running, Some(from)) => more.push(format!("started {}", ago(from, now))),
        _ if !e.checkers.is_empty() && !checks => more.push(if e.checkers.len() == 1 { "1 look".into() } else { format!("{} looks", e.checkers.len()) }),
        _ => {}
    }
    s.push_str(&format!("{pad}{} {}  {word}{}\n", if t.queued { dim("·") } else { glyph(&t.state) }, bold(&t.name), dim(&more.iter().map(|m| format!(" · {m}")).collect::<String>())));
    let about = truncate(&show::about(t), 160);
    s.push_str(&format!("{pad}    {}\n", if matches!(t.state, TaskState::Failed { .. }) && t.ask.is_none() { red(&about) } else { about }));
    if checks {
        for c in &e.checkers {
            entry_text(s, &Entry { task: c, checkers: Vec::new() }, by, false, &format!("{pad}    "), now);
        }
    }
}
