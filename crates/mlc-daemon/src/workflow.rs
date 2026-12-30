//! Workflows: phases (waves) of focused tasks, server side (`mlc_protocol::workflow`, docs/specs/pragma.md §4).
//!
//! An agent on Pragma (the orchestrator) starts one with `run_workflow`. Each task gets a worker: a normal spawned
//! child (`crate::spawn::spawn_worker`) with a branch made from the orchestrator's branch, that may not start agents.
//! A task is done when its agent has reported, its check has passed, its review holds and its branch is merged into the
//! orchestrator's; what needs it starts from there. One report wakes the orchestrator at the end.
//! The rules (what waits for what, who looks, what a failure does) are pure functions in `mlc_protocol::workflow`; the
//! engine carries them out. docs/specs/pragma-engine.md is the design.
//!
//! * This file: the entry points, the checks of a start and of a change ([`steer`]), the registry of running workflows and
//!   their record.
//! * [`run`]: the loop of one workflow (look, act, wait for an event); starting, the end, the report's delivery.
//! * [`hands`]: the agents that work, watched. [`judge`]: what they report. [`changes`]: what their branches changed.
//! * [`reviews`]: fresh agents that look. [`land`]: a worker's branch into the orchestrator's branch.
//! * [`ask`]: questions to the orchestrator. [`room`]: how many run. [`pause`]: standing still.
//! * What agents and the owner read is written by `mlc_agent::swarm` ([`Record::words`]).
//!
//! **The record** is the setting `workflow.<id>` ([`Record`]). It is written before every action that must not happen
//! twice (a worker is recorded before it gets its task, the report before it is posted), so a restarted mlcd goes on
//! where the last one stopped ([`start`]) and never runs a finished task again. A changed status is announced with
//! `Event::WorkflowChanged`, at most every [`TELL`]. The plan lives (lists, checkers, reviews, repairs and what the
//! orchestrator changes are added to it) and can be large: it has a key of its own, `workflow_spec.<id>`, and is written
//! again only when it changed, before the record.
//!
//! Locks: [`Live::rec`] is held for a change and its write, never across an await.

mod ask;
mod changes;
mod hands;
mod judge;
mod land;
mod pause;
pub(crate) mod reviews;
pub(crate) mod room;
mod run;

pub(crate) use ask::waited_for;

use crate::core::{Core, RpcResult, blocking, vcs_err};
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_agent::swarm::View;
use mlc_protocol::pragma::PragmaSettings;
use mlc_protocol::tuning::settings;
use mlc_protocol::workflow::steer::Act;
use mlc_protocol::workflow::{ITEM, graph, review};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// The settings key of a record is this and the workflow's id.
const PREFIX: &str = "workflow.";
/// The settings key of a workflow's plan is this and its id.
const SPEC_PREFIX: &str = "workflow_spec.";
/// `Record::cancelled_why` when a person stopped it.
const BY_THE_OWNER: &str = "by the owner";
/// How long a stop waits for the loops to finish the step they are in.
const STOP_WAIT: Duration = Duration::from_secs(3);
/// Finished records kept per project.
const KEEP: usize = 50;
/// A task that names no effort runs at this one.
const DEFAULT_EFFORT: &str = "high";
/// Clients are told of a changed status at most this often.
const TELL: Duration = Duration::from_millis(250);
/// How the note of a task begins whose agent has work again and no place yet.
const PLACE: &str = "waits for a place, then ";
/// Longest task summary kept in the record (the worker's room has all of it).
const SUMMARY_CHARS: usize = 2_000;

// ───────────────────────────────── the record ─────────────────────────────────

/// What is stored of a workflow. (`land.rs` reads `status` of the stored JSON.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    v: u32,
    status: WorkflowStatus,
    /// Kept under a key of its own ([`spec_key`]).
    #[serde(skip)]
    spec: Arc<WorkflowSpec>,
    /// The orchestrator.
    owner: AgentId,
    /// Its room: the report belongs there also when the agent is gone.
    #[serde(default)]
    room: Option<Room>,
    /// The model of every worker.
    provider: ProviderId,
    model: String,
    /// It is being stopped: nothing more is started or merged.
    #[serde(default)]
    cancelling: bool,
    /// Why it was stopped, for the report ("by the owner").
    #[serde(default)]
    cancelled_why: Option<String>,
    /// The worker of each task that was started, by the task's name.
    #[serde(default)]
    runs: BTreeMap<String, Run>,
    /// The merge of a worker's branch that waits for a decision.
    #[serde(default)]
    merge: Option<Merging>,
    /// Merges that still wait although the workflow has ended or given them up. They keep the next one from starting.
    #[serde(default)]
    left_merges: Vec<LeftMerge>,
    /// Tasks whose worker was asked for more and had not ended that (or not merged it) when the workflow ended.
    #[serde(default)]
    late: Vec<String>,
    /// A note of the first engine that said why fewer workers run than may (`WorkflowStatus::pace` now).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    room_note: Option<String>,
    /// The report's message: chosen before it is posted.
    #[serde(default)]
    report_message: Option<MessageId>,
    /// A turn of the orchestrator took the report and has ended (or nobody is left to read it).
    #[serde(default)]
    reported: bool,
    /// What reviews found, and the owner's requirements.
    #[serde(default)]
    ledger: Ledger,
    /// The orchestrator's head at the start: the diff of the last review begins there.
    #[serde(default)]
    base: Option<ChangesetId>,
    /// Agents that were replaced, with the task they had.
    #[serde(default)]
    past: Vec<(String, Run)>,
    /// Task → the branch its next agent goes on from (none: the orchestrator's).
    #[serde(default)]
    from: BTreeMap<String, String>,
    /// The question that was sent to the orchestrator.
    #[serde(default)]
    asked: Option<Asked>,
    /// When the orchestrator was last told what was done.
    #[serde(default)]
    told_ms: Millis,
    /// The provider does not answer.
    #[serde(default)]
    outage: Option<Outage>,
    /// The owner said how many agents of it run at once.
    #[serde(default)]
    at_once: Option<u8>,
}

