//! What the orchestrator and the owner decide while a workflow runs (docs/specs/pragma-engine.md §8).
//!
//! * The orchestrator answers with one tool, `steer_workflow` ([`Steer`]): what becomes of a failed task, the phases from
//!   here on, words for everybody who starts later. [`Steer::apply`] checks it and changes the living plan.
//! * The owner has the same decisions, and pause, resume and the limits ([`WorkflowAction`]).

use super::faults::{TaskAsk, TaskFault, TaskTry};
use super::graph::{first_unstarted, follow, replan, to_plan};
use super::review::ReviewState;
use super::{MAX_CONTEXT_CHARS, PhaseSpec, ReviewSpec, TaskRole, TaskState, TaskStatus, TaskStep, WorkflowSpec, WorkflowStatus, clip, one_line, say, shown};
use crate::Millis;
use serde::{Deserialize, Serialize};

/// Longest words for the next agent of a task.
pub const MAX_NOTE_CHARS: usize = 4_000;

/// What becomes of a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    /// A fresh agent does it, from the orchestrator's branch as it is now, with the note added to the task.
    Retry,
    /// Its result is taken as it is, proved or not, and merged.
    Accept,
    /// The workflow does without it; what needs it starts anyway.
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDecision {
    pub task: String,
    #[serde(rename = "do")]
    pub act: Act,
    /// Retry: what the next agent has to know. Accept and skip: why.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Retry: the effort of the next agent. Default: as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// One answer of the orchestrator. Empty: go on as planned.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Steer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskDecision>,
    /// Everything that should still run, in order: it replaces every phase of which nothing has started. `Some([])`:
    /// nothing more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phases: Option<Vec<PhaseSpec>>,
    /// Added to what every later agent is told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The review of the whole result, instead of the one the plan had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewSpec>,
}

impl Steer {
    pub fn is_empty(&self) -> bool { *self == Steer::default() }

    /// Check the answer against the plan as it is now, and carry it out in the plan and its status, or change nothing.
    /// `by`: who decides, as `@name`. The engine then stops agents whose task no longer runs, and starts what is ready.
    pub fn apply(&self, spec: &mut WorkflowSpec, status: &mut WorkflowStatus, by: &str, now: Millis) -> Result<(), String> { self.carry_out(spec, status, by, now, true) }

    /// [`Steer::apply`] for a person's decision about tasks. It answers nothing else: a phase that is still to be written and
    /// a plan that was called wrong stay the orchestrator's to answer.
    pub fn decide(&self, spec: &mut WorkflowSpec, status: &mut WorkflowStatus, by: &str, now: Millis) -> Result<(), String> { self.carry_out(spec, status, by, now, false) }

    fn carry_out(&self, spec: &mut WorkflowSpec, status: &mut WorkflowStatus, by: &str, now: Millis, answers: bool) -> Result<(), String> {
        let mut wrong = Vec::new();
        for (i, d) in self.tasks.iter().enumerate() {
            if self.tasks[..i].iter().any(|x| x.task == d.task) {
                wrong.push(format!("`{}` is decided twice: once is enough.", shown(&d.task)));
            } else if let Err(e) = may(status, d) {
                wrong.push(e);
            }
        }
        say(wrong)?;
        let mut plan = spec.clone();
        if let Some(words) = self.context.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            let after = status.phases.iter().take(first_unstarted(status)).next_back().map(|p| format!(" after phase \"{}\"", p.name)).unwrap_or_default();
            plan.context = format!("{}\n\nDecided by {by}{after}:\n{words}", plan.context.trim_end()).trim_start().to_string();
            if plan.context.chars().count() > MAX_CONTEXT_CHARS {
                return Err(format!("`context` would grow over {MAX_CONTEXT_CHARS} characters, and every agent reads it: say it shorter, or commit the long part as a file and name it."));
            }
        }
        if let Some(r) = &self.review {
            plan.review = Some(r.clone());
        }
        match &self.phases {
            Some(p) => plan = replan(&plan, status, p.clone())?,
            // Nothing at all, and the next phase is still to be written: that is what it was asked for. (A decision about a task
            // counts, and the phase stays open.)
            None => {
                if let Some(i) = to_plan(&plan, status).filter(|_| answers && self.tasks.is_empty()) {
                    return Err(format!("phase \"{}\" has no tasks yet, and everything before it has ended: give `phases`, everything that should still run ([] when nothing more should).", shown(&plan.phases[i].name)));
                }
                // The phases stand as they are; only the words for the whole workflow are new.
                say(plan.problems().into_iter().filter(|p| p.starts_with("the workflow")).collect())?;
            }
        }
        for d in &self.tasks {
            carry_out(&mut plan, status, d, by, now);
        }
        for t in status.phases.iter_mut().flat_map(|p| &mut p.tasks).filter(|_| answers) {
            t.replan = None;
        }
        *spec = plan;
        follow(spec, status);
        Ok(())
    }
}

