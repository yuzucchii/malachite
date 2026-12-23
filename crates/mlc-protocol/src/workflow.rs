//! Workflows: phases (waves) of focused tasks (docs/specs/pragma-engine.md).
//!
//! A [`WorkflowSpec`] has ordered [`PhaseSpec`]s; a phase has several [`TaskSpec`]s; each task is ONE agent with ONE
//! clear goal. A task waits for every earlier phase unless [`TaskSpec::needs`] says otherwise. [`TaskSpec::each`] and
//! [`TaskSpec::each_from`] make one agent per entry of a list, [`TaskSpec::writes`] says which files are whose,
//! [`TaskSpec::check`] is a command that proves the work, and a [`ReviewSpec`] sends fresh agents to prove it wrong. A
//! phase without tasks is written by the orchestrator when the results before it are in.
//!
//! The owner's rule is that many *targeted* agents beat a few vague ones, so the contract enforces clarity:
//! [`WorkflowSpec::validate`] refuses work whose goals, instructions or acceptance are too thin to hand to an agent
//! that does not see anyone's conversation, and its messages say what a good one looks like (a model that is refused
//! reads the message and rewrites the spec). It names everything that is wrong at once ([`WorkflowSpec::problems`]).
//!
//! * This file: the plan, its checks, and what clients see of a running one ([`WorkflowStatus`]).
//! * [`graph`]: what a task waits for, what may start, what can never start any more, and changes of a running plan.
//! * [`review`]: findings, what an agent reports with `finish_task`, the ledger, the rounds of a review.
//! * [`faults`]: what went wrong with an agent, and what comes next.
//! * [`steer`]: what the orchestrator and the owner decide while it runs.
//! * [`show`]: which lines people see of it, and their words.
//!
//! All of it is shapes and pure functions. The executor is `mlc-daemon`'s `workflow.rs`; the agent tools and the words
//! agents read are `mlc-agent`'s `tools/workflow.rs` and `swarm.rs`.

pub mod faults;
pub mod fields;
pub mod graph;
pub mod review;
pub mod show;
pub mod steer;

use crate::Millis;
use crate::ids::{AgentId, CategoryId};
use faults::{TaskAsk, TaskTry};
use review::{FindingLine, RequirementLine, TaskReview};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use steer::WorkflowPause;

/// `wf_` and a ULID string, made by the daemon.
pub type WorkflowId = String;

/// Most phases (waves) in one workflow. (The engine's own reviews and repairs at the end are not counted.)
pub const MAX_PHASES: usize = 20;
/// Most agents a plan may ask for, every entry of `each` counted. What reviews and second tries add is bounded by
/// [`crate::pragma::PragmaSettings::max_agents`].
pub const MAX_TASKS: usize = 200;
/// Most tasks (agents) in one phase: as many as in the whole workflow.
pub const MAX_TASKS_PER_PHASE: usize = MAX_TASKS;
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
/// What every agent is told ([`WorkflowSpec::context`]).
pub const MAX_CONTEXT_CHARS: usize = 20_000;
/// The owner's demands ([`WorkflowSpec::requirements`]).
pub const MAX_REQUIREMENTS: usize = 40;
pub const MAX_REQUIREMENT_CHARS: usize = 1_000;
/// One entry of [`TaskSpec::each`], or one item an agent reports.
pub const MAX_ITEM_CHARS: usize = 2_000;
/// Files and folders of one task ([`TaskSpec::writes`]).
pub const MAX_WRITES: usize = 100;
pub const MAX_CHECK_CHARS: usize = 500;
/// Angles of a review: of each task of a phase, and of the whole result.
pub const MAX_TASK_ANGLES: usize = 3;
pub const MAX_ANGLES: usize = 8;
pub const MIN_ANGLE_CHARS: usize = 12;
pub const MAX_ANGLE_CHARS: usize = 2_000;
/// Looks of one review ([`ReviewSpec::rounds`]).
pub const DEFAULT_ROUNDS: u8 = 3;
pub const MAX_ROUNDS: u8 = 5;
/// Where an entry of `each` goes in a task's text.
pub const ITEM: &str = "{item}";
/// A worker that names no effort runs at this one.
pub const DEFAULT_EFFORT: &str = "high";
/// Longest summary or error of a task in a [`WorkflowStatus`]: the whole status goes to every client on every change,
/// and the agent's room has all of it.
pub const MAX_STATUS_TEXT: usize = 300;
/// Problems written out in one refusal.
const MAX_PROBLEMS: usize = 12;

fn yes() -> bool { true }
fn default_rounds() -> u8 { DEFAULT_ROUNDS }
fn is_false(b: &bool) -> bool { !b }
fn is_zero<T: Default + PartialEq>(n: &T) -> bool { *n == T::default() }