/// A question to the orchestrator (`ask.rs`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    /// Chosen before it is posted.
    message: Option<MessageId>,
    delivered: bool,
    nudges: u8,
    since_ms: Millis,
    /// What it asked: tasks to decide, the phase to write, tasks whose agents want another plan.
    tasks: Vec<String>,
    plan: Option<String>,
    replan: Vec<String>,
}

/// A provider that does not answer (`room.rs`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Outage {
    error: String,
    since_ms: Millis,
    tries: u32,
    next_ms: Millis,
    /// The task whose agent tries it.
    probe: Option<String>,
}

/// A worker that combines its work with what others merged first, on its own branch (`land.rs`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Combining {
    /// The pending merge into its branch.
    merge: String,
    rounds: u8,
    nudges: u8,
    since_ms: Millis,
}

/// A merge the workflow no longer waits for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LeftMerge {
    task: String,
    id: String,
}

/// The worker of one task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Run {
    agent: AgentId,
    name: String,
    branch: String,
    /// The task message, chosen before it is posted.
    message: MessageId,
    /// The task message was handed to the worker.
    #[serde(default)]
    delivered: bool,
    /// Times it was told to go on after it stopped without a report.
    #[serde(default)]
    nudges: u8,
    /// Times it was brought back after an error.
    #[serde(default)]
    retries: u8,
    /// The orchestrator's newest state is just being merged into its branch: what both make together was not checked.
    #[serde(default)]
    bringing: bool,
    /// Its branch is in the orchestrator's branch.
    #[serde(default)]
    merged: bool,
    /// The head of its branch that was merged. The branch goes on when the worker is asked for more.
    #[serde(default)]
    merged_head: Option<ChangesetId>,
    /// Files it wrote that no commit records, because the project ignores them.
    #[serde(default)]
    unrecorded: Vec<String>,
    /// When it was stopped in the middle of its work, as long as it waits for a place since then ([`Record::stand`]).
    #[serde(default)]
    stood_ms: Option<Millis>,
    /// Its task ended and it was turned off (or is gone).
    #[serde(default)]
    released: bool,
    /// Since when it waits for the owner or for room.
    #[serde(default)]
    waits_since: Option<Millis>,
    /// Where its branch began.
    #[serde(default)]
    base: Option<ChangesetId>,
    /// Its branch goes on from the work of the agent before it.
    #[serde(default)]
    takes_over: bool,
    /// The engine's last message to it: only a finish after that one counts.
    #[serde(default)]
    after: Option<MessageId>,
    /// Given to `finish_task` in the turn that still runs.
    #[serde(default)]
    filed: Option<TaskReport>,
    /// Its last finished report, whole.
    #[serde(default)]
    report: Option<TaskReport>,
    /// Times it was sent back by the judge.
    #[serde(default)]
    fixes: u8,
    /// The head of its branch at the last "go on": it got further when that moved.
    #[serde(default)]
    head: Option<ChangesetId>,
    #[serde(default)]
    combining: Option<Combining>,
    /// What the engine did to help it on.
    #[serde(default)]
    helped: hands::Helped,
}

impl Run {
    /// `info` was just made for a task and has not been told about it.
    fn new(info: &AgentInfo) -> Self {
        Self {
            agent: info.id,
            name: info.spec.name.clone(),
            branch: info.branch.clone(),
            message: MessageId::new(),
            delivered: false,
            nudges: 0,
            retries: 0,
            bringing: false,
            merged: false,
            merged_head: None,
            unrecorded: Vec::new(),
            stood_ms: None,
            released: false,
            waits_since: None,
            base: None,
            takes_over: false,
            after: None,
            filed: None,
            report: None,
            fixes: 0,
            head: None,
            combining: None,
            helped: hands::Helped::default(),
        }
    }

    /// It is told `words` next: the message is chosen here, in the write that says why, and posted after it
    /// ([`hands::post`]). Only a finish after that message counts from now on.
    fn owe(&mut self, words: impl Into<String>) {
        (self.after, self.filed) = (Some(MessageId::new()), None);
        self.helped.owe(words.into());
    }
}

/// A merge that waits for decisions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Merging {
    task: String,
    id: String,
    /// Times the orchestrator was reminded of it.
    #[serde(default)]
    nudges: u8,
    /// It was told that every file is decided: said once more than the other reminders, when it became true.
    #[serde(default)]
    told_decided: bool,
    since_ms: Millis,
    /// The head of the worker's branch it brings.
    #[serde(default)]
    head: Option<ChangesetId>,
    /// The worker's task is merged already: this is what it did after it.
    #[serde(default)]
    again: bool,
}

impl Record {
    fn task_spec(&self, name: &str) -> Option<&TaskSpec> { self.spec.phases.iter().flat_map(|p| &p.tasks).find(|t| t.name == name) }

    fn task(&self, name: &str) -> Option<&TaskStatus> { self.status.phases.iter().flat_map(|p| &p.tasks).find(|t| t.name == name) }

    fn task_mut(&mut self, name: &str) -> Option<&mut TaskStatus> { self.status.phases.iter_mut().flat_map(|p| &mut p.tasks).find(|t| t.name == name) }

    /// The list the agent of `task` reported.
    fn list_of(&self, task: &str) -> Option<&Vec<String>> { self.runs.get(task)?.report.as_ref()?.items.as_ref() }

    /// A task of this plan that starts its agents from the list of one that is done and gave none: it, and that one.
    fn missing_list(&self) -> Option<(String, String)> {
        self.spec.tasks().filter(|t| t.is_template()).find_map(|t| {
            let sources = graph::sources(&self.spec, &self.status, &t.name);
            let gave = |s: &String| self.list_of(s).is_some();
            Some((t.name.clone(), sources.iter().find(|_| !sources.iter().any(gave))?.clone()))
        })
    }

    /// What the engine says, made from the record as it is now. `orchestrator`: its name.
    fn words<T>(&self, orchestrator: &str, f: impl FnOnce(&View) -> T) -> T {
        let agent = |t: &str| self.runs.get(t).map(|x| x.name.clone());
        let report = |t: &str| self.runs.get(t).and_then(|x| x.report.as_ref()).map(|x| x.summary.clone());
        f(&View { orchestrator, spec: &self.spec, status: &self.status, ledger: &self.ledger, agent: &agent, report: &report })
    }