/// May this be decided now?
fn may(status: &WorkflowStatus, d: &TaskDecision) -> Result<(), String> {
    let name = shown(&d.task);
    let Some(t) = status.task(&d.task).filter(|t| t.role == TaskRole::Worker) else {
        let open: Vec<String> = status.tasks().filter(|t| t.ask.is_some()).map(|t| format!("`{}`", t.name)).collect();
        return Err(format!("this workflow has no task `{name}`.{}", if open.is_empty() { " No task waits for a decision.".to_string() } else { format!(" These wait for a decision: {}.", open.join(", ")) }));
    };
    if d.note.chars().count() > MAX_NOTE_CHARS {
        return Err(format!("the note for `{name}` is longer than {MAX_NOTE_CHARS} characters: say what was missing, not the whole task again."));
    }
    let word = match d.act {
        Act::Retry => "retry",
        Act::Accept => "accept",
        Act::Skip => "skip",
    };
    match (&t.state, d.act) {
        (_, Act::Accept) if t.ask.is_some() && t.agent.is_none() => Err(format!("`{name}` never had an agent, so there is no result to accept: `retry` or `skip` it.")),
        _ if t.ask.is_some() => Ok(()),
        (TaskState::Running, Act::Retry | Act::Skip) | (TaskState::Waiting, Act::Skip) => Ok(()),
        (TaskState::Waiting, _) => Err(format!("`{name}` has not started: change it with `phases`, or `skip` it.")),
        (TaskState::Running, Act::Accept) => Err(format!("`{name}` still works: there is no result to accept yet.")),
        (TaskState::Done { .. }, _) => Err(format!("`{name}` is done and merged: put what is wrong with it into a new task under a new name (`{word}` does nothing here).")),
        _ => Err(format!("`{name}` has ended and nobody waits for a decision on it: put its work into a new task under a new name.")),
    }
}

fn carry_out(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, d: &TaskDecision, by: &str, now: Millis) {
    let note = d.note.trim();
    let effort = d.effort.as_deref().map(str::trim).filter(|e| !e.is_empty()).map(str::to_lowercase);
    if d.act != Act::Accept {
        end_looks(status, &d.task, by, now);
    }
    let Some(row) = status.task_mut(&d.task) else { return };
    let ask = row.ask.take();
    row.queued = false;
    match d.act {
        Act::Retry => {
            if let Some(t) = spec.task_mut(&d.task) {
                if !note.is_empty() {
                    t.task.push_str(&format!("\n\n{by} adds, after another agent tried: {note}"));
                }
                if effort.is_some() {
                    t.effort = effort.clone();
                }
            }
            let mut tried = std::mem::take(&mut row.tried);
            if let Some(agent) = row.agent {
                let (fault, why) = ask.map_or((TaskFault::Stopped, format!("{by} wanted another agent for it")), |a| (a.fault, a.why));
                tried.push(TaskTry::new(agent, fault, &why, row.effort.clone(), now));
            }
            *row = TaskStatus { tried, effort: effort.or_else(|| row.effort.clone()), tokens: row.tokens, name: row.name.clone(), goal: row.goal.clone(), of: row.of.clone(), item: row.item.clone(), ..Default::default() };
        }
        Act::Accept => {
            row.state = TaskState::Running;
            row.step = TaskStep::Merge;
            row.finished_ms = None;
            row.note = Some(decided("accepted", by, note));
        }
        Act::Skip => {
            row.state = TaskState::Skipped;
            row.step = TaskStep::Work;
            row.waived = true;
            row.finished_ms = Some(now);
            row.note = Some(decided("skipped", by, note));
        }
    }
}

