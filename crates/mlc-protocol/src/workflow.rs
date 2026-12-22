//! Workflows: phases (waves) of focused tasks.
//!
//! A [`WorkflowSpec`] has ordered [`PhaseSpec`]s; a phase has several [`TaskSpec`]s; each task is ONE agent with ONE
//! clear goal. All tasks of a phase run in parallel. When every task of a phase has finished the next phase starts,
//! and by default it is told what the previous phase produced ([`PhaseSpec::pass_results`]). A failed task stops the
//! workflow or is tolerated ([`OnFailure`]).
//!
//! The owner's rule is that many *targeted* agents beat a few vague ones, so the contract enforces clarity:
//! [`WorkflowSpec::validate`] refuses work whose goals, instructions or acceptance are too thin to hand to an agent
//! that does not see anyone's conversation, and its messages say what a good one looks like (a model that is refused
//! reads the message and rewrites the spec).
//!
//! This module is shapes and validation only. The executor is `mlc-daemon`'s `workflow.rs`; the agent tools are
//! `mlc-agent`'s `tools/workflow.rs`.

use crate::ids::{AgentId, CategoryId};
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// `wf_` and a ULID string, made by the daemon.
pub type WorkflowId = String;

/// Most phases (waves) in one workflow.
pub const MAX_PHASES: usize = 8;
/// Most tasks (agents) in one phase.
pub const MAX_TASKS_PER_PHASE: usize = 16;
/// Most tasks in the whole workflow.
pub const MAX_TASKS: usize = 40;
/// Longest handle (workflow, phase or task name).
pub const MAX_NAME_CHARS: usize = 32;
/// A goal is one sentence: what is true when the work is done.
pub const MIN_GOAL_CHARS: usize = 12;
pub const MAX_GOAL_CHARS: usize = 500;
/// A task is a self-contained instruction: the agent sees nothing else.
pub const MIN_TASK_CHARS: usize = 60;
pub const MAX_TASK_CHARS: usize = 20_000;
/// Acceptance says how anyone can tell the task is done.
pub const MIN_ACCEPTANCE_CHARS: usize = 12;
pub const MAX_ACCEPTANCE_CHARS: usize = 4_000;

fn yes() -> bool { true }

// ───────────────────────────────── the plan ───────────────────────────────────

/// One agent with one clear goal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Short handle, unique in the workflow: `[a-z0-9-]`, at most 32 characters. It becomes the agent's name.
    #[serde(default)]
    pub name: String,
    /// One sentence: what is true when this agent is done.
    #[serde(default)]
    pub goal: String,
    /// The full self-contained instruction. The agent does not see the workflow's other tasks or anyone's conversation.
    #[serde(default)]
    pub task: String,
    /// How the agent and the next phase can tell it is done: files, tests, output.
    #[serde(default)]
    pub acceptance: String,
    /// `provider:model` the orchestrator asked for. Not used: the owner chooses the workers' model (`agents.pragma.model`,
    /// else a copy of the orchestrator's own); [`WorkflowStatus::notes`] says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The worker's reasoning effort, a level of its model (one it lacks becomes the nearest). Default: the model's own.
    /// Never `"pragma"`: a worker does not start agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<crate::tuning::GuardrailPreset>,
}

/// A wave: tasks that run in parallel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSpec {
    #[serde(default)]
    pub name: String,
    /// What is true when the whole phase is done.
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub tasks: Vec<TaskSpec>,
    /// The next phase's tasks are told what this phase produced (each task's summary). Default true.
    #[serde(default = "yes")]
    pub pass_results: bool,
}

impl Default for PhaseSpec {
    fn default() -> Self { Self { name: String::new(), goal: String::new(), tasks: Vec::new(), pass_results: true } }
}

/// What a failed task does to the workflow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    /// The phase's other tasks are cancelled, later phases are skipped and the workflow fails.
    #[default]
    StopAll,
    /// The phase finishes anyway; the next phase is told which tasks failed.
    Continue,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSpec {
    /// Short handle, `[a-z0-9-]`, at most 32 characters.
    #[serde(default)]
    pub name: String,
    /// What is true when the whole workflow is done.
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub phases: Vec<PhaseSpec>,
    #[serde(default)]
    pub on_failure: OnFailure,
    /// At most this many tasks run at once (default: all tasks of the phase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u8>,
}