    /// Change the living plan and the status that follows it.
    fn replan<T>(&mut self, f: impl FnOnce(&mut WorkflowSpec, &mut WorkflowStatus) -> T) -> T {
        let mut spec = (*self.spec).clone();
        let out = f(&mut spec, &mut self.status);
        if *self.spec != spec {
            self.spec = Arc::new(spec);
        }
        out
    }

    /// Agents that may still be added: started ones and those the plan waits for have their place already.
    fn places_left(&self, set: &PragmaSettings) -> usize {
        let waiting = self.status.tasks().filter(|t| t.state == TaskState::Waiting).count();
        usize::from(set.max_agents).saturating_sub(self.status.spend.agents as usize + waiting)
    }

    /// The plan says what becomes of `task` (`Steer::apply`): the same for its agent. One that is replaced or no longer needed
    /// is turned off by the next look, and what it had written is saved on its branch. Answers the merge of its work that
    /// waited for a decision: nobody wants that any more.
    fn decided(&mut self, task: &str, act: Act) -> Option<Merging> {
        if act == Act::Accept {
            return None;
        }
        // Nor does anybody answer who looked at it: that has ended too (`Steer::apply`).
        let ended: Vec<String> = self.status.tasks().filter(|t| t.name == task || (t.role == TaskRole::Checker && t.of.as_deref() == Some(task) && t.state.is_finished())).map(|t| t.name.clone()).collect();
        for t in &ended {
            self.ledger.release(t);
        }
        if act == Act::Retry {
            if let Some(t) = self.spec.task(task) {
                self.ledger.replaced(t);
            }
            // The next one starts from the orchestrator's branch as it is then.
            self.from.remove(task);
            if let Some(x) = self.runs.remove(task) {
                self.past.push((task.to_string(), x));
            }
        }
        self.ledger.show(&mut self.status);
        self.merge.take_if(|m| m.task == task)
    }

    /// Its agent has a place among those that work at once: it works, or combines its work with what was merged before it.
    /// One that waits for its check, its review, its merge, or for a place to repair takes none.
    fn works(&self, t: &TaskStatus) -> bool {
        t.state == TaskState::Running
            && !t.queued
            && match t.step {
                TaskStep::Work | TaskStep::Other => true,
                TaskStep::Merge => self.runs.get(&t.name).is_some_and(|x| x.combining.is_some()),
                _ => false,
            }
    }

    /// What its agent hands to `finish_task` now is the report of its task: it works, or it waits for a place and was in the
    /// middle of its work (a message of the owner may have it end that). One that is told something first, when it has a
    /// place, reports after that.
    fn may_report(&self, t: &TaskStatus) -> bool { self.works(t) || (t.state == TaskState::Running && t.queued && !self.runs.get(&t.name).is_some_and(|x| x.helped.is_owed())) }

    fn working(&self) -> usize { self.status.tasks().filter(|t| self.works(t)).count() }

    /// How many may work at once: the owner's number for this workflow, else that of the plan, which is never above the
    /// setting (`most`).
    fn at_once(&self, most: u8) -> usize { self.at_once.unwrap_or_else(|| self.spec.max_parallel.map_or(most, |n| n.min(most))).max(1).into() }

    /// Work goes back to the agent of `task`: it is told `words` when there is a place for it ([`run`] gives them out), like
    /// one that starts. `note`: what it does then.
    fn send_back(&mut self, task: &str, words: String, note: &str) {
        if let Some(x) = self.runs.get_mut(task) {
            x.filed = None;
            x.helped.owe_later(words);
        }
        if let Some(t) = self.task_mut(task) {
            (t.queued, t.note) = (true, Some(format!("{PLACE}{note}")));
        }
    }

    /// `agent` still has `task`. What was seen of one that was replaced meanwhile (a decision of the owner) says nothing about it.
    fn has(&self, task: &str, agent: Option<AgentId>) -> bool { self.runs.get(task).map(|x| x.agent) == agent }

    /// The agents of `tasks` are stopped in the middle of their work (a pause, a restart, a limit that was lowered): their
    /// places are free, and they go on with their conversations when there are places again. Who had one last goes first.
    fn stand(&mut self, tasks: &[String]) {
        let now = now_ms();
        for task in tasks {
            if !self.task(task).is_some_and(|t| self.works(t)) {
                continue;
            }
            if let Some(t) = self.task_mut(task) {
                t.queued = true;
            }
            if let Some(x) = self.runs.get_mut(task) {
                x.stood_ms = Some(now);
            }
        }
    }

    /// There is a place for the agent of `task`, that waited for one: it is told now.
    fn give_place(&mut self, task: &str) {
        let Some(t) = self.task_mut(task).filter(|t| t.queued) else { return };
        t.queued = false;
        t.note = t.note.take().map(|n| n.strip_prefix(PLACE).map(str::to_string).unwrap_or(n));
        if let Some(x) = self.runs.get_mut(task) {
            x.stood_ms = None;
            if x.helped.choose() {
                x.after = Some(MessageId::new());
            }
        }
    }

    /// The number in `pace` is that of now, whatever changed it: the reason stays until the next start is tried.
    fn recount(&mut self) {
        let Some(why) = self.status.pace.as_deref().and_then(|p| p.split_once(": ")).map(|(_, why)| why.to_string()) else { return };
        let (n, most) = (self.working(), usize::from(self.status.max_parallel.unwrap_or(0)));
        let waits = self.status.tasks().any(|t| t.queued || t.state == TaskState::Waiting);
        self.status.pace = waits.then(|| room::pace_of(n, most, &why)).flatten();
    }

    /// The task has ended with `state`. Only the first end counts.
    fn end_task(&mut self, name: &str, state: TaskState) -> bool {
        let Some(t) = self.task_mut(name).filter(|t| !t.state.is_finished()) else { return false };
        t.queued = false;
        t.state = state;
        t.finished_ms = Some(now_ms());
        true
    }
}

/// A running workflow.
struct Live {
    id: WorkflowId,
    rec: Mutex<Record>,
    /// Look again now.
    wake: tokio::sync::Notify,
    /// The status changed ([`Live::untold`]).
    news: tokio::sync::Notify,
    /// How often the record has changed.
    changes: AtomicU64,
    /// Clients have not heard of the last change yet.
    untold: AtomicBool,
    /// Its loop has returned.
    ended: AtomicBool,
}