// ───────────────────────────────── the plan ───────────────────────────────────

/// What the agent of a task is, and what becomes of its work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRole {
    /// The task was written in the plan, or made from one with `each` / `each_from`. Its work is merged.
    #[default]
    Worker,
    /// Added by the engine: a fresh agent that tries to prove the work of the task `of` wrong. Its own copy is never
    /// merged.
    Checker,
    /// Added by the engine: a fresh agent that attacks the whole result at the end. Never merged either.
    Reviewer,
    /// Added by the engine: it repairs what a review found. Merged.
    Fixer,
    /// A role this build does not know.
    #[serde(other)]
    Other,
}

impl TaskRole {
    /// It looks and reports findings; nothing it changes is merged.
    pub fn looks(self) -> bool { matches!(self, TaskRole::Checker | TaskRole::Reviewer) }

    fn is_worker(&self) -> bool { *self == TaskRole::Worker }
}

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
    /// The worker's reasoning effort, a level of its model (one it lacks becomes the nearest). Default:
    /// [`DEFAULT_EFFORT`]. Never `"pragma"`: a worker does not start agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<crate::tuning::GuardrailPreset>,
    /// Names of tasks or phases that must have ended, with their work merged, before this one starts. `None`: every
    /// earlier phase. Empty: nothing, it starts at once. A task with `each` counts when all its agents have ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    /// One agent per entry; [`ITEM`] in `goal`, `task`, `acceptance`, `writes` and `check` becomes the entry. Empty after
    /// [`WorkflowSpec::expand`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub each: Vec<String>,
    /// One agent per item that this task (all its agents) reports. On an agent made that way: who reported its item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each_from: Option<String>,
    /// Files, or folders ending in `/`, that only this task changes. Empty: it changes nothing, its report is the result
    /// and its branch is not merged. `None`: not said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<Vec<String>>,
    /// One command mlcd runs in the agent's working copy after it reports. Exit code 0: the work holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,

    // ── set by `WorkflowSpec::expand` and the engine, never by a person or a model ──
    #[serde(default, skip_serializing_if = "TaskRole::is_worker")]
    pub role: TaskRole,
    /// The task with `each` / `each_from` it was made from, or the task it checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    /// Its entry of the list. Of a [`TaskRole::Checker`] or [`TaskRole::Reviewer`]: its angle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// From 1: which look at its task (check), which round of the last review (review, fix).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub round: u8,
}

impl TaskSpec {
    /// It only reports: nothing it changes is merged.
    pub fn reports_only(&self) -> bool { self.role.looks() || self.writes.as_ref().is_some_and(Vec::is_empty) }

    /// It stands for agents that do not exist yet: one per item of [`TaskSpec::each_from`].
    pub fn is_template(&self) -> bool { self.each_from.is_some() && self.item.is_none() }

    /// The agent for one entry of the list.
    fn for_item(&self, item: &str, name: String) -> TaskSpec {
        // `{{item}}` means the same: models write both.
        let plain = |s: &str| s.replace("{{item}}", ITEM);
        let has = |s: &str| s.contains(ITEM);
        let put = |s: &str| plain(s).replace(ITEM, item);
        let mut t = TaskSpec { name, goal: put(&self.goal), task: put(&self.task), acceptance: put(&self.acceptance), ..self.clone() };
        if !has(&self.task) {
            t.task.push_str(&format!("\n\nYour part: {item}"));
        }
        if !has(&self.goal) {
            t.goal.push_str(&format!(" ({})", clip(&one_line(item), 80)));
        }
        t.goal = clip(&t.goal, MAX_GOAL_CHARS);
        t.task = clip(&t.task, 2 * MAX_TASK_CHARS);
        // An entry that is no path says nothing about files.
        t.writes = self.writes.as_ref().map(|w| w.iter().map(|p| put(p)).collect::<Vec<_>>()).filter(|w| w.iter().all(|p| check_path(p).is_ok()));
        t.check = self.check.as_deref().filter(|c| !has(c) || is_plain_word(item)).map(put);
        t.each.clear();
        t.of = Some(self.name.clone());
        t.item = Some(item.to_string());
        t
    }
}

/// How fresh agents attack the work of a task before it is merged (on a phase), or the whole result at the end (on the
/// workflow).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSpec {
    /// Ways to attack it, one fresh agent per angle (on a phase: per angle and task). Empty: the default angles
    /// ([`review::TASK_ANGLE`], [`review::RESULT_ANGLES`]).
    #[serde(default)]
    pub angles: Vec<String>,
    /// Most looks. What one of them proves is fixed, then new agents look again; it ends sooner when nothing is left.
    /// 1: only look. 0: no review.
    #[serde(default = "default_rounds")]
    pub rounds: u8,
    /// Effort of the agents that look. Default: [`review::CHECK_EFFORT`] on a phase, [`review::REVIEW_EFFORT`] at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl Default for ReviewSpec {
    fn default() -> Self { Self { angles: Vec::new(), rounds: DEFAULT_ROUNDS, effort: None } }
}

