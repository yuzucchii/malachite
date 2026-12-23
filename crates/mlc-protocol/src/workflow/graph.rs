//! What a task waits for, what may start now, what can never start any more, and changes of a running plan.
//!
//! Pure functions of the plan as it is now (the *living plan*: the [`WorkflowSpec`] with every task that was added since
//! it started) and of its [`WorkflowStatus`]. The two always hold the same phases and tasks in the same order: whoever
//! changes the spec calls [`follow`], and the functions here that add tasks do it themselves.

use super::{
    ITEM, MAX_TASKS, OnFailure, PhaseSpec, PhaseState, Problems, TaskRole, TaskSpec, TaskState, TaskStatus, WorkflowSpec, WorkflowState, WorkflowStatus, clip, for_items, normalize, phase_at, say, shown, task_at,
};
use std::collections::{BTreeSet, HashMap, HashSet};

// ───────────────────────────────── what a task needs ─────────────────────────────────

/// Something a task waits for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Need {
    /// Every task of this phase.
    Phase(usize),
    /// This task, or every agent made from it.
    Task(String),
}

/// How it stands with a [`Need`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeedState {
    /// All of it has ended, and at least one is done (or the workflow was told to do without it, or it is a review or a
    /// repair the engine added: what comes after those does not build on them).
    Met,
    Open,
    /// All of it has ended and nothing is done: it will never be met.
    Lost,
}

/// Can a waiting task start?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// These have not ended yet.
    Waits(Vec<Need>),
    /// This one can never be met.
    Never(Need),
}

/// What `task` of phase `phase` waits for: what its `needs` name, else every earlier phase; a template also its source.
pub fn needs_of(spec: &WorkflowSpec, phase: usize, task: &TaskSpec) -> Vec<Need> {
    // A check looks at work that was just reported: it waits for nobody.
    if task.role == TaskRole::Checker {
        return Vec::new();
    }
    let mut out: Vec<Need> = match &task.needs {
        None => (0..phase).map(Need::Phase).collect(),
        Some(names) => names.iter().map(|n| spec.phases.iter().position(|p| p.name == *n).map_or_else(|| Need::Task(n.clone()), Need::Phase)).collect(),
    };
    if task.is_template()
        && let Some(source) = &task.each_from
    {
        out.push(Need::Task(source.clone()));
    }
    out
}

/// The rows a need is about. What the engine adds to check a task belongs to that task and is left out.
fn rows_of<'a>(status: &'a WorkflowStatus, need: &Need) -> Vec<&'a TaskStatus> {
    match need {
        Need::Phase(i) => status.phases.get(*i).map(|p| p.tasks.iter().filter(|t| t.role != TaskRole::Checker).collect()).unwrap_or_default(),
        Need::Task(n) => status.tasks().filter(|t| t.name == *n || (t.role == TaskRole::Worker && t.of.as_deref() == Some(n))).collect(),
    }
}

pub fn need_state(status: &WorkflowStatus, need: &Need) -> NeedState {
    let rows = rows_of(status, need);
    let made = |t: &TaskStatus| matches!(t.role, TaskRole::Reviewer | TaskRole::Fixer);
    // No rows: a phase whose tasks are not written yet.
    if rows.is_empty() || rows.iter().any(|t| !t.is_settled()) {
        NeedState::Open
    } else if rows.iter().any(|t| t.is_done()) || rows.iter().all(|t| t.waived || made(t)) {
        NeedState::Met
    } else {
        NeedState::Lost
    }
}

/// Where a task that has not started stands. (One that is not known never starts.)
pub fn readiness(spec: &WorkflowSpec, status: &WorkflowStatus, task: &str) -> Readiness {
    let Some((phase, t)) = spec.phase_of(task).and_then(|i| Some((i, spec.task(task)?))) else { return Readiness::Never(Need::Task(task.to_string())) };
    let mut open = Vec::new();
    for need in needs_of(spec, phase, t) {
        match need_state(status, &need) {
            NeedState::Met => {}
            NeedState::Open => open.push(need),
            NeedState::Lost => return Readiness::Never(need),
        }
    }
    if open.is_empty() { Readiness::Ready } else { Readiness::Waits(open) }
}