impl Live {
    fn read<T>(&self, f: impl FnOnce(&Record) -> T) -> T { f(&self.rec.lock()) }

    fn changes(&self) -> u64 { self.changes.load(Ordering::SeqCst) }

    /// Change the record, store it and announce a changed status, as one step.
    fn change<T>(&self, core: &Core, f: impl FnOnce(&mut Record) -> T) -> T {
        let mut r = self.rec.lock();
        let before = r.clone();
        let out = f(&mut r);
        r.recount();
        if *r != before {
            self.changes.fetch_add(1, Ordering::SeqCst);
            // The plan first: a record is never ahead of it. (One that is behind is brought in line when it is read.)
            if !Arc::ptr_eq(&r.spec, &before.spec) && r.spec != before.spec {
                write_spec(core, &r);
            }
            write(core, &r);
            if r.status != before.status {
                self.untold.store(true, Ordering::SeqCst);
                // Its end is told at once, and what nobody would tell any more.
                if r.status.state != before.status.state || self.ended.load(Ordering::SeqCst) {
                    self.announce(core, &r);
                } else {
                    self.news.notify_one();
                }
            }
        }
        out
    }

    /// Tell clients how it stands, unless they know. (Called under the lock: no older state after a newer one.)
    fn announce(&self, core: &Core, r: &Record) {
        if self.untold.swap(false, Ordering::SeqCst) {
            core.publish(Event::WorkflowChanged(r.status.clone()));
        }
    }

    /// Tell clients of every change, the last one always, and never more often than every [`TELL`].
    async fn tell_clients(&self, core: &Core) {
        loop {
            self.news.notified().await;
            self.read(|r| self.announce(core, r));
            tokio::time::sleep(TELL).await;
        }
    }
}

fn key(id: &str) -> String { format!("{PREFIX}{id}") }

fn spec_key(id: &str) -> String { format!("{SPEC_PREFIX}{id}") }

/// A stored record with its plan.
fn read_record(core: &Core, v: serde_json::Value) -> Result<Record> {
    let mut r: Record = serde_json::from_value(v)?;
    let spec = core.store.get_setting(&spec_key(&r.status.id))?.ok_or_else(|| anyhow!("its plan is missing"))?;
    r.spec = Arc::new(serde_json::from_value(spec)?);
    // mlcd stopped between the plan and the record: the plan is what counts.
    graph::follow(&r.spec, &mut r.status);
    if let Some(old) = r.room_note.take() {
        r.status.notes.retain(|n| *n != old);
    }
    Ok(r)
}

fn forget(core: &Core, id: &str) {
    for k in [key(id), spec_key(id)] {
        if let Err(e) = core.store.delete_setting(&k) {
            tracing::debug!("workflows: forget {k}: {e}");
        }
    }
}

fn write(core: &Core, r: &Record) {
    let stored = serde_json::to_value(r).map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(&key(&r.status.id), &v));
    if let Err(e) = stored {
        tracing::error!("workflow {}: its record could not be stored: {e}", r.status.id);
    }
}

fn write_spec(core: &Core, r: &Record) {
    let stored = serde_json::to_value(&*r.spec).map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(&spec_key(&r.status.id), &v));
    if let Err(e) = stored {
        tracing::error!("workflow {}: its plan could not be stored: {e}", r.status.id);
    }
}

fn rows(core: &Core) -> Vec<(String, serde_json::Value)> {
    core.store.list_settings(PREFIX).unwrap_or_else(|e| {
        tracing::warn!("workflows: the settings {PREFIX}* could not be read: {e}");
        Vec::new()
    })
}

/// The stored statuses, newest first.
fn statuses(core: &Core, category: Option<CategoryId>) -> Vec<WorkflowStatus> {
    let mut all: Vec<WorkflowStatus> = rows(core)
        .into_iter()
        .filter_map(|(k, mut v)| match serde_json::from_value::<WorkflowStatus>(v.get_mut("status")?.take()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("workflows: {k} is unreadable: {e}");
                None
            }
        })
        .filter(|s| category.is_none_or(|c| s.category == c))
        .collect();
    all.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| b.id.cmp(&a.id)));
    all
}

/// Forget the oldest finished records of a project past [`KEEP`].
fn prune(core: &Core, category: CategoryId) {
    for s in statuses(core, Some(category)).into_iter().filter(|s| s.state.is_finished()).skip(KEEP) {
        if live(core, &s.id).is_none() {
            forget(core, &s.id);
        }
    }
}

// ───────────────────────────────── the registry ─────────────────────────────────

/// The running workflows of one daemon (tests run several daemons in one process).
struct Service {
    core: Weak<Core>,
    live: Mutex<HashMap<WorkflowId, Arc<Live>>>,
    /// Two starts at once cannot both find the orchestrator free.
    starting: tokio::sync::Mutex<()>,
}

static SERVICES: Mutex<Vec<Arc<Service>>> = Mutex::new(Vec::new());

fn service(core: &Core) -> Option<Arc<Service>> { SERVICES.lock().iter().find(|s| std::ptr::eq(s.core.as_ptr(), core) && s.core.strong_count() > 0).cloned() }

fn live(core: &Core, id: &str) -> Option<Arc<Live>> {
    let s = service(core)?;
    let all = s.live.lock();
    all.get(id).cloned()
}

/// The workflow `agent` runs now.
fn running_of(core: &Core, agent: AgentId) -> Option<Arc<Live>> {
    let s = service(core)?;
    let all: Vec<Arc<Live>> = s.live.lock().values().cloned().collect();
    all.into_iter().find(|l| l.read(|r| r.owner == agent && !r.status.state.is_finished()))
}

/// The agents online now whose workflow runs (`Core::max_online`).
pub(crate) fn waiting_orchestrators(core: &Core) -> usize {
    let Some(s) = service(core) else { return 0 };
    let all: Vec<Arc<Live>> = s.live.lock().values().cloned().collect();
    all.iter().filter_map(|l| l.read(|r| (!r.status.state.is_finished()).then_some(r.owner))).filter(|o| core.agent_rt(*o).is_some_and(|rt| rt.handle.is_alive())).count()
}