/// A wave: tasks that run in parallel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSpec {
    #[serde(default)]
    pub name: String,
    /// What is true when the whole phase is done.
    #[serde(default)]
    pub goal: String,
    /// Empty (never in the first phase): the orchestrator writes them when every earlier phase has ended.
    #[serde(default)]
    pub tasks: Vec<TaskSpec>,
    /// The next phase's tasks are told what this phase produced (each task's summary). Default true.
    #[serde(default = "yes")]
    pub pass_results: bool,
    /// Fresh agents try to prove each task of this phase wrong before its work is merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewSpec>,
}

impl PhaseSpec {
    /// The engine added it (a review of the whole result, or the repairs after one).
    pub fn is_made(&self) -> bool { self.tasks.first().is_some_and(|t| matches!(t.role, TaskRole::Reviewer | TaskRole::Fixer)) }
}

impl Default for PhaseSpec {
    fn default() -> Self { Self { name: String::new(), goal: String::new(), tasks: Vec::new(), pass_results: true, review: None } }
}

/// What a task that failed for good (the engine's own second try included) does to the workflow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    /// The phase's other tasks are cancelled, later phases are skipped and the workflow fails.
    #[default]
    StopAll,
    /// Everything that does not need it goes on; the next phase is told which tasks failed.
    Continue,
    /// The orchestrator decides (again, take it as it is, go on without it) while the others go on. What `run_workflow`
    /// asks for.
    Ask,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSpec {
    /// Short handle, `[a-z0-9-]`, at most 32 characters.
    #[serde(default)]
    pub name: String,
    /// What is true when the whole workflow is done.
    #[serde(default)]
    pub goal: String,
    /// What the owner asked for, in the owner's words, one demand per entry (R1, R2, …). Every agent gets them, and the
    /// last review rules on each one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<String>,
    /// What every agent is told before its task: the facts that were found, the rules, the commands that work.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default)]
    pub phases: Vec<PhaseSpec>,
    #[serde(default)]
    pub on_failure: OnFailure,
    /// At most this many tasks run at once (default: all tasks of the phase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u8>,
    /// The review of the whole result after the last phase, when anything was merged. `None`: the default one;
    /// `rounds: 0`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewSpec>,
}

impl WorkflowSpec {
    /// Tasks in all phases, as written.
    pub fn task_count(&self) -> usize { self.phases.iter().map(|p| p.tasks.len()).sum() }

    /// Agents the plan asks for: every entry of `each` is one, a task with `each_from` counts once.
    pub fn agent_count(&self) -> usize { self.tasks().filter(|t| t.role.is_worker()).map(|t| t.each.len().max(1)).sum() }

    pub fn tasks(&self) -> impl Iterator<Item = &TaskSpec> { self.phases.iter().flat_map(|p| &p.tasks) }

    pub fn task(&self, name: &str) -> Option<&TaskSpec> { self.tasks().find(|t| t.name == name) }

    pub fn task_mut(&mut self, name: &str) -> Option<&mut TaskSpec> { self.phases.iter_mut().flat_map(|p| &mut p.tasks).find(|t| t.name == name) }

    /// The phase a task is in.
    pub fn phase_of(&self, task: &str) -> Option<usize> { self.phases.iter().position(|p| p.tasks.iter().any(|t| t.name == task)) }

    /// Another task starts one agent per item that `task` reports: its `finish_task` asks for the list.
    pub fn is_listed_from(&self, task: &TaskSpec) -> bool {
        self.tasks().filter(|t| t.is_template()).any(|t| t.each_from.as_deref().is_some_and(|x| x == task.name || Some(x) == task.of.as_deref()))
    }

    /// Every task with `each` becomes one task per entry (named after the entry, `of` the task it was). Doing it again
    /// changes nothing. Expects a plan that [`WorkflowSpec::validate`] accepts.
    pub fn expand(mut self) -> WorkflowSpec {
        // Templates keep their names: `needs` uses them.
        let mut taken: HashSet<String> = self.tasks().map(|t| t.name.clone()).collect();
        for p in &mut self.phases {
            let mut out = Vec::with_capacity(p.tasks.len());
            for t in std::mem::take(&mut p.tasks) {
                if t.each.is_empty() {
                    out.push(t);
                } else {
                    out.extend(for_items(&t, &t.each, &mut taken));
                }
            }
            p.tasks = out;
        }
        self
    }