/// A need in words: "`types`", "phase \"build\"".
pub fn describe(spec: &WorkflowSpec, need: &Need) -> String {
    match need {
        Need::Phase(i) => spec.phases.get(*i).map_or_else(|| format!("phase {}", i + 1), |p| format!("phase \"{}\"", p.name)),
        Need::Task(n) => format!("`{n}`"),
    }
}

// ───────────────────────────────── what comes next ─────────────────────────────────

fn waiting<'a>(spec: &'a WorkflowSpec, status: &WorkflowStatus, hold: Option<usize>) -> Vec<&'a TaskSpec> {
    let end = hold.unwrap_or(usize::MAX);
    spec.phases
        .iter()
        .enumerate()
        .flat_map(|(i, p)| p.tasks.iter().map(move |t| (i, t)))
        .filter(|(i, t)| t.role == TaskRole::Checker || *i < end)
        .filter(|(_, t)| status.task(&t.name).is_some_and(|r| r.state == TaskState::Waiting))
        .filter(|(_, t)| readiness(spec, status, &t.name) == Readiness::Ready)
        .map(|(_, t)| t)
        .collect()
}

/// The tasks that may start now, in the order to start them: begun work is finished first (checks, then what repairs
/// and reviews the result), then the plan in its order. `hold`: nothing of this phase or a later one starts.
pub fn ready(spec: &WorkflowSpec, status: &WorkflowStatus, hold: Option<usize>) -> Vec<String> {
    let mut out: Vec<&TaskSpec> = waiting(spec, status, hold).into_iter().filter(|t| !t.is_template()).collect();
    out.sort_by_key(|t| match t.role {
        TaskRole::Checker => 0,
        TaskRole::Fixer | TaskRole::Reviewer => 1,
        _ => 2,
    });
    out.into_iter().map(|t| t.name.clone()).collect()
}

/// Tasks with `each_from` whose list is complete: [`count_out`] makes their agents.
pub fn due_templates(spec: &WorkflowSpec, status: &WorkflowStatus, hold: Option<usize>) -> Vec<String> {
    waiting(spec, status, hold).into_iter().filter(|t| t.is_template()).map(|t| t.name.clone()).collect()
}

/// The tasks whose reports hold the items of `template`, in the order of the plan.
pub fn sources(spec: &WorkflowSpec, status: &WorkflowStatus, template: &str) -> Vec<String> {
    let Some(source) = spec.task(template).filter(|t| t.is_template()).and_then(|t| t.each_from.clone()) else { return Vec::new() };
    rows_of(status, &Need::Task(source)).into_iter().filter(|t| t.is_done()).map(|t| t.name.clone()).collect()
}

/// The phase whose tasks the orchestrator has to write now: the first one without tasks, when all before it has ended.
pub fn to_plan(spec: &WorkflowSpec, status: &WorkflowStatus) -> Option<usize> {
    let i = spec.phases.iter().position(|p| p.tasks.is_empty())?;
    status.phases[..i.min(status.phases.len())].iter().flat_map(|p| &p.tasks).all(TaskStatus::is_settled).then_some(i)
}

/// Something has happened to this task: an agent had it, or somebody decided about it.
fn begun(t: &TaskStatus) -> bool { !matches!(t.state, TaskState::Waiting | TaskState::Skipped) || t.waived || t.agent.is_some() || !t.tried.is_empty() }

/// The first phase of which nothing has started, with nothing started behind it either: from there the plan can change.
pub fn first_unstarted(status: &WorkflowStatus) -> usize { status.phases.iter().rposition(|p| p.tasks.iter().any(begun)).map_or(0, |i| i + 1) }