/// The work of `task` is replaced or left out: whoever still looks at it, or was to, ends. What they would find is about
/// work that nobody wants any more.
fn end_looks(status: &mut WorkflowStatus, task: &str, by: &str, now: Millis) {
    for t in status.phases.iter_mut().flat_map(|p| &mut p.tasks).filter(|t| t.role == TaskRole::Checker && t.of.as_deref() == Some(task) && !t.state.is_finished()) {
        t.state = TaskState::Cancelled;
        t.finished_ms = Some(now);
        t.note = Some(format!("{by} no longer wants the work it looked at"));
    }
    if let Some(r) = status.task_mut(task).and_then(|t| t.review.as_mut()).filter(|r| matches!(r.state, ReviewState::Looking | ReviewState::Fixing)) {
        r.state = ReviewState::Unchecked;
    }
}

fn decided(what: &str, by: &str, why: &str) -> String {
    let why = clip(&one_line(why), 200);
    if why.is_empty() { format!("{what} by {by}") } else { format!("{what} by {by}: {why}") }
}

/// Somebody has to decide about `task`: it has failed, but what needs it waits.
pub fn ask(status: &mut WorkflowStatus, task: &str, fault: TaskFault, why: &str, owner: bool, now: Millis) {
    let Some(t) = status.task_mut(task) else { return };
    let why = clip(why, super::MAX_STATUS_TEXT);
    t.state = TaskState::Failed { error: why.clone() };
    t.step = TaskStep::Work;
    t.queued = false;
    t.finished_ms = Some(now);
    t.note = None;
    t.ask = Some(TaskAsk { fault, why, owner, since_ms: now });
}

/// The tasks somebody has to decide about.
pub fn asked(status: &WorkflowStatus) -> Vec<&TaskStatus> { status.tasks().filter(|t| t.ask.is_some()).collect() }

/// What the orchestrator has to do before the plan goes on: tasks to decide, a phase to write, plans that were called
/// wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Questions {
    /// Tasks of which it has to say what becomes of them.
    pub tasks: Vec<String>,
    /// The phase whose tasks it has to write now.
    pub plan: Option<usize>,
    /// Tasks whose agents say that the plan has to change.
    pub replan: Vec<String>,
}

impl Questions {
    pub fn of(spec: &WorkflowSpec, status: &WorkflowStatus) -> Self {
        Self {
            tasks: asked(status).into_iter().filter(|t| t.ask.as_ref().is_some_and(|a| !a.owner)).map(|t| t.name.clone()).collect(),
            plan: to_plan(spec, status),
            replan: status.tasks().filter(|t| t.replan.is_some()).map(|t| t.name.clone()).collect(),
        }
    }

    pub fn is_empty(&self) -> bool { *self == Self::default() }

    /// Nothing of this phase or a later one starts before the answer (`None`: what can go on goes on).
    pub fn hold(&self, status: &WorkflowStatus) -> Option<usize> { (!self.replan.is_empty()).then(|| first_unstarted(status)) }
}

// ───────────────────────────────── the owner ─────────────────────────────────

/// What the owner does with a running workflow (`Request::SteerWorkflow`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "do")]
pub enum WorkflowAction {
    /// Every turn of its agents is cut, nothing new starts, nothing is lost.
    Pause,
    /// Everybody goes on where it stopped.
    Resume,
    /// Change how many run at once, or what it may cost.
    Limits {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_parallel: Option<u8>,
        /// Left out: as it is. `null`: no limit.
        #[serde(default, skip_serializing_if = "Option::is_none", with = "crate::manage::double_option")]
        budget_micro_usd: Option<Option<u64>>,
    },
    /// Say what becomes of tasks, like the orchestrator can.
    Decide { tasks: Vec<TaskDecision> },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PausedBy {
    Owner,
    /// It has cost what it may ([`WorkflowStatus::budget_micro_usd`]).
    Budget,
    /// A key, a sign-in or an empty account: the owner has to set it right.
    Setup,
    /// The disk is nearly full. It goes on by itself when there is room again.
    Disk,
    #[default]
    #[serde(other)]
    Other,
}

/// A workflow that stands still until somebody or something ends it. It costs nothing meanwhile and never runs out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPause {
    pub by: PausedBy,
    /// One sentence for people.
    pub why: String,
    pub since_ms: Millis,
}