    /// Refuse vague or unsafe work. The message names the phase and the task and says what a good one looks like; with
    /// several problems it lists them all, so that one more call is enough.
    pub fn validate(&self) -> Result<(), String> { say(self.problems()) }

    /// Everything that is wrong with the plan, in its order. Tasks the engine made are taken as they are.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Problems::default();
        self.check_frame(&mut out);
        let mut phase_names = HashSet::new();
        let mut task_names = HashSet::new();
        for (pi, phase) in self.phases.iter().enumerate() {
            let at = phase_at(pi, phase);
            out.take(check_handle(&at, "name", &phase.name));
            if !phase.name.is_empty() && !phase_names.insert(phase.name.as_str()) {
                out.add(format!("{at}: the phase name is used twice. Phase names must be unique, e.g. `survey`, `build`, `verify`."));
            }
            if phase.goal.trim().is_empty() {
                out.add(format!("{at}: the phase has no goal. Write one sentence: what is true when every task of this phase is done."));
            } else {
                out.take(check_text(&at, "goal", &phase.goal, 1, MAX_GOAL_CHARS, GOAL_HELP));
            }
            if phase.tasks.is_empty() && pi == 0 {
                out.add(format!("{at}: the first phase needs at least one task: one agent with one goal. Only a later phase may leave its tasks out; you write them when the results before it are in."));
            }
            if let Some(r) = &phase.review {
                check_review(&mut out, &at, r, MAX_TASK_ANGLES);
            }
            for task in &phase.tasks {
                let at = task_at(&at, task);
                out.take(check_handle(&at, "name", &task.name));
                if !task.name.is_empty() && !task_names.insert(task.name.as_str()) {
                    out.add(format!("{at}: the task name is used twice in this workflow (names are unique across all phases because each one becomes an agent's name). Name each task for what it does, e.g. `map-routes`, `write-tests`."));
                }
                if task.role.is_worker() {
                    check_task(&mut out, &at, task);
                }
            }
            check_twins(&mut out, &at, phase);
        }
        graph::check(self, &mut out);
        out.0
    }

    /// The workflow itself: name, goal, requirements, context, sizes.
    fn check_frame(&self, out: &mut Problems) {
        let at = "the workflow";
        out.take(check_handle(at, "name", &self.name));
        out.take(check_text(at, "goal", &self.goal, MIN_GOAL_CHARS, MAX_GOAL_CHARS, GOAL_HELP));
        if self.requirements.len() > MAX_REQUIREMENTS || self.requirements.iter().any(|r| r.trim().is_empty() || r.chars().count() > MAX_REQUIREMENT_CHARS) {
            out.add(format!("{at}: `requirements` is what the owner asked for, in the owner's words, one demand per entry: at most {MAX_REQUIREMENTS} entries, none empty, each at most {MAX_REQUIREMENT_CHARS} characters."));
        }
        if self.context.chars().count() > MAX_CONTEXT_CHARS {
            out.add(format!("{at}: `context` is longer than {MAX_CONTEXT_CHARS} characters, and every agent reads it. Keep what all of them need; commit long material as a file and name it."));
        }
        if let Some(r) = &self.review {
            check_review(out, at, r, MAX_ANGLES);
        }
        if self.phases.is_empty() {
            out.add("a workflow needs at least one phase, and its first phase at least one task. Split the work into waves: the first phase gathers or prepares (one agent per question or area), a later phase builds on what it found, a last one puts it together.".into());
        }
        let phases = self.phases.iter().filter(|p| !p.is_made()).count();
        if phases > MAX_PHASES {
            out.add(format!("a workflow has at most {MAX_PHASES} phases, this one has {phases}. Merge phases that do not depend on each other's results."));
        }
        if self.max_parallel == Some(0) {
            out.add("`max_parallel` is 0, so nothing could ever run: leave it out to run every task of a phase at once, or give 1 or more.".into());
        }
        let total = self.agent_count();
        if total > MAX_TASKS {
            out.add(format!("a workflow has at most {MAX_TASKS} tasks, this one has {total} (every entry of `each` is one). Give each agent a bigger, still single-purpose slice (one entry may name several files), or split the work into two workflows."));
        }
    }
}

/// The tasks of `template` for `items`, with names nobody in `taken` has (they are added to it).
fn for_items(template: &TaskSpec, items: &[String], taken: &mut HashSet<String>) -> Vec<TaskSpec> {
    let slugs: Vec<String> = items.iter().map(|i| item_slug(i, false)).collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for s in &slugs {
        *seen.entry(s).or_default() += 1;
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        // Two files with the same name in different folders: the folder says which.
        let slug = if seen[slugs[i].as_str()] > 1 { item_slug(item, true) } else { slugs[i].clone() };
        let slug = if slug.is_empty() { (i + 1).to_string() } else { slug };
        out.push(template.for_item(item, free_name(&template.name, Some(&slug), taken)));
    }
    out
}