/// Bring the status in line with what has ended: tasks that can never start are skipped, phases begin and end, the
/// current phase moves on. True when something changed. (It never ends the workflow: [`verdict`] says how it ended.)
pub fn settle(spec: &WorkflowSpec, status: &mut WorkflowStatus) -> bool {
    let before = status.phases.clone();
    let at = status.current_phase;
    // Skipping one can make the next one hopeless too.
    loop {
        let lost: Vec<(String, String)> = status
            .tasks()
            .filter(|t| t.state == TaskState::Waiting)
            .filter_map(|t| match readiness(spec, status, &t.name) {
                Readiness::Never(need) => Some((t.name.clone(), format!("needs {}, which was not done", describe(spec, &need)))),
                _ => None,
            })
            .collect();
        if lost.is_empty() {
            break;
        }
        for (name, why) in lost {
            if let Some(t) = status.task_mut(&name) {
                t.state = TaskState::Skipped;
                t.note = Some(why);
            }
        }
    }
    for p in &mut status.phases {
        p.state = phase_state(spec, &p.tasks);
    }
    let ended = |p: &super::PhaseStatus| !p.tasks.is_empty() && p.tasks.iter().all(TaskStatus::is_settled);
    status.current_phase = status.phases.iter().position(|p| !ended(p)).unwrap_or(status.phases.len().saturating_sub(1));
    status.phases != before || status.current_phase != at
}

/// A phase in which nothing started stays `Waiting`, also when its tasks were skipped. One that was cut short is `Failed`,
/// and so is one with a failed task where that stops everything.
fn phase_state(spec: &WorkflowSpec, tasks: &[TaskStatus]) -> PhaseState {
    let rows: Vec<&TaskStatus> = tasks.iter().filter(|t| t.role != TaskRole::Checker).collect();
    let broke = |t: &&TaskStatus| t.state == TaskState::Cancelled || (spec.on_failure == OnFailure::StopAll && matches!(t.state, TaskState::Failed { .. }));
    if !rows.iter().any(|t| begun(t)) {
        PhaseState::Waiting
    } else if rows.iter().any(|t| !t.is_settled()) {
        PhaseState::Running
    } else if !rows.iter().any(broke) && (rows.iter().any(|t| t.is_done()) || rows.iter().all(|t| t.waived)) {
        PhaseState::Done
    } else {
        PhaseState::Failed
    }
}

/// How the workflow ends when nothing is left to do: `None` while a task is open, somebody has to decide, an agent's word
/// that the plan has to change is not answered, or a phase has no tasks yet. Only the plan's own phases count, not the
/// reviews and repairs the engine added.
pub fn verdict(spec: &WorkflowSpec, status: &WorkflowStatus) -> Option<WorkflowState> {
    if spec.phases.iter().any(|p| p.tasks.is_empty()) || status.tasks().any(|t| !t.is_settled() || t.replan.is_some()) {
        return None;
    }
    let good = spec.phases.iter().zip(&status.phases).filter(|(s, _)| !s.is_made()).all(|(_, p)| phase_state(spec, &p.tasks) == PhaseState::Done);
    Some(if good { WorkflowState::Done } else { WorkflowState::Failed })
}

/// Under [`OnFailure::StopAll`] a task that failed for good ends the rest.
pub fn stops(spec: &WorkflowSpec, status: &WorkflowStatus) -> bool {
    spec.on_failure == OnFailure::StopAll && status.tasks().any(|t| t.role == TaskRole::Worker && t.ask.is_none() && matches!(t.state, TaskState::Failed { .. }))
}

/// End everything that is open: tasks of phases that have begun are cancelled, the others skipped. Phases and tasks that
/// were never written go away. Nobody is asked any more: what an agent said about the plan stays as a note.
pub fn stop_rest(spec: &mut WorkflowSpec, status: &mut WorkflowStatus) {
    let begun = first_unstarted(status);
    let said: Vec<String> = status.phases.iter_mut().flat_map(|p| &mut p.tasks).filter_map(|t| Some(format!("{} said that the plan has to change: {}", t.name, clip(&t.replan.take()?, 300)))).collect();
    status.notes.extend(said);
    for (i, p) in status.phases.iter_mut().enumerate() {
        for t in p.tasks.iter_mut().filter(|t| !t.is_settled()) {
            t.ask = None;
            t.note = None;
            t.queued = false;
            if !t.state.is_finished() {
                t.state = if i < begun { TaskState::Cancelled } else { TaskState::Skipped };
            }
        }
        p.state = phase_state(spec, &p.tasks);
    }
    spec.phases.retain(|p| !p.tasks.is_empty());
    follow(spec, status);
}

// ───────────────────────────────── changing the plan ─────────────────────────────────