impl WorkflowSpec {
    /// Tasks in all phases.
    pub fn task_count(&self) -> usize { self.phases.iter().map(|p| p.tasks.len()).sum() }

    /// Refuse vague or unsafe work. The message names the phase and the task and says what a good one looks like.
    pub fn validate(&self) -> Result<(), String> {
        check_handle("the workflow", "name", &self.name)?;
        check_text("the workflow", "goal", &self.goal, MIN_GOAL_CHARS, MAX_GOAL_CHARS, GOAL_HELP)?;
        if self.phases.is_empty() {
            return Err("a workflow needs at least one phase, and a phase at least one task. Split the work into waves: the first phase gathers or prepares (one agent per question or area), a later phase builds on what it found, a last one verifies.".into());
        }
        if self.phases.len() > MAX_PHASES {
            return Err(format!("a workflow has at most {MAX_PHASES} phases, this one has {}. Merge phases that do not depend on each other's results.", self.phases.len()));
        }
        if self.max_parallel == Some(0) {
            return Err("`max_parallel` is 0, so nothing could ever run: leave it out to run every task of a phase at once, or give 1 or more.".into());
        }
        let total = self.task_count();
        if total > MAX_TASKS {
            return Err(format!("a workflow has at most {MAX_TASKS} tasks, this one has {total}. Give each agent a bigger, still single-purpose slice, or split the work into two workflows."));
        }

        let mut phase_names = HashSet::new();
        let mut task_names = HashSet::new();
        for (pi, phase) in self.phases.iter().enumerate() {
            let at = format!("phase {} (\"{}\")", pi + 1, shown(&phase.name));
            check_handle(&at, "name", &phase.name)?;
            if !phase_names.insert(phase.name.as_str()) {
                return Err(format!("{at}: the phase name is used twice. Phase names must be unique, e.g. `survey`, `build`, `verify`."));
            }
            if phase.goal.trim().is_empty() {
                return Err(format!("{at}: the phase has no goal. Write one sentence: what is true when every task of this phase is done."));
            }
            check_text(&at, "goal", &phase.goal, 1, MAX_GOAL_CHARS, GOAL_HELP)?;
            if phase.tasks.is_empty() {
                return Err(format!("{at}: the phase has no tasks. Every phase needs at least one task: one agent with one goal."));
            }
            if phase.tasks.len() > MAX_TASKS_PER_PHASE {
                return Err(format!("{at}: {} tasks, at most {MAX_TASKS_PER_PHASE} run in one phase. Put the rest in a following phase.", phase.tasks.len()));
            }
            for task in &phase.tasks {
                let at = format!("{at}, task \"{}\"", shown(&task.name));
                check_handle(&at, "name", &task.name)?;
                if !task_names.insert(task.name.as_str()) {
                    return Err(format!("{at}: the task name is used twice in this workflow (names are unique across all phases because each one becomes an agent's name). Name each task for what it does, e.g. `map-routes`, `write-tests`."));
                }
                check_text(&at, "goal", &task.goal, MIN_GOAL_CHARS, MAX_GOAL_CHARS, GOAL_HELP)?;
                check_text(&at, "task", &task.task, MIN_TASK_CHARS, MAX_TASK_CHARS, TASK_HELP)?;
                check_text(&at, "acceptance", &task.acceptance, MIN_ACCEPTANCE_CHARS, MAX_ACCEPTANCE_CHARS, ACCEPTANCE_HELP)?;
                if crate::pragma::is_pragma(task.effort.as_deref()) {
                    return Err(format!("{at}: `effort` cannot be pragma: a worker does not start agents of its own. Use low, medium, high, xhigh or max."));
                }
                for (field, value) in [("model", &task.model), ("effort", &task.effort)] {
                    if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                        return Err(format!("{at}: `{field}` is empty: leave it out to use the default."));
                    }
                }
            }
            // Tasks of one phase run side by side: two with the same instruction would do the same work twice.
            for (i, a) in phase.tasks.iter().enumerate() {
                let key = normalize(&a.task);
                for b in &phase.tasks[..i] {
                    if normalize(&b.task) == key {
                        return Err(format!(
                            "{at}: tasks \"{}\" and \"{}\" have the same instruction. Parallel agents each need their own slice of the work (a different area, file set, question or angle): say exactly what is different for each, or merge them into one task.",
                            b.name, a.name
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

const GOAL_HELP: &str = "A good goal is one sentence naming what is true when the work is done, e.g. \"The login endpoint rejects wrong passwords and has tests for it.\"";
const TASK_HELP: &str = "A good task is a complete instruction the agent can follow without asking anyone: what to do, where (files, modules), what to use and what not to touch, e.g. \"In crates/auth/src/login.rs make verify() return an error for an empty password, add a unit test next to it for that case, and do not change the public signature.\"";
const ACCEPTANCE_HELP: &str = "Good acceptance says how to tell it is done, e.g. \"cargo test -p auth passes and login.rs has the new test.\"";

/// Lowercase text with every run of whitespace and punctuation collapsed, so copy-pasted tasks compare equal even
/// when someone changed the spacing, the case or the trailing full stop.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = false;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

/// A name for an error message: bounded, one line.
fn shown(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(40).collect()
}

fn is_handle(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= MAX_NAME_CHARS && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn check_handle(at: &str, field: &str, value: &str) -> Result<(), String> {
    if is_handle(value) {
        return Ok(());
    }
    let why = if value.trim().is_empty() { "is empty".to_string() } else { format!("is `{}`", shown(value)) };
    Err(format!("{at}: `{field}` {why}. It must be a short lowercase handle of letters a-z, digits and `-` (at most {MAX_NAME_CHARS} characters), e.g. `map-routes`."))
}

fn check_text(at: &str, field: &str, value: &str, min: usize, max: usize, help: &str) -> Result<(), String> {
    let n = value.trim().chars().count();
    if n == 0 {
        return Err(format!("{at}: `{field}` is empty. {help}"));
    }
    if n < min {
        return Err(format!("{at}: `{field}` is {n} characters, too thin (at least {min}). {help}"));
    }
    if value.chars().count() > max {
        return Err(format!("{at}: `{field}` is longer than {max} characters. Keep it to what the agent needs; put long material in a file and name it."));
    }
    Ok(())
}

// ─────────────────────────────── what is running ──────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum TaskState {
    #[default]
    Waiting,
    Running,
    /// `summary` is the agent's `finish_task` summary.
    Done { summary: String },
    Failed { error: String },
    /// Never started: an earlier phase stopped the workflow.
    Skipped,
    /// Stopped while waiting or running because the workflow was cancelled or a sibling failed.
    Cancelled,
}

impl TaskState {
    /// Nothing more will happen to this task.
    pub fn is_finished(&self) -> bool { !matches!(self, TaskState::Waiting | TaskState::Running) }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatus {
    pub name: String,
    pub goal: String,
    #[serde(default)]
    pub state: TaskState,
    /// The agent doing it, once started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<Millis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<Millis>,
    /// The effort the worker runs at, as asked (`None`: its model's default). Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseState {
    #[default]
    Waiting,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseStatus {
    pub name: String,
    pub goal: String,
    #[serde(default)]
    pub state: PhaseState,
    #[serde(default)]
    pub tasks: Vec<TaskStatus>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowState {
    #[default]
    Running,
    Done,
    Failed,
    Cancelled,
}

impl WorkflowState {
    pub fn is_finished(self) -> bool { self != WorkflowState::Running }
}

/// What a running workflow waits for ([`WorkflowStatus::waiting`]). It is a field and not a [`WorkflowState`], because
/// an older client cannot read a state it does not know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    /// Merging a worker's branch into the orchestrator's branch needs a decision ([`WorkflowWait::merge`]).
    Merge,
    /// A worker waits for the owner: a permission, a question, a plan, a hold only the owner can end.
    Owner,
    /// A provider's limit or a spend cap: it goes on by itself at the reset.
    Limit,
    /// No room for another agent now (the project's live agents, the online cap), or mlcd restarts for an update.
    Room,
    /// A kind this build does not know: show [`WorkflowWait::text`].
    #[default]
    #[serde(other)]
    Other,
}

/// Why nothing moves right now, in words for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowWait {
    pub kind: WaitKind,
    /// One sentence: "Merging @api into your branch needs a decision on 2 files."
    pub text: String,
    /// [`WaitKind::Merge`]: the pending merge (`Request::Conflicts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    /// The worker it is about, if one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    pub since_ms: Millis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStatus {
    pub id: WorkflowId,
    pub name: String,
    pub goal: String,
    pub category: CategoryId,
    /// The agent that started it; `None`: a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentId>,
    #[serde(default)]
    pub state: WorkflowState,
    /// Index into `phases` of the phase running now (the last one once finished).
    #[serde(default)]
    pub current_phase: usize,
    #[serde(default)]
    pub phases: Vec<PhaseStatus>,
    pub created_ms: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<Millis>,
    /// The closing report (what was done, what failed), once finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Running, but nothing moves until this is settled. Never set once finished. Additive, like all below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WorkflowWait>,
    /// The model every worker runs on, `provider:model`, fixed when the workflow starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    /// Workers at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u8>,
    /// What the orchestrator should know about how its request was carried out ("the owner chose the workers' model:
    /// `model` of map-routes was not used").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl WorkflowStatus {
    /// The status of a workflow that has just been accepted: running, the first phase current, nothing started.
    pub fn from_spec(id: WorkflowId, category: CategoryId, owner: Option<AgentId>, spec: &WorkflowSpec, now: Millis) -> Self {
        let phases = spec
            .phases
            .iter()
            .map(|p| PhaseStatus {
                name: p.name.clone(),
                goal: p.goal.clone(),
                state: PhaseState::Waiting,
                tasks: p
                    .tasks
                    .iter()
                    .map(|t| TaskStatus { name: t.name.clone(), goal: t.goal.clone(), state: TaskState::Waiting, agent: None, started_ms: None, finished_ms: None, effort: t.effort.clone() })
                    .collect(),
            })
            .collect();
        Self {
            id,
            name: spec.name.clone(),
            goal: spec.goal.clone(),
            category,
            owner,
            state: WorkflowState::Running,
            current_phase: 0,
            phases,
            created_ms: now,
            finished_ms: None,
            report: None,
            waiting: None,
            worker_model: None,
            max_parallel: spec.max_parallel,
            notes: Vec::new(),
        }
    }

    /// `(finished tasks, all tasks)`, for a progress bar.
    pub fn progress(&self) -> (usize, usize) {
        let all = self.phases.iter().flat_map(|p| &p.tasks);
        (all.clone().filter(|t| t.state.is_finished()).count(), all.count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(name: &str, what: &str) -> TaskSpec {
        TaskSpec {
            name: name.into(),
            goal: format!("{what} is understood and written down"),
            task: format!("Read the {what} code under crates/ and write a short note in notes/{name}.md listing every public function with one line on what it does."),
            acceptance: format!("notes/{name}.md exists and lists each public function."),
            ..TaskSpec::default()
        }
    }

    fn good() -> WorkflowSpec {
        WorkflowSpec {
            name: "survey-and-fix".into(),
            goal: "The auth and billing modules are surveyed and the findings are fixed.".into(),
            phases: vec![
                PhaseSpec { name: "survey".into(), goal: "Both modules are documented in notes.".into(), tasks: vec![task("auth", "auth"), task("billing", "billing")], pass_results: true },
                PhaseSpec { name: "fix".into(), goal: "Every finding of the survey is fixed.".into(), tasks: vec![task("fixer", "fixer")], pass_results: true },
            ],
            on_failure: OnFailure::StopAll,
            max_parallel: Some(2),
        }
    }

    fn refused(spec: &WorkflowSpec) -> String { spec.validate().expect_err("should be refused") }

    #[test]
    fn a_good_two_phase_spec_is_accepted() {
        good().validate().unwrap();
        assert_eq!(good().task_count(), 3);
    }

    #[test]
    fn empty_work_is_refused() {
        let mut s = good();
        s.phases.clear();
        assert!(refused(&s).contains("at least one phase"));
        let mut s = good();
        s.phases[1].tasks.clear();
        let m = refused(&s);
        assert!(m.contains("phase 2") && m.contains("\"fix\"") && m.contains("at least one task"), "{m}");
    }

    #[test]
    fn limits_are_enforced() {
        let mut s = good();
        s.phases = (0..=MAX_PHASES).map(|i| PhaseSpec { name: format!("p{i}"), goal: "A goal for it.".into(), tasks: vec![task(&format!("t{i}"), "x")], pass_results: true }).collect();
        assert!(refused(&s).contains(&format!("at most {MAX_PHASES} phases")));
        let mut s = good();
        s.phases = vec![PhaseSpec { name: "wide".into(), goal: "Everything is covered.".into(), tasks: (0..=MAX_TASKS_PER_PHASE).map(|i| task(&format!("t{i}"), &format!("part {i}"))).collect(), pass_results: true }];
        let m = refused(&s);
        assert!(m.contains("\"wide\"") && m.contains(&format!("at most {MAX_TASKS_PER_PHASE}")), "{m}");
        // 3 phases of 16 is 48 tasks, over the total of 40.
        let phases = (0..3)
            .map(|p| PhaseSpec { name: format!("p{p}"), goal: "Everything is covered.".into(), tasks: (0..16).map(|i| task(&format!("t{p}-{i}"), &format!("part {p} {i}"))).collect(), pass_results: true })
            .collect();
        let s = WorkflowSpec { phases, ..good() };
        assert!(refused(&s).contains(&format!("at most {MAX_TASKS} tasks")));
        let mut s = good();
        s.max_parallel = Some(0);
        assert!(refused(&s).contains("max_parallel"));
    }

    #[test]
    fn names_must_be_lowercase_handles() {
        for bad in ["", "Auth", "two words", "a_b", &"x".repeat(MAX_NAME_CHARS + 1), "ünï"] {
            let mut s = good();
            s.phases[0].tasks[0].name = bad.to_string();
            let m = refused(&s);
            assert!(m.contains("`name`") && m.contains("lowercase handle") && m.contains("task"), "{bad:?}: {m}");
        }
        let mut s = good();
        s.name = "My Flow".into();
        assert!(refused(&s).contains("the workflow") && refused(&s).contains("My Flow"));
        let mut s = good();
        s.phases[1].name = "Fix It".into();
        assert!(refused(&s).contains("phase 2"));
    }

    #[test]
    fn names_are_unique_across_the_workflow() {
        let mut s = good();
        s.phases[1].tasks[0].name = "auth".into();
        let m = refused(&s);
        assert!(m.contains("\"auth\"") && m.contains("used twice") && m.contains("phase 2"), "{m}");
        let mut s = good();
        s.phases[1].name = "survey".into();
        assert!(refused(&s).contains("phase name is used twice"));
    }

    #[test]
    fn goals_instructions_and_acceptance_must_have_substance() {
        type Break = fn(&mut TaskSpec);
        let cases: [(&str, Break); 6] = [
            ("goal", |t| t.goal = "do it".into()),
            ("goal", |t| t.goal = "   ".into()),
            ("task", |t| t.task = "Fix the bug in auth.".into()),
            ("task", |t| t.task = String::new()),
            ("acceptance", |t| t.acceptance = "ok".into()),
            ("acceptance", |t| t.acceptance = String::new()),
        ];
        for (field, break_it) in cases {
            let mut s = good();
            break_it(&mut s.phases[0].tasks[1]);
            let m = refused(&s);
            assert!(m.contains("phase 1") && m.contains("\"billing\"") && m.contains(&format!("`{field}`")), "{field}: {m}");
            assert!(m.contains("good") || m.contains("Good"), "the message must say what a good one looks like: {m}");
        }
        let mut s = good();
        s.goal = "short".into();
        let m = refused(&s);
        assert!(m.contains("the workflow") && m.contains("`goal`"), "{m}");
        let mut s = good();
        s.phases[0].goal = String::new();
        assert!(refused(&s).contains("phase 1") && refused(&s).contains("no goal"));
        let mut s = good();
        s.phases[0].tasks[0].task = "x".repeat(MAX_TASK_CHARS + 1);
        assert!(refused(&s).contains("longer than"));
    }

    #[test]
    fn copy_pasted_tasks_in_one_phase_are_refused() {
        let mut s = good();
        let mut twin = s.phases[0].tasks[0].clone();
        twin.name = "auth-two".into();
        // Same instruction with other case, spacing and punctuation: still the same work.
        twin.task = twin.task.to_uppercase().replace(' ', "   ").replace('.', "!");
        s.phases[0].tasks.push(twin);
        let m = refused(&s);
        assert!(m.contains("\"auth\"") && m.contains("\"auth-two\"") && m.contains("same instruction") && m.contains("phase 1"), "{m}");
        // The same instruction in different phases is fine (a retry or a verify step may repeat itself).
        let mut s = good();
        s.phases[1].tasks[0].task = s.phases[0].tasks[0].task.clone();
        s.validate().unwrap();
    }

    #[test]
    fn blank_optional_settings_are_refused() {
        let mut s = good();
        s.phases[0].tasks[0].model = Some("  ".into());
        assert!(refused(&s).contains("`model` is empty"));
    }

    #[test]
    fn a_worker_cannot_be_on_pragma() {
        let mut s = good();
        s.phases[0].tasks[1].effort = Some("Pragma".into());
        let m = refused(&s);
        assert!(m.contains("\"billing\"") && m.contains("`effort` cannot be pragma"), "{m}");
        s.phases[0].tasks[1].effort = Some("max".into());
        s.validate().unwrap();
    }

    #[test]
    fn what_a_workflow_waits_for_is_additive() {
        // A status as an older mlcd writes it, and one with a kind of a newer mlcd.
        let mut old = serde_json::to_value(WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &good(), 5)).unwrap();
        for new in ["waiting", "worker_model", "notes"] {
            assert!(old.get(new).is_none(), "{new} is left out when there is nothing to say");
        }
        old.as_object_mut().unwrap().remove("max_parallel");
        let st: WorkflowStatus = serde_json::from_value(old.clone()).unwrap();
        assert_eq!((st.waiting, st.max_parallel, st.notes.len()), (None, None, 0));
        old["waiting"] = serde_json::json!({"kind": "moon_phase", "text": "The moon.", "since_ms": 7});
        let st: WorkflowStatus = serde_json::from_value(old).unwrap();
        assert_eq!(st.waiting.as_ref().map(|w| (w.kind, w.text.as_str())), Some((WaitKind::Other, "The moon.")));
        assert_eq!(serde_json::to_value(WaitKind::Merge).unwrap(), "merge");
    }

    #[test]
    fn wire_shapes_round_trip_and_default() {
        // A minimal spec as a model or a file writes it: defaults fill the rest.
        let s: WorkflowSpec = serde_json::from_str(r#"{"name":"w","goal":"g","phases":[{"name":"p","goal":"g","tasks":[{"name":"t"}]}]}"#).unwrap();
        assert_eq!(s.on_failure, OnFailure::StopAll);
        assert!(s.phases[0].pass_results, "results are passed on by default");
        assert!(s.validate().is_err(), "an empty task is vague");
        let j = serde_json::to_value(good()).unwrap();
        assert_eq!(serde_json::from_value::<WorkflowSpec>(j.clone()).unwrap(), good());
        assert_eq!(j["on_failure"], "stop_all");
        let c: OnFailure = serde_json::from_str("\"continue\"").unwrap();
        assert_eq!(c, OnFailure::Continue);
    }

    #[test]
    fn status_starts_waiting_and_counts_progress() {
        let mut st = WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &good(), 5);
        assert_eq!((st.state, st.current_phase, st.progress()), (WorkflowState::Running, 0, (0, 3)));
        assert!(st.phases.iter().flat_map(|p| &p.tasks).all(|t| t.state == TaskState::Waiting));
        st.phases[0].tasks[0].state = TaskState::Done { summary: "ok".into() };
        st.phases[0].tasks[1].state = TaskState::Failed { error: "no".into() };
        assert_eq!(st.progress(), (2, 3));
        let back: WorkflowStatus = serde_json::from_value(serde_json::to_value(&st).unwrap()).unwrap();
        assert_eq!(back, st);
        assert_eq!(serde_json::to_value(&TaskState::Done { summary: "s".into() }).unwrap(), serde_json::json!({"kind": "done", "summary": "s"}));
    }
}