/// `base`, or `base-slug`, at most [`MAX_NAME_CHARS`] characters; with a number behind it when that is taken.
pub(crate) fn free_name(base: &str, slug: Option<&str>, taken: &mut HashSet<String>) -> String {
    let base = slug_of(base, MAX_NAME_CHARS);
    let base = if base.is_empty() { "task".to_string() } else { base };
    // The tail tells them apart, so the front gives way.
    let with = |tail: &str| {
        let front: String = base.chars().take(MAX_NAME_CHARS - 1 - tail.len()).collect();
        format!("{}-{tail}", front.trim_end_matches('-'))
    };
    let slug = slug.map(|s| slug_of(s, MAX_NAME_CHARS - 10));
    let first = slug.as_deref().map_or_else(|| base.clone(), with);
    if taken.insert(first.clone()) {
        return first;
    }
    let mut n = 2u32;
    loop {
        let next = with(&match &slug {
            Some(s) => format!("{}-{n}", slug_of(s, 16)),
            None => n.to_string(),
        });
        if taken.insert(next.clone()) {
            return next;
        }
        n += 1;
    }
}

/// What an entry is called: a path is its file's name (`folder`: with the folder before it), other text its first words.
fn item_slug(item: &str, folder: bool) -> String {
    let first = item.split_whitespace().next().unwrap_or_default().trim_end_matches([',', ';', ':']);
    let is_path = first.contains('/') || (first.contains('.') && !first.ends_with('.'));
    if !is_path {
        return slug_of(item, 20);
    }
    let parts: Vec<&str> = first.trim_end_matches('/').split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    let Some((file, dirs)) = parts.split_last() else { return String::new() };
    let stem = match file.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => file,
    };
    match dirs.last().filter(|_| folder) {
        Some(d) => slug_of(&format!("{d}-{stem}"), 22),
        None => slug_of(stem, 20),
    }
}

/// Lowercase letters, digits and single dashes, at most `max` characters, cut at a dash where one is near.
pub(crate) fn slug_of(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() > max * 2 {
            break;
        }
    }
    if out.len() > max {
        let whole_word = out[max..].starts_with('-');
        out = match out[..max].rfind('-') {
            Some(i) if !whole_word && i >= max / 2 => out[..i].to_string(),
            _ => out[..max].to_string(),
        };
    }
    out.trim_matches('-').to_string()
}

// ───────────────────────────────── the checks ─────────────────────────────────

/// What is wrong, in order.
#[derive(Default)]
pub(crate) struct Problems(Vec<String>);

impl Problems {
    pub(crate) fn add(&mut self, p: String) { self.0.push(p); }

    fn take(&mut self, r: Result<(), String>) {
        if let Err(p) = r {
            self.add(p);
        }
    }
}

/// One problem as it is, several as a list.
pub(crate) fn say(mut all: Vec<String>) -> Result<(), String> {
    let n = all.len();
    if n <= 1 {
        return all.pop().map_or(Ok(()), Err);
    }
    all.truncate(MAX_PROBLEMS);
    let rest = if n > MAX_PROBLEMS { format!("\n- and {} more", n - MAX_PROBLEMS) } else { String::new() };
    Err(format!("{n} things to fix, then call again with the whole plan:\n- {}{rest}", all.join("\n- ")))
}

pub(crate) fn phase_at(i: usize, p: &PhaseSpec) -> String { format!("phase {} (\"{}\")", i + 1, shown(&p.name)) }

pub(crate) fn task_at(phase_at: &str, t: &TaskSpec) -> String { format!("{phase_at}, task \"{}\"", shown(&t.name)) }

const GOAL_HELP: &str = "A good goal is one sentence naming what is true when the work is done, e.g. \"The login endpoint rejects wrong passwords and has tests for it.\"";
const TASK_HELP: &str = "A good task is a complete instruction the agent can follow without asking anyone: what to do, where (files, modules), what to use and what not to touch, e.g. \"In crates/auth/src/login.rs make verify() return an error for an empty password, add a unit test next to it for that case, and do not change the public signature.\"";
const ACCEPTANCE_HELP: &str = "Good acceptance says how to tell it is done, e.g. \"cargo test -p auth passes and login.rs has the new test.\"";