/// mlcd stops: wait until every loop has ended (each one does at the next step), so that nothing is started or handed
/// out beside the stop of the agents.
pub(crate) async fn stopped(core: &Core) {
    let Some(s) = service(core) else { return };
    let end = std::time::Instant::now() + STOP_WAIT;
    while s.live.lock().values().any(|l| !l.ended.load(Ordering::SeqCst)) {
        if std::time::Instant::now() > end {
            tracing::warn!("workflows: a step did not end within {STOP_WAIT:?}; mlcd stops all the same");
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Register a stored workflow: from now on its workers report to it ([`takes`]).
fn register(service: &Service, rec: Record) -> Arc<Live> {
    let live = Arc::new(Live { id: rec.status.id.clone(), rec: Mutex::new(rec), wake: tokio::sync::Notify::new(), news: tokio::sync::Notify::new(), changes: AtomicU64::new(0), untold: AtomicBool::new(false), ended: AtomicBool::new(false) });
    service.live.lock().insert(live.id.clone(), live.clone());
    live
}

/// Start the loop of a registered workflow.
fn launch(core: &Arc<Core>, service: &Arc<Service>, live: Arc<Live>, restarted: bool) {
    let (core, service) = (core.clone(), service.clone());
    // Subscribed here: nothing that happens before the task first runs is missed.
    let events = core.signals.subscribe();
    tokio::spawn(async move {
        tokio::select! {
            () = run::drive(&core, &live, events, restarted) => {}
            () = live.tell_clients(&core) => {}
        }
        live.ended.store(true, Ordering::SeqCst);
        live.read(|r| live.announce(&core, r));
        // Cut by the stop of mlcd it stays registered: a worker that finishes before its agent is stopped still reports
        // to it, and the next mlcd reads that.
        if !run::closing(&core) {
            service.live.lock().remove(&live.id);
            prune(&core, live.read(|r| r.status.category));
        }
    });
}

/// The workflows a restart found, registered and not started yet.
pub(crate) struct Found(Vec<Arc<Live>>);

/// Called once from the daemon's start sequence, before the cut-short agents are told to continue: finds every workflow
/// that had not ended, whose report was not read, or that had workers still at something. A worker that finishes from
/// here on reports to its workflow, and not to its orchestrator like any other child.
pub(crate) fn find(core: &Arc<Core>) -> Found {
    let service = Arc::new(Service { core: Arc::downgrade(core), live: Default::default(), starting: Default::default() });
    let mut open = Vec::new();
    for (k, v) in rows(core) {
        // Most are over: their plans are not read.
        if serde_json::from_value::<Record>(v.clone()).is_ok_and(|r| r.reported && r.runs.values().chain(r.past.iter().map(|(_, x)| x)).all(|x| x.released)) {
            continue;
        }
        match read_record(core, v) {
            Ok(r) => open.push(r),
            Err(e) => tracing::warn!("workflows: {k} is unreadable and stays as it is: {e}"),
        }
    }
    if !open.is_empty() {
        // The workers' finish summaries come through the spawn watcher.
        crate::spawn::watch(core);
    }
    let found = Found(open.into_iter().map(|r| register(&service, r)).collect());
    {
        let mut all = SERVICES.lock();
        all.retain(|s| s.core.strong_count() > 0);
        all.push(service);
    }
    for live in &found.0 {
        hands::after_restart(core, live);
        hand_kept(core, live);
    }
    found
}

/// Go on with them, once the cut-short agents have their "continue".
pub(crate) fn start(core: &Arc<Core>, found: Found) {
    let Some(service) = service(core) else { return };
    for live in found.0 {
        live.read(|r| tracing::info!("workflow {} goes on after the restart (phase {} of {})", r.status.id, r.status.current_phase + 1, r.status.phases.len()));
        launch(core, &service, live, true);
    }
}

/// Something that may have held a workflow back has changed (a setting, the end of a quiesce): look again now.
pub(crate) fn poke(core: &Core) {
    let Some(s) = service(core) else { return };
    for l in s.live.lock().values() {
        l.wake.notify_one();
    }
}

/// The spawn watcher saw `child` finish. `true`: that was the end of its workflow task (recorded here), and the
/// orchestrator is not told: it gets one report at the end. `false`: a finish like any other child's.
/// `input`: the message its turn answers. `waited`: its orchestrator waits for this answer in `ask_child` and gets it.
pub(crate) fn takes(core: &Core, child: &AgentInfo, summary: &str, input: Option<MessageId>, waited: bool) -> bool {
    let Some(role) = &child.meta.workflow else { return false };
    let Some(live) = live(core, &role.id) else { return false };
    let taken = hands::reported(core, &live, child, &role.task, summary, input, waited);
    live.wake.notify_one();
    taken
}

/// `post_message` of `ctx.agent`: may what it posts wake others? Posts of an agent at work for a workflow are only shown,
/// and more than [`mlc_agent::swarm::MAX_POSTS`] are refused (the error is for the agent).
pub(crate) fn may_post(core: &Core, ctx: &AgentCtx, text: &str) -> Result<bool> {
    let Some(role) = core.agent_info(ctx.agent).ok().and_then(|i| i.meta.workflow) else { return Ok(true) };
    let Some(live) = live(core, &role.id) else { return Ok(true) };
    hands::may_post(core, &live, &role.task, ctx.agent, text)
}

/// The agent of a workflow that is paused, or that has no place for it now: it goes on when the workflow has it go on, whatever
/// else would wake it (a usage limit that is over, the owner's answer to one of its cards). Only a message to it is answered
/// at once ([`aside`]).
pub(crate) fn stands(core: &Core, agent: AgentId) -> bool {
    let Some(role) = core.agent_info(agent).ok().and_then(|i| i.meta.workflow) else { return false };
    let Some(l) = live(core, &role.id) else {
        // mlcd starts, and has not read its workflows yet.
        return service(core).is_none() && room::unfinished(core).contains(&role.id);
    };
    l.read(|r| r.runs.get(&role.task).is_some_and(|x| x.agent == agent) && r.task(&role.task).is_some_and(|t| t.state == TaskState::Running && (t.queued || r.status.paused.is_some())))
}

/// It is known (again) who has a place: whoever has one, or needs none, gets what was kept for it while it had to wait
/// ([`stands`]), of a usage limit that ended and of the owner's answers. The others get it with their place (`run::go_back`).
fn hand_kept(core: &Core, live: &Live) {
    for agent in live.read(|r| r.runs.values().map(|x| x.agent).collect::<Vec<_>>()) {
        crate::usage::came_online(core, agent);
        crate::plans::deliver_pending(core, agent);
    }
}

/// `msg` goes to an agent that [`stands`]: what it is told with it, so that it answers and does not take up its task without
/// a place. (What its workflow tells it is for its task.)
pub(crate) fn aside(core: &Core, agent: AgentId, msg: &Message) -> Option<&'static str> {
    if msg.author == Author::System || !stands(core, agent) {
        return None;
    }
    let role = core.agent_info(agent).ok()?.meta.workflow?;
    let own = live(core, &role.id).is_some_and(|l| l.read(|r| r.runs.get(&role.task).is_some_and(|x| x.message == msg.id)));
    (!own).then_some(mlc_agent::swarm::STANDS_STILL)
}

/// The build dir of this agent is still needed: its task is not settled, and its check builds there.
pub(crate) fn keeps_build(core: &Core, agent: AgentId) -> bool {
    let Some(role) = core.agent_info(agent).ok().and_then(|i| i.meta.workflow) else { return false };
    live(core, &role.id).is_some_and(|l| l.read(|r| r.runs.get(&role.task).is_some_and(|x| x.agent == agent) && r.task(&role.task).is_some_and(|t| t.state == TaskState::Running)))
}

// ───────────────────────────────── starting ─────────────────────────────────

fn conflict(m: impl Into<String>) -> RpcError { RpcError::new(ErrorCode::Conflict, m) }

/// The owner's settings for workflows.
fn settings_of(core: &Core) -> PragmaSettings { PragmaSettings::read(|k| core.store.get_setting(k).ok().flatten()) }

/// What mlcd can tell of tasks before an agent works on them: the effort is one, and the `check` runs without a question
/// (it runs unattended). `tasks`: with the entries of their lists in place.
fn check_tasks(core: &Core, owner: &AgentInfo, tasks: &WorkflowSpec) -> RpcResult<()> {
    let ctx = crate::env::exec_ctx(core, &AgentCtx::from_info(owner));
    let mut seen = HashSet::new();
    for t in tasks.tasks() {
        crate::spawn::clean_effort(t.effort.as_deref()).map_err(|e| RpcError::bad_request(format!("task \"{}\": {e}", t.name)))?;
        // The entries of a list that is reported later are asked about again when they are known.
        let Some(check) = t.check.as_deref().map(|c| c.trim().replace(ITEM, "item")).filter(|c| !c.is_empty() && seen.insert(c.clone())) else { continue };
        let why = match core.policy.check_command(&ctx, &check) {
            PolicyDecision::Allow => continue,
            PolicyDecision::Ask { .. } => "needs the owner's permission: run it once yourself so that he can allow it, or give one that needs none".to_string(),
            PolicyDecision::Deny { reason } => format!("is never run here ({}): give another one", reason.trim_end_matches('.')),
        };
        return Err(RpcError::bad_request(format!("the check of \"{}\" (`{check}`) {why}", t.name)));
    }
    Ok(())
}

/// Workers start from the orchestrator's last commit, and their work is merged into its branch: nothing may be in the way.
async fn nothing_in_the_way(core: &Arc<Core>, owner: &AgentInfo, tool: &str) -> RpcResult<()> {
    let ws = core.workspace_for(&AgentCtx::from_info(owner)).await?;
    let dirty = ws.status().await.map_err(vcs_err)?;
    if !dirty.is_empty() {
        let mut names = dirty.iter().take(8).map(|c| c.path.clone()).collect::<Vec<_>>().join(", ");
        if dirty.len() > 8 {
            names.push_str(", …");
        }
        return Err(conflict(format!(
            "you have {} ({names}): workers start from your last commit and would not see them. Commit them, then call {tool} again",
            mlc_protocol::plural(dirty.len(), "uncommitted file")
        )));
    }
    let (cat, into) = (core.cat_rt(owner.category)?, owner.branch.clone());
    let waits = blocking(move || Ok(cat.repo.pending_merges().map_err(vcs_err)?.into_iter().find(|m| m.into == into).map(|m| m.id))).await?;
    match waits {
        Some(id) => Err(conflict(format!("merge {id} into your branch waits for decisions: finish it first (merge_conflicts), so that the workers' results can land"))),
        None => Ok(()),
    }
}

/// The checks every start makes, in this order (docs/specs/pragma.md §4.2), then the loop.
async fn begin(core: &Arc<Core>, agent: AgentId, spec: WorkflowSpec) -> RpcResult<WorkflowStatus> {
    crate::quiesce::refuse_if_quiesced(core)?;
    let owner = core.agent_info(agent)?;
    if owner.meta.fired.is_some() || !crate::pragma::is_on(core, &owner) {
        return Err(conflict("workflows are for agents on Pragma, and you are not on it: do the work yourself, or start single helpers with spawn_agent. Only the owner can turn Pragma on"));
    }
    spec.validate().map_err(RpcError::bad_request)?;
    let spec = spec.expand();
    check_tasks(core, &owner, &spec)?;
    let set = settings_of(core);
    if spec.task_count() > usize::from(set.max_agents) {
        return Err(RpcError::bad_request(format!(
            "this plan starts {} agents, and one workflow may have {} here ({}), reviews and second tries included: put more into one task, or tell the owner that it needs more",
            spec.task_count(),
            set.max_agents,
            settings::PRAGMA_MAX_AGENTS
        )));
    }
    let service = service(core).ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "mlcd is still starting: call run_workflow again in a moment"))?;
    let _one = service.starting.lock().await;
    if let Some(l) = running_of(core, owner.id) {
        let (name, id) = l.read(|r| (r.status.name.clone(), r.status.id.clone()));
        return Err(conflict(format!("your workflow `{name}` ({id}) is still running: wait for its report, or stop it with cancel_workflow")));
    }
    let (provider, model) = crate::pragma::worker_model(core, &owner).await.map_err(|e| RpcError::new(ErrorCode::Unavailable, e))?;
    nothing_in_the_way(core, &owner, "run_workflow").await?;
    // The diff of the last review begins here.
    let base = run::head_of(core, owner.category, &owner.branch).await;

    let id: WorkflowId = format!("wf_{}", MessageId::new().0);
    let mut status = WorkflowStatus::from_spec(id.clone(), owner.category, Some(owner.id), &spec, now_ms());
    let worker_model = format!("{provider}:{model}");
    status.max_parallel = Some(spec.max_parallel.map_or(set.max_parallel, |n| n.min(set.max_parallel)));
    status.budget_micro_usd = set.budget_micro_usd;
    let mut ledger = Ledger::new(&spec.requirements);
    ledger.show(&mut status);
    let wants = |r: Option<&ReviewSpec>| r.is_none_or(|r| r.rounds > 0);
    if set.review_rounds == 0 && (wants(spec.review.as_ref()) || spec.phases.iter().any(|p| p.review.as_ref().is_some_and(|r| r.rounds > 0))) {
        status.notes.push(format!("{} ({}): nobody but you looks at the work of this workflow.", review::REVIEWS_OFF, settings::PRAGMA_REVIEW_ROUNDS));
    }
    for t in status.phases.iter_mut().flat_map(|p| &mut p.tasks) {
        t.effort = Some(t.effort.as_deref().map_or_else(|| DEFAULT_EFFORT.to_string(), |e| e.trim().to_lowercase()));
    }
    let named: Vec<&str> =
        spec.phases.iter().flat_map(|p| &p.tasks).filter(|t| t.model.as_deref().is_some_and(|m| m.trim() != worker_model && m.trim() != model)).map(|t| t.name.as_str()).collect();
    if !named.is_empty() {
        status.notes.push(format!("The owner chose the workers' model ({worker_model}): `model` of {} was not used.", named.join(", ")));
    }
    status.worker_model = Some(worker_model.clone());
    let rec = Record {
        v: 2,
        status: status.clone(),
        spec: Arc::new(spec),
        owner: owner.id,
        room: Some(owner.room),
        provider,
        model,
        cancelling: false,
        cancelled_why: None,
        runs: BTreeMap::new(),
        merge: None,
        left_merges: Vec::new(),
        late: Vec::new(),
        room_note: None,
        report_message: None,
        reported: false,
        ledger,
        base,
        past: Vec::new(),
        from: BTreeMap::new(),
        asked: None,
        told_ms: now_ms(),
        outage: None,
        at_once: None,
    };
    let json = |v: serde_json::Result<serde_json::Value>| v.map_err(|e| RpcError::internal(e.to_string()));
    let (plan, value) = (json(serde_json::to_value(&*rec.spec))?, json(serde_json::to_value(&rec))?);
    // The plan first: a record is never without one.
    if let Err(e) = core.store.set_setting(&spec_key(&id), &plan).and_then(|()| core.store.set_setting(&key(&id), &value)) {
        forget(core, &id);
        return Err(e.into());
    }
    core.publish(Event::WorkflowChanged(status.clone()));
    tracing::info!("workflow {id} started by {:?}: {} tasks in {} phases on {worker_model}", owner.id, rec.spec.task_count(), rec.spec.phases.len());
    crate::spawn::watch(core);
    launch(core, &service, register(&service, rec), false);
    Ok(status)
}