/// Make the status rows those of the plan as it is now: rows stay with their tasks, a new task gets a new row, and the row
/// of a task that is gone goes away.
pub fn follow(spec: &WorkflowSpec, status: &mut WorkflowStatus) {
    let old = std::mem::take(&mut status.phases);
    let states: HashMap<String, PhaseState> = old.iter().map(|p| (p.name.clone(), p.state)).collect();
    let mut rows: HashMap<String, TaskStatus> = old.into_iter().flat_map(|p| p.tasks).map(|t| (t.name.clone(), t)).collect();
    status.phases = spec
        .phases
        .iter()
        .map(|p| super::PhaseStatus {
            name: p.name.clone(),
            goal: p.goal.clone(),
            state: states.get(&p.name).copied().unwrap_or_default(),
            tasks: p.tasks.iter().map(|t| rows.remove(&t.name).unwrap_or_else(|| TaskStatus::of_spec(t))).collect(),
        })
        .collect();
    status.current_phase = status.current_phase.min(status.phases.len().saturating_sub(1));
}

/// Every name in use: of phases, tasks, and tasks that became several.
pub(crate) fn names(spec: &WorkflowSpec) -> HashSet<String> {
    spec.phases.iter().map(|p| p.name.clone()).chain(spec.tasks().flat_map(|t| [Some(t.name.clone()), t.of.clone()]).flatten()).collect()
}

/// What [`count_out`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counted {
    /// Agents that were added.
    pub made: usize,
    /// Items that got none, because the plan is full.
    pub left_out: Vec<String>,
}

/// Turn a template that is due into its agents: one per item, in its place. `items`: who reported it, and the item; the
/// same thing reported twice is one item. `room`: agents that may still be added. Without any item the template is done.
pub fn count_out(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, template: &str, items: &[(String, String)], room: usize) -> Counted {
    let Some(phase) = spec.phase_of(template) else { return Counted::default() };
    let Some(at) = spec.phases[phase].tasks.iter().position(|t| t.name == template && t.is_template()) else { return Counted::default() };
    let mut seen = HashSet::new();
    let mut unique: Vec<&(String, String)> = items.iter().filter(|(_, i)| !normalize(i).is_empty() && seen.insert(normalize(i))).collect();
    let room = room.min((MAX_TASKS + 1).saturating_sub(spec.agent_count()));
    let left_out: Vec<String> = unique.split_off(room.min(unique.len())).into_iter().map(|(_, i)| i.clone()).collect();
    if unique.is_empty() {
        let source = spec.phases[phase].tasks[at].each_from.clone().unwrap_or_default();
        let rows = rows_of(status, &Need::Task(source.clone()));
        let (all, done) = (rows.len(), rows.iter().filter(|t| t.is_done()).count());
        if done == 0 && left_out.is_empty() {
            without_list(status, template, &format!("`{source}`, which had to report its list, was not done"));
        } else if let Some(t) = status.task_mut(template) {
            t.state = if !left_out.is_empty() {
                TaskState::Failed { error: format!("There is no room for its {} agents: the workflow has as many as it may have.", left_out.len()) }
            } else if done < all {
                TaskState::Done { summary: format!("Nothing to do: {done} of the {all} agents of `{source}` got done, and they reported no items.") }
            } else {
                TaskState::Done { summary: format!("Nothing to do: `{source}` reported no items.") }
            };
        }
        return Counted { made: 0, left_out };
    }
    let mut taken = names(spec);
    let t = spec.phases[phase].tasks.remove(at);
    let texts: Vec<String> = unique.iter().map(|(_, i)| clip(i, super::MAX_ITEM_CHARS)).collect();
    let mut made = for_items(&t, &texts, &mut taken);
    for (m, (from, _)) in made.iter_mut().zip(&unique) {
        m.each_from = Some(from.clone());
    }
    let count = made.len();
    spec.phases[phase].tasks.splice(at..at, made);
    follow(spec, status);
    Counted { made: count, left_out }
}

/// The list of `template` was never made, so nobody works on it: not the same as a list without entries. The workflow does
/// without it, like without the task that had to report it.
pub fn without_list(status: &mut WorkflowStatus, template: &str, why: &str) {
    if let Some(t) = status.task_mut(template) {
        t.state = TaskState::Skipped;
        t.waived = true;
        t.note = Some(format!("left out: {why}"));
    }
}