fn check_task(out: &mut Problems, at: &str, task: &TaskSpec) {
    out.take(check_text(at, "goal", &task.goal, MIN_GOAL_CHARS, MAX_GOAL_CHARS, GOAL_HELP));
    // An agent of a list has its entry in the texts.
    let (max_task, max_acceptance) = if task.item.is_some() { (2 * MAX_TASK_CHARS, 2 * MAX_TASK_CHARS) } else { (MAX_TASK_CHARS, MAX_ACCEPTANCE_CHARS) };
    out.take(check_text(at, "task", &task.task, MIN_TASK_CHARS, max_task, TASK_HELP));
    out.take(check_text(at, "acceptance", &task.acceptance, MIN_ACCEPTANCE_CHARS, max_acceptance, ACCEPTANCE_HELP));
    if crate::pragma::is_pragma(task.effort.as_deref()) {
        out.add(format!("{at}: `effort` cannot be pragma: a worker does not start agents of its own. Use low, medium, high, xhigh or max."));
    }
    for (field, value) in [("model", &task.model), ("effort", &task.effort), ("check", &task.check)] {
        if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
            out.add(format!("{at}: `{field}` is empty: leave it out to use the default."));
        }
    }
    if task.is_template() && !task.each.is_empty() {
        out.add(format!("{at}: give `each` or `each_from`, not both: the list is either known now, or reported by another task."));
    }
    if let Some(i) = task.each.iter().find(|i| i.trim().is_empty() || i.chars().count() > MAX_ITEM_CHARS) {
        out.add(format!("{at}: an entry of `each` is empty or longer than {MAX_ITEM_CHARS} characters (\"{}\"). An entry names one part of the work: a file, a few files, a question.", clip(&one_line(i), 60)));
    }
    let mut seen = HashSet::new();
    if let Some(i) = task.each.iter().find(|i| !seen.insert(normalize(i))) {
        out.add(format!("{at}: `each` has the entry \"{}\" twice. Every agent needs a part of its own.", clip(&one_line(i), 60)));
    }
    check_writes(out, at, task);
    if let Some(c) = &task.check {
        if c.chars().count() > MAX_CHECK_CHARS || c.trim().contains('\n') {
            out.add(format!("{at}: `check` is one command on one line, at most {MAX_CHECK_CHARS} characters, that exits 0 only when the work is right, e.g. `cargo test -p auth login`. Put a longer one in a script and name it."));
        }
        if c.contains(ITEM)
            && let Some(i) = task.each.iter().find(|i| !is_plain_word(i))
        {
            out.add(format!("{at}: `check` uses `{ITEM}`, but the entry \"{}\" is not one plain word for a shell. Leave `{ITEM}` out of `check`, or make the entries names or paths.", clip(&one_line(i), 60)));
        }
    }
}

fn check_writes(out: &mut Problems, at: &str, task: &TaskSpec) {
    let Some(writes) = &task.writes else { return };
    if writes.len() > MAX_WRITES {
        out.add(format!("{at}: `writes` has {} entries, at most {MAX_WRITES}: name folders (`src/api/`) instead of every file.", writes.len()));
    }
    // An entry with the placeholder is a path once the item is in it.
    for p in writes.iter().filter(|p| !p.contains(ITEM)) {
        if let Err(why) = check_path(p) {
            out.add(format!("{at}: `writes` has \"{}\", {why}. Write paths from the project root: a file (`src/api.rs`), or a folder with a slash at the end (`src/api/`).", clip(&one_line(p), 80)));
        }
    }
    if (task.each.len() > 1 || task.is_template()) && !writes.is_empty() && !writes.iter().any(|w| w.contains(ITEM)) {
        out.add(format!("{at}: every agent of this task may change the same `writes` ({}). Put `{ITEM}` in it so that each has its own, or leave `writes` out when an entry is not a path.", clip(&writes.join(", "), 80)));
    }
}

fn check_review(out: &mut Problems, at: &str, r: &ReviewSpec, max_angles: usize) {
    if r.rounds > MAX_ROUNDS {
        out.add(format!("{at}: `review.rounds` is at most {MAX_ROUNDS}. It ends sooner when a look finds nothing; work that does not hold after that needs another plan."));
    }
    if r.angles.len() > max_angles {
        let each = if max_angles == MAX_TASK_ANGLES { " Each one is another agent for every task of the phase." } else { "" };
        out.add(format!("{at}: `review.angles` has {} entries, at most {max_angles}.{each}", r.angles.len()));
    }
    if let Some(a) = r.angles.iter().find(|a| !(MIN_ANGLE_CHARS..=MAX_ANGLE_CHARS).contains(&a.trim().chars().count())) {
        out.add(format!("{at}: the angle \"{}\" of `review` is too thin or too long ({MIN_ANGLE_CHARS} to {MAX_ANGLE_CHARS} characters). Say how to attack the work, e.g. \"Send malformed, empty and oversized requests to every new route.\"", clip(&one_line(a), 60)));
    }
    if crate::pragma::is_pragma(r.effort.as_deref()) || r.effort.as_deref().is_some_and(|e| e.trim().is_empty()) {
        out.add(format!("{at}: `review.effort` is a level such as high, xhigh or max. Leave it out to use the default."));
    }
}