// ───────────────────────────────── cancelling ─────────────────────────────────

/// Stop a workflow. `by`: the agent that asks (only for its own), `None`: a person.
fn cancel(core: &Core, id: &str, by: Option<AgentId>) -> RpcResult<()> {
    let id = id.trim();
    let mine = |owner: Option<AgentId>| by.is_none() || owner == by;
    if let Some(l) = live(core, id).filter(|l| l.read(|r| mine(Some(r.owner)))) {
        let stopped = l.change(core, |r| {
            if r.status.state.is_finished() {
                return false;
            }
            if !r.cancelling {
                r.cancelling = true;
                r.cancelled_why = Some(if by.is_some() { "by you (cancel_workflow)" } else { BY_THE_OWNER }.to_string());
            }
            true
        });
        if stopped {
            l.wake.notify_one();
            return Ok(());
        }
    }
    Err(ended(core, id, by))
}

// ───────────────────────────────── steering ─────────────────────────────────

/// Change a running workflow: `id` (none: the one `by` runs). `by`: its orchestrator, `None`: the owner.
async fn steer(core: &Arc<Core>, id: Option<&str>, by: Option<AgentId>, change: Steer) -> RpcResult<WorkflowStatus> {
    let found = match id.map(str::trim).filter(|i| !i.is_empty()) {
        Some(id) => match live(core, id).filter(|l| l.read(|r| by.is_none() || by == Some(r.owner))) {
            Some(l) => l,
            None => return Err(ended(core, id, by)),
        },
        None => by.and_then(|a| running_of(core, a)).ok_or_else(|| conflict("no workflow of yours runs now: run_workflow starts one"))?,
    };
    let owner = core.agent_info(found.read(|r| r.owner))?;
    for d in &change.tasks {
        crate::spawn::clean_effort(d.effort.as_deref()).map_err(|e| RpcError::bad_request(format!("`{}`: {e}", d.task)))?;
    }
    if let Some(phases) = &change.phases {
        // What is wrong with the plan itself is said by `Steer::apply`, all at once.
        check_tasks(core, &owner, &WorkflowSpec { phases: phases.clone(), ..Default::default() }.expand())?;
    }
    let starts = change.tasks.iter().any(|d| d.act == Act::Retry) || change.phases.as_ref().is_some_and(|p| !p.is_empty());
    if starts && by.is_some() {
        nothing_in_the_way(core, &owner, "steer_workflow").await?;
    }
    let who = if by.is_some() { crate::routing::at_name(&owner.spec.name) } else { "the owner".to_string() };
    let set = settings_of(core);
    let (status, given_up) = found.change(core, |r| {
        if r.cancelling || r.status.state.is_finished() {
            return Err(conflict(format!("workflow `{}` ({}) {}", r.status.name, r.status.id, if r.cancelling { "is being stopped" } else { "has already ended" })));
        }
        let mut next = r.clone();
        let done = |spec: &mut WorkflowSpec, status: &mut WorkflowStatus| if by.is_some() { change.apply(spec, status, &who, now_ms()) } else { change.decide(spec, status, &who, now_ms()) };
        next.replan(done).map_err(RpcError::bad_request)?;
        // Its answer is about what it was told. What an agent says meanwhile about the plan is still to be asked.
        let told = |t: &str| r.asked.as_ref().is_some_and(|a| a.delivered && a.replan.iter().any(|x| x == t));
        for t in r.status.tasks().filter(|t| t.replan.is_some() && !told(&t.name)) {
            if let Some(row) = next.status.task_mut(&t.name) {
                row.replan = t.replan.clone();
            }
        }
        // (Not a list that had its place before: `count_out` says what became of it.)
        if let Some((t, from)) = next.missing_list().filter(|_| change.phases.is_some()) {
            return Err(RpcError::bad_request(format!("task \"{t}\": `each_from` names `{from}`, which is done and gave no list, because nobody asked it for one. Write the entries yourself into `each`.")));
        }
        let all = next.status.tasks().filter(|t| t.state == TaskState::Waiting).count() + next.status.spend.agents as usize;
        if starts && all > usize::from(set.max_agents) {
            let used = next.status.spend.agents;
            return Err(RpcError::bad_request(format!(
                "that makes {all} agents ({used} were started so far), and one workflow may have {} here ({}): put more into one task, or tell the owner that it needs more",
                set.max_agents,
                settings::PRAGMA_MAX_AGENTS
            )));
        }
        let given_up = change.tasks.iter().filter_map(|d| next.decided(&d.task, d.act)).next();
        *r = next;
        Ok((r.status.clone(), given_up))
    })?;
    if let Some(m) = given_up
        && let Err(e) = crate::merges::drop_quietly(core, owner.category, &m.id, true).await
    {
        tracing::warn!("workflow {}: merge {} stays open: {}", found.id, m.id, e.message);
        found.change(core, |r| r.left_merges.push(LeftMerge { task: m.task, id: m.id }));
    }
    tracing::info!("workflow {}: changed by {}: {} tasks decided, {} phases given", found.id, if by.is_some() { "its orchestrator" } else { "the owner" }, change.tasks.len(), change.phases.as_ref().map_or(0, Vec::len));
    found.wake.notify_one();
    Ok(status)
}