/// Add tasks to a phase, behind the task `behind` and what was already added for it (else at the end).
pub(crate) fn add_tasks(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, phase: usize, behind: Option<&str>, tasks: Vec<TaskSpec>) {
    let Some(p) = spec.phases.get_mut(phase) else { return };
    let at = behind
        .and_then(|b| p.tasks.iter().rposition(|t| t.name == b || (t.role == TaskRole::Checker && t.of.as_deref() == Some(b))))
        .map_or(p.tasks.len(), |i| i + 1);
    p.tasks.splice(at..at, tasks);
    follow(spec, status);
}

/// The plan with everything that has not started replaced by `phases` (none: nothing more is started). A phase that was
/// left without tasks and has others running behind it ([`TaskSpec::needs`]) is written in its place, by its name, or
/// goes away. The names of tasks that are gone may be used again. The error is for the orchestrator.
pub fn replan(spec: &WorkflowSpec, status: &WorkflowStatus, mut phases: Vec<PhaseSpec>) -> Result<WorkflowSpec, String> {
    let from = first_unstarted(status).min(spec.phases.len());
    let idle = status.phases[..from].iter().flat_map(|p| &p.tasks).all(TaskStatus::is_settled);
    let mut next = WorkflowSpec { phases: Vec::with_capacity(from + phases.len()), ..spec.clone() };
    // How the phases that stay as they are are called in a message.
    let mut stay = Vec::new();
    for p in &spec.phases[..from] {
        if !p.tasks.is_empty() {
            stay.push(phase_at(next.phases.len(), p));
            next.phases.push(p.clone());
        } else if let Some(i) = phases.iter().position(|q| q.name == p.name) {
            let p = phases.remove(i);
            if p.tasks.is_empty() {
                return Err(unwritten(&p));
            }
            next.phases.push(p);
        }
    }
    if idle
        && next.phases.len() == stay.len()
        && let Some(p) = phases.first().filter(|p| p.tasks.is_empty())
    {
        return Err(unwritten(p));
    }
    next.phases.extend(phases);
    // A task that still waits for a phase that goes away would wait for ever.
    let there = names(&next);
    for t in next.tasks().filter(|t| status.task(&t.name).is_some_and(|r| r.state == TaskState::Waiting)) {
        if let Some(n) = t.needs.iter().flatten().find(|n| !there.contains(*n)) {
            return Err(format!("`{}` waits for `{}`, which your `phases` leave out: write that phase too, or decide `skip` for `{}` first.", t.name, shown(n), t.name));
        }
    }
    // The phases that ran stand: only what is new can be wrong.
    say(next.problems().into_iter().filter(|p| !stay.iter().any(|s| p.starts_with(s))).collect())?;
    Ok(next.expand())
}

fn unwritten(p: &PhaseSpec) -> String { format!("phase \"{}\" is next: write its `tasks` now (only a later phase may leave them out).", shown(&p.name)) }

// ───────────────────────────────── the check of a plan ─────────────────────────────────