/// Tasks of one phase run side by side: two with the same instruction would do the same work twice.
fn check_twins(out: &mut Problems, at: &str, phase: &PhaseSpec) {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for t in phase.tasks.iter().filter(|t| t.role.is_worker()) {
        let key = normalize(&t.task);
        match seen.get(&key) {
            _ if key.is_empty() => {}
            Some(first) => out.add(format!(
                "{at}: tasks \"{first}\" and \"{}\" have the same instruction. Parallel agents each need their own slice of the work (a different area, file set, question or angle): say exactly what is different for each, write one task with `each`, or merge them into one task.",
                shown(&t.name)
            )),
            None => {
                seen.insert(key, &t.name);
            }
        }
    }
}

/// A path of `writes`: relative, inside the project, no wildcard.
fn check_path(p: &str) -> Result<(), &'static str> {
    let p = p.trim();
    if p.is_empty() {
        Err("which is empty")
    } else if p.starts_with('/') || p.starts_with('~') || p.contains('\\') {
        Err("which is not a path inside the project")
    } else if p.split('/').any(|c| c == "..") {
        Err("which leaves the project")
    } else if graph::folded(p).contains(['*', '?', '[', '\n']) {
        Err("which has a wildcard")
    } else if p.chars().count() > 400 {
        Err("which is too long for a path")
    } else {
        Ok(())
    }
}

/// A shell takes it as one word without quotes, and as itself.
fn is_plain_word(s: &str) -> bool { !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || "_./:@%+=,-".contains(c)) }

/// Lowercase text with every run of whitespace and punctuation collapsed, so copy-pasted tasks compare equal even
/// when someone changed the spacing, the case or the trailing full stop.
pub(crate) fn normalize(s: &str) -> String {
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
fn shown(s: &str) -> String { s.chars().filter(|c| !c.is_control()).take(40).collect() }

pub(crate) fn one_line(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }

/// At most `max` characters without the space around them, with `…` when it was cut.
pub fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    out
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
    /// Until its work is on the orchestrator's branch; [`TaskStatus::step`] says how far it is.
    Running,
    /// Done, proved as far as the plan asks for it, and merged (or there was nothing to merge). `summary` is the start
    /// of the agent's `finish_task` summary.
    Done { summary: String },
    /// Given up. With [`TaskStatus::ask`] somebody still decides what becomes of it.
    Failed { error: String },
    /// Never started, because what it needs did not get done. With [`TaskStatus::waived`]: the workflow does without it.
    Skipped,
    /// Stopped while waiting or running because the workflow was cancelled or a sibling failed.
    Cancelled,
}

impl TaskState {
    /// Nothing more will happen to this task by itself.
    pub fn is_finished(&self) -> bool { !matches!(self, TaskState::Waiting | TaskState::Running) }
}

/// How far a running task is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStep {
    /// Its agent works on it.
    #[default]
    Work,
    /// Its agent reported; mlcd looks at what it changed and runs [`TaskSpec::check`].
    Check,
    /// Fresh agents try to prove it wrong.
    Review,
    /// Its work is merged into the orchestrator's branch, or its agent combines it with what was merged before.
    Merge,
    #[serde(other)]
    Other,
}

impl TaskStep {
    fn is_work(&self) -> bool { *self == TaskStep::Work }
}

/// What mlcd saw when it ran [`TaskSpec::check`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheck {
    pub passed: bool,
    /// The end of its output, a few lines; empty when it passed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tail: String,
    pub ms: Millis,
}

/// What a task's branch changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskChange {
    pub files: u32,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
    /// Changed files that [`TaskSpec::writes`] does not name, at most 10.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outside: Vec<String>,
    /// Files it wrote that no commit records, because the project's ignore files leave them out, at most 10: nobody else
    /// gets them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unrecorded: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The effort the worker runs at, as asked (`None`: [`DEFAULT_EFFORT`]). Additive, like all below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "TaskRole::is_worker")]
    pub role: TaskRole,
    /// The task with `each` it was made from, or the task it checks ([`TaskRole::Checker`]): shown below that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    /// Its entry of the list, or its angle: at most 200 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "TaskStep::is_work")]
    pub step: TaskStep,
    /// It runs, and its agent has something to repair or to combine, but not yet a place among those that work at once.
    #[serde(default, skip_serializing_if = "is_false")]
    pub queued: bool,
    /// What it does or waits for right now, in words for people: "waits for `types`", "look 2 of 3", "2nd agent".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The agents that were tried and replaced, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<TaskTry>,
    /// The last run of its check. `None` on a finished task: nothing was run ("not checked").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<TaskCheck>,
    /// How its review stands, when its phase has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<TaskReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<TaskChange>,
    /// It failed and somebody has to decide what becomes of it. What needs it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<TaskAsk>,
    /// Decided: the workflow does without it, and what needs it starts anyway.
    #[serde(default, skip_serializing_if = "is_false")]
    pub waived: bool,
    /// Its agent says that the plan of the others has to change; the orchestrator has not answered yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replan: Option<String>,
    /// Tokens of all its agents.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tokens: u64,
}