/// Why the workflow `id` cannot be changed: it has ended, or `by` has none with this id.
fn ended(core: &Core, id: &str, by: Option<AgentId>) -> RpcError {
    match statuses(core, None).into_iter().find(|s| s.id == id && (by.is_none() || s.owner == by)) {
        Some(s) if s.state.is_finished() => conflict(format!("workflow `{}` ({id}) has already ended", s.name)),
        Some(s) => RpcError::new(ErrorCode::Unavailable, format!("workflow `{}` ({id}) is still being read after a restart: try again in a moment", s.name)),
        None => RpcError::not_found(format!("workflow {id}")),
    }
}

// ───────────────────────────────── entry points ─────────────────────────────────

/// `StartWorkflow`, `ListWorkflows`, `SteerWorkflow`, `CancelWorkflow` from a client.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::StartWorkflow { category, spec, owner } => {
            let Some(owner) = owner else {
                return Err(RpcError::bad_request("say which agent runs the workflow (it must be on Pragma)"));
            };
            let info = core.agent_info(owner)?;
            let who = crate::routing::at_name(&info.spec.name);
            if info.category != category {
                return Err(RpcError::bad_request(format!("{who} is in another project")));
            }
            if !crate::pragma::is_on(core, &info) {
                return Err(RpcError::bad_request(format!("{who} is not on Pragma: turn it on first, then start the workflow")));
            }
            Ok(Response::Workflow(begin(core, owner, spec).await?))
        }
        Request::ListWorkflows { category } => {
            let core = core.clone();
            Ok(Response::Workflows(blocking(move || Ok(statuses(&core, category))).await?))
        }
        Request::CancelWorkflow { id } => {
            cancel(core, &id, None)?;
            Ok(Response::Ok)
        }
        Request::SteerWorkflow { id, action: WorkflowAction::Decide { tasks } } => Ok(Response::Workflow(steer(core, Some(&id), None, Steer { tasks, ..Default::default() }).await?)),
        Request::SteerWorkflow { id, action } => {
            let l = live(core, id.trim()).ok_or_else(|| ended(core, id.trim(), None))?;
            pause::act(core, &l, action)?;
            l.wake.notify_one();
            Ok(Response::Workflow(l.read(|r| r.status.clone())))
        }
        _ => Err(RpcError::internal("not a workflow request")),
    }
}