/// `needs` and `each_from` name something that exists and comes before; nothing waits for itself; two tasks that can run
/// at the same time do not write the same file.
pub(super) fn check(spec: &WorkflowSpec, out: &mut Problems) {
    let phases: HashMap<&str, usize> = spec.phases.iter().enumerate().map(|(i, p)| (p.name.as_str(), i)).collect();
    // A task that became several is known by the name it had.
    let mut tasks: HashMap<&str, usize> = HashMap::new();
    for (i, p) in spec.phases.iter().enumerate() {
        for t in p.tasks.iter().filter(|t| t.role == TaskRole::Worker) {
            tasks.insert(&t.name, i);
            if let Some(of) = &t.of {
                tasks.insert(of, i);
            }
        }
    }
    // Tasks whose `needs` have to be written again: nothing is concluded from them.
    let mut unsure: HashSet<&str> = HashSet::new();
    for (i, p) in spec.phases.iter().enumerate() {
        for t in p.tasks.iter().filter(|t| t.role == TaskRole::Worker) {
            let at = task_at(&phase_at(i, p), t);
            let sources = t.each_from.iter().filter(|_| t.is_template()).map(|s| ("each_from", s));
            for (field, name) in t.needs.iter().flatten().map(|n| ("needs", n)).chain(sources) {
                let (phase, task) = (phases.get(name.as_str()).copied(), tasks.get(name.as_str()).copied());
                let bad = match (phase, task) {
                    (Some(_), Some(_)) => Some(format!("`{}` is both a phase and a task: rename one of them, so that `{field}` is clear.", shown(name))),
                    (None, None) => Some(format!("`{field}` names `{}`, which this plan does not have.{}", shown(name), known(&tasks, &phases, i, &t.name))),
                    (Some(_), None) if field == "each_from" => Some(format!("`each_from` names the phase `{}`: name the task whose agents report the list.", shown(name))),
                    (Some(q), None) if q == i => Some(format!("`needs` names its own phase `{}`: name the tasks of this phase it waits for.", shown(name))),
                    (None, Some(_)) if *name == t.name => Some(format!("`{field}` names the task itself: it could never start.")),
                    (Some(q), None) | (None, Some(q)) if q > i => Some(format!("`{field}` names `{}`, which is in a later phase. A later phase waits for this one, so neither could start: put them in the order they need.", shown(name))),
                    _ => None,
                };
                if let Some(bad) = bad {
                    unsure.insert(&t.name);
                    out.add(format!("{at}: {bad}"));
                }
            }
        }
    }
    // The rest walks the graph: only one of a size a plan may have.
    if spec.task_count() <= 3 * MAX_TASKS {
        match Order::of(spec) {
            Ok(order) => check_owners(spec, &order, &unsure, out),
            Err(_) if !unsure.is_empty() => {}
            Err(circle) => out.add(format!("{} wait for each other ({}): nothing of it could ever start. Take one of these `needs` away.", if circle.len() > 2 { "these tasks" } else { "two tasks" }, circle_text(&circle))),
        }
    }
}

fn circle_text(circle: &[String]) -> String {
    let next = circle.iter().cycle().skip(1);
    circle.iter().zip(next).map(|(a, b)| format!("`{a}` needs `{b}`")).collect::<Vec<_>>().join(", ")
}