impl TaskStatus {
    /// The status of a task that has not started.
    pub fn of_spec(t: &TaskSpec) -> Self {
        Self {
            name: t.name.clone(),
            goal: t.goal.clone(),
            effort: t.effort.clone(),
            role: t.role,
            of: t.of.clone(),
            item: t.item.as_deref().map(|i| clip(&one_line(i), 200)),
            ..Self::default()
        }
    }

    /// It has ended, and nobody has to decide anything about it.
    pub fn is_settled(&self) -> bool { self.state.is_finished() && self.ask.is_none() }

    pub fn is_done(&self) -> bool { matches!(self.state, TaskState::Done { .. }) }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseState {
    #[default]
    Waiting,
    /// A task of it has started and not all have ended. Several phases can run at once ([`TaskSpec::needs`]).
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseStatus {
    pub name: String,
    pub goal: String,
    #[serde(default)]
    pub state: PhaseState,
    /// Empty: the orchestrator has not written them yet.
    #[serde(default)]
    pub tasks: Vec<TaskStatus>,
}

impl PhaseStatus {
    pub fn of_spec(p: &PhaseSpec) -> Self {
        Self { name: p.name.clone(), goal: p.goal.clone(), state: PhaseState::Waiting, tasks: p.tasks.iter().map(TaskStatus::of_spec).collect() }
    }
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
    /// No room for another agent now (memory, disk, the limits), or mlcd restarts for an update.
    Room,
    /// The orchestrator has to decide about a task, or to write the tasks of the next phase (`steer_workflow`).
    Plan,
    /// A provider does not answer: it is tried again by itself.
    Provider,
    /// It is paused ([`WorkflowStatus::paused`]).
    Paused,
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
    /// The pending merge it is about (`Request::Conflicts`): its agent settles it, or the owner ([`WaitKind::Owner`]) when
    /// the agent left it undecided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    /// The worker it is about, if one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    pub since_ms: Millis,
}

/// What a workflow has used, all its agents together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSpend {
    /// Agents started so far, replaced ones and the engine's own included.
    #[serde(default)]
    pub agents: u32,
    #[serde(default)]
    pub tokens: u64,
    /// Money the owner pays (never a subscription's list price), in micro-dollars.
    #[serde(default)]
    pub micro_usd: u64,
    /// Part of it is catalog price × tokens.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Index into `phases` of the first phase that has not ended (the last one once finished).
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
    /// Fewer agents run than allowed, and why, for people: "18 of 40 at once: this Mac has no memory for more."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<WorkflowPause>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub spend: WorkflowSpend,
    /// It pauses when [`WorkflowSpend::micro_usd`] reaches this. `None`: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micro_usd: Option<u64>,
    /// What reviews found, without the evidence (the rooms and the report have it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<FindingLine>,
    /// The owner's demands, and whether each was shown to be met.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<RequirementLine>,
}

impl WorkflowStatus {
    /// The status of a workflow that has just been accepted: running, the first phase current, nothing started.
    pub fn from_spec(id: WorkflowId, category: CategoryId, owner: Option<AgentId>, spec: &WorkflowSpec, now: Millis) -> Self {
        Self {
            id,
            name: spec.name.clone(),
            goal: spec.goal.clone(),
            category,
            owner,
            phases: spec.phases.iter().map(PhaseStatus::of_spec).collect(),
            created_ms: now,
            max_parallel: spec.max_parallel,
            ..Self::default()
        }
    }

    pub fn tasks(&self) -> impl Iterator<Item = &TaskStatus> { self.phases.iter().flat_map(|p| &p.tasks) }

    pub fn task(&self, name: &str) -> Option<&TaskStatus> { self.tasks().find(|t| t.name == name) }

    pub fn task_mut(&mut self, name: &str) -> Option<&mut TaskStatus> { self.phases.iter_mut().flat_map(|p| &mut p.tasks).find(|t| t.name == name) }

    /// `(tasks that are done, all tasks)`: the tasks of the plan, not what the engine adds to check them. What failed, was
    /// skipped or was stopped has ended, and is not done.
    pub fn progress(&self) -> (usize, usize) {
        let all = || self.tasks().filter(|t| t.role.is_worker());
        (all().filter(|t| t.is_done()).count(), all().count())
    }
}

#[cfg(test)]
mod tests;