/// The agent is on Pragma, or still has a workflow running (one taken off Pragma can look at it and stop it).
pub(crate) fn offered(core: &Core, ctx: &AgentCtx) -> bool {
    core.agent_info(ctx.agent).is_ok_and(|i| crate::pragma::is_on(core, &i)) || running_of(core, ctx.agent).is_some()
}

/// `run_workflow`: `ctx.agent` is the orchestrator.
pub(crate) async fn start_workflow(core: &Arc<Core>, ctx: &AgentCtx, spec: WorkflowSpec) -> Result<WorkflowStatus> {
    begin(core, ctx.agent, spec).await.map_err(|e| anyhow!("{}", e.message))
}

/// The workflows `ctx.agent` started, newest first.
pub(crate) async fn workflows(core: &Arc<Core>, ctx: &AgentCtx) -> Result<Vec<WorkflowStatus>> {
    let (core, category, agent) = (core.clone(), ctx.category, ctx.agent);
    blocking(move || Ok(statuses(&core, Some(category)).into_iter().filter(|s| s.owner == Some(agent)).collect())).await.map_err(|e| anyhow!("{}", e.message))
}

pub(crate) async fn cancel_workflow(core: &Arc<Core>, ctx: &AgentCtx, id: &str) -> Result<()> { cancel(core, id, Some(ctx.agent)).map_err(|e| anyhow!("{}", e.message)) }

/// `steer_workflow`: the orchestrator changes its running workflow.
pub(crate) async fn steer_workflow(core: &Arc<Core>, ctx: &AgentCtx, id: Option<&str>, change: Steer) -> Result<WorkflowStatus> {
    steer(core, id, Some(ctx.agent), change).await.map_err(|e| anyhow!("{}", e.message))
}