/// What `needs` could have named: the tasks and phases up to phase `i`.
fn known(tasks: &HashMap<&str, usize>, phases: &HashMap<&str, usize>, i: usize, me: &str) -> String {
    let mut all: Vec<&str> = tasks.iter().filter(|(n, q)| **q <= i && **n != me).map(|(n, _)| *n).chain(phases.iter().filter(|(_, q)| **q < i).map(|(n, _)| *n)).collect();
    all.sort_unstable();
    all.dedup();
    if all.is_empty() {
        return " Nothing comes before it: leave the field out.".into();
    }
    let more = if all.len() > 12 { ", …" } else { "" };
    format!(" It can name: {}{more}.", all.iter().take(12).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "))
}

/// Which task surely ends before which other one starts.
struct Order {
    /// Task `i` of the plan: the tasks before it, one bit each.
    before: Vec<Vec<u64>>,
}

impl Order {
    /// Err: tasks that wait for each other, in a circle.
    fn of(spec: &WorkflowSpec) -> Result<Order, Vec<String>> {
        let all: Vec<(usize, &TaskSpec)> = spec.phases.iter().enumerate().flat_map(|(i, p)| p.tasks.iter().map(move |t| (i, t))).collect();
        let direct: Vec<Vec<usize>> = all
            .iter()
            .map(|(i, t)| {
                let needs = needs_of(spec, *i, t);
                let is = |need: &Need, (j, x): &(usize, &TaskSpec)| match need {
                    Need::Phase(q) => q == j,
                    Need::Task(n) => x.name == *n || (x.role == TaskRole::Worker && x.of.as_ref() == Some(n)),
                };
                (0..all.len()).filter(|k| needs.iter().any(|n| is(n, &all[*k]))).collect()
            })
            .collect();
        let words = all.len().div_ceil(64);
        let mut before = vec![vec![0u64; words]; all.len()];
        // 0: not seen, 1: on the way, 2: done.
        let mut state = vec![0u8; all.len()];
        for start in 0..all.len() {
            let mut path = vec![(start, 0usize)];
            while let Some((n, k)) = path.pop() {
                if k == 0 {
                    if state[n] == 2 {
                        continue;
                    }
                    state[n] = 1;
                }
                if let Some(&d) = direct[n].get(k) {
                    path.push((n, k + 1));
                    if state[d] == 1 {
                        let from = path.iter().position(|(x, _)| *x == d).unwrap_or(0);
                        return Err(path[from..].iter().map(|(x, _)| all[*x].1.name.clone()).collect());
                    }
                    if state[d] == 0 {
                        path.push((d, 0));
                    }
                } else {
                    state[n] = 2;
                    for &d in &direct[n] {
                        let theirs = before[d].clone();
                        for (w, b) in before[n].iter_mut().zip(theirs) {
                            *w |= b;
                        }
                        before[n][d / 64] |= 1 << (d % 64);
                    }
                }
            }
        }
        Ok(Order { before })
    }

    fn at_once(&self, a: usize, b: usize) -> bool {
        let has = |x: usize, y: usize| self.before[x][y / 64] & (1 << (y % 64)) != 0;
        a != b && !has(a, b) && !has(b, a)
    }
}

/// One owner per file at a time. Only declared `writes` are compared.
fn check_owners(spec: &WorkflowSpec, order: &Order, unsure: &HashSet<&str>, out: &mut Problems) {
    let all: Vec<(usize, &TaskSpec)> = spec.phases.iter().enumerate().flat_map(|(i, p)| p.tasks.iter().map(move |t| (i, t))).collect();
    // Path -> who writes it: the task, and which entry of its list.
    let mut owners: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut paths: Vec<(String, usize, usize)> = Vec::new();
    for (n, (_, t)) in all.iter().enumerate().filter(|(_, (_, t))| t.role == TaskRole::Worker && !t.is_template() && !unsure.contains(t.name.as_str())) {
        let one = [String::new()];
        let items: &[String] = if t.each.is_empty() { &one } else { &t.each };
        for (k, item) in items.iter().enumerate() {
            for w in t.writes.iter().flatten().filter(|w| k == 0 || w.contains(ITEM)) {
                let path = folded(&w.replace("{{item}}", ITEM).replace(ITEM, item));
                owners.entry(path.clone()).or_default().push((n, k));
                paths.push((path, n, k));
            }
        }
    }
    let mut told: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (path, n, k) in &paths {
        let mut up = Some(path.as_str());
        while let Some(p) = up {
            for (m, j) in owners.get(p).into_iter().flatten() {
                let clash = if m == n { j != k } else { order.at_once(*n, *m) };
                if !clash || !told.insert((*n.min(m), *n.max(m))) {
                    continue;
                }
                let (first, second) = (all[*n.min(m)], all[*n.max(m)]);
                let shown_path = if path.is_empty() { "the whole project" } else { path };
                if m == n {
                    out.add(format!("{}: two entries of `each` lead to the same `writes` (`{shown_path}`): give every agent files of its own.", task_at(&phase_at(first.0, &spec.phases[first.0]), first.1)));
                } else {
                    out.add(format!(
                        "{}: `{shown_path}` belongs to both \"{}\" and \"{}\", which can run at the same time. Give it to one of them, or to a task in an earlier or later phase, or let one need the other (`needs`).",
                        phase_at(second.0, &spec.phases[second.0]),
                        shown(&first.1.name),
                        shown(&second.1.name)
                    ));
                }
            }
            up = if p.is_empty() { None } else { Some(p.rfind('/').map_or("", |i| &p[..i])) };
        }
    }
}

// ───────────────────────────────── paths ─────────────────────────────────

/// A path of `writes` in one form: no `./`, no slash at the end; `src/**` and `src/*` are the folder, `.` is `""`.
pub(crate) fn folded(p: &str) -> String {
    let mut p = p.trim();
    while let Some(rest) = p.strip_prefix("./") {
        p = rest;
    }
    let mut out = p.trim_end_matches('/');
    for tail in ["/**", "/*"] {
        out = out.strip_suffix(tail).unwrap_or(out).trim_end_matches('/');
    }
    if matches!(out, "." | "**" | "*") { String::new() } else { out.to_string() }
}

/// Is the file `path` one that `writes` names, or inside a folder it names?
pub fn owns(writes: &[String], path: &str) -> bool {
    let path = folded(path);
    writes.iter().map(|w| folded(w)).any(|w| w.is_empty() || path == w || path.strip_prefix(w.as_str()).is_some_and(|rest| rest.starts_with('/')))
}
