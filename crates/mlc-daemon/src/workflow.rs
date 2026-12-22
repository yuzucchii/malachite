//! Workflows: phases (waves) of focused tasks, server side (`mlc_protocol::workflow`, docs/specs/pragma.md §4).
//!
//! An agent on Pragma (the orchestrator) starts one with `run_workflow`. Each task gets a worker: a normal spawned
//! child (`crate::spawn::spawn_worker`) with a branch made from the orchestrator's branch, that may not start agents.
//! When every task of a phase has ended the workers' branches are merged into the orchestrator's branch, one after the
//! other, and the next phase starts from there. One report wakes the orchestrator at the end.
//!
//! * This file: the entry points, the checks of a start, the registry of running workflows and their record.
//! * [`run`]: the loop of one workflow (look, act, wait for an event); starting, the end, the report's delivery.
//! * [`hands`]: the agents that work, watched. [`judge`]: what they report. [`changes`]: what their branches changed.
//! * [`reviews`]: fresh agents that look. [`land`]: a worker's branch into the orchestrator's branch.
//! * [`ask`]: questions to the orchestrator. [`room`]: how many run. [`pause`]: standing still.
//! * [`text`]: what workers, the orchestrator and the owner read.
//!
//! **The record** is the setting `workflow.<id>` ([`Record`]). It is written before every action that must not happen
//! twice (a worker is recorded before it gets its task, the report before it is posted), so a restarted mlcd goes on
//! where the last one stopped ([`start`]) and never runs a finished task again. Every write that changes the status
//! publishes `Event::WorkflowChanged`. The plan never changes and can be large, so it is stored once, as
//! `workflow_spec.<id>`, and not with every step.
//!
//! Locks: [`Live::rec`] is held for a change and its write, never across an await.

mod ask;
mod changes;
mod hands;
mod judge;
mod land;
mod pause;
pub(crate) mod reviews;
mod room;
mod run;
mod text;

use crate::core::{Core, RpcResult, blocking, vcs_err};
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// The note in `status.notes` that says why fewer workers run than may.
    #[serde(default)]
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
    /// Tasks whose turn a pause cut.
    #[serde(default)]
    cut: Vec<String>,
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
    /// Its branch is in the orchestrator's branch.
    #[serde(default)]
    merged: bool,
    /// The head of its branch that was merged. The branch goes on when the worker is asked for more.
    #[serde(default)]
    merged_head: Option<ChangesetId>,
    /// Files it wrote that no commit records, because the project ignores them.
    #[serde(default)]
    unrecorded: Vec<String>,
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
            merged: false,
            merged_head: None,
            unrecorded: Vec::new(),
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
        }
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

    /// The tasks of the phase that runs now.
    fn now(&self) -> &[TaskStatus] { self.status.phases.get(self.status.current_phase).map_or(&[], |p| p.tasks.as_slice()) }

    /// The task has ended with `state`. Only the first end counts.
    fn end_task(&mut self, name: &str, state: TaskState) -> bool {
        let Some(t) = self.task_mut(name).filter(|t| !t.state.is_finished()) else { return false };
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
    /// Its loop has returned.
    ended: AtomicBool,
}

impl Live {
    fn read<T>(&self, f: impl FnOnce(&Record) -> T) -> T { f(&self.rec.lock()) }

    /// Change the record, store it and announce a changed status, as one step.
    fn change<T>(&self, core: &Core, f: impl FnOnce(&mut Record) -> T) -> T {
        let mut r = self.rec.lock();
        let before = r.clone();
        let out = f(&mut r);
        if *r != before {
            write(core, &r);
            if r.status != before.status {
                core.publish(Event::WorkflowChanged(r.status.clone()));
            }
        }
        out
    }
}

fn key(id: &str) -> String { format!("{PREFIX}{id}") }

fn spec_key(id: &str) -> String { format!("{SPEC_PREFIX}{id}") }

/// A stored record with its plan.
fn read_record(core: &Core, v: serde_json::Value) -> Result<Record> {
    let mut r: Record = serde_json::from_value(v)?;
    let spec = core.store.get_setting(&spec_key(&r.status.id))?.ok_or_else(|| anyhow!("its plan is missing"))?;
    r.spec = Arc::new(serde_json::from_value(spec)?);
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
    let live = Arc::new(Live { id: rec.status.id.clone(), rec: Mutex::new(rec), wake: tokio::sync::Notify::new(), ended: AtomicBool::new(false) });
    service.live.lock().insert(live.id.clone(), live.clone());
    live
}

/// Start the loop of a registered workflow.
fn launch(core: &Arc<Core>, service: &Arc<Service>, live: Arc<Live>, restarted: bool) {
    let (core, service) = (core.clone(), service.clone());
    // Subscribed here: nothing that happens before the task first runs is missed.
    let events = core.bus.subscribe();
    tokio::spawn(async move {
        run::drive(&core, &live, events, restarted).await;
        live.ended.store(true, Ordering::SeqCst);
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
    {
        let mut all = SERVICES.lock();
        all.retain(|s| s.core.strong_count() > 0);
        all.push(service.clone());
    }
    let mut open = Vec::new();
    for (k, v) in rows(core) {
        // Most are over: their plans are not read.
        if serde_json::from_value::<Record>(v.clone()).is_ok_and(|r| r.reported && r.runs.values().all(|x| x.released)) {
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
    Found(open.into_iter().map(|r| register(&service, r)).collect())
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
pub(crate) fn takes(core: &Core, child: &AgentInfo, summary: &str) -> bool {
    let Some(role) = &child.meta.workflow else { return false };
    let Some(live) = live(core, &role.id) else { return false };
    let taken = hands::reported(core, &live, child, &role.task, summary);
    if taken {
        live.wake.notify_one();
    }
    taken
}

// ───────────────────────────────── starting ─────────────────────────────────

fn conflict(m: impl Into<String>) -> RpcError { RpcError::new(ErrorCode::Conflict, m) }

/// The checks every start makes, in this order (docs/specs/pragma.md §4.2), then the first phase.
async fn begin(core: &Arc<Core>, agent: AgentId, spec: WorkflowSpec) -> RpcResult<WorkflowStatus> {
    crate::quiesce::refuse_if_quiesced(core)?;
    let owner = core.agent_info(agent)?;
    if owner.meta.fired.is_some() || !crate::pragma::is_on(core, &owner) {
        return Err(conflict("workflows are for agents on Pragma, and you are not on it: do the work yourself, or start single helpers with spawn_agent. Only the owner can turn Pragma on"));
    }
    spec.validate().map_err(RpcError::bad_request)?;
    for t in spec.phases.iter().flat_map(|p| &p.tasks) {
        crate::spawn::clean_effort(t.effort.as_deref()).map_err(|e| RpcError::bad_request(format!("task \"{}\": {e}", t.name)))?;
    }
    let service = service(core).ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "mlcd is still starting: call run_workflow again in a moment"))?;
    let _one = service.starting.lock().await;
    if let Some(l) = running_of(core, owner.id) {
        let (name, id) = l.read(|r| (r.status.name.clone(), r.status.id.clone()));
        return Err(conflict(format!("your workflow `{name}` ({id}) is still running: wait for its report, or stop it with cancel_workflow")));
    }
    let (provider, model) = crate::pragma::worker_model(core, &owner).await.map_err(|e| RpcError::new(ErrorCode::Unavailable, e))?;
    let ws = core.workspace_for(&AgentCtx::from_info(&owner)).await?;
    let dirty = ws.status().await.map_err(vcs_err)?;
    if !dirty.is_empty() {
        let mut names = dirty.iter().take(8).map(|c| c.path.clone()).collect::<Vec<_>>().join(", ");
        if dirty.len() > 8 {
            names.push_str(", …");
        }
        return Err(conflict(format!(
            "you have {} uncommitted file(s) ({names}): workers start from your last commit and would not see them. Commit them, then call run_workflow again",
            dirty.len()
        )));
    }
    let (cat, into) = (core.cat_rt(owner.category)?, owner.branch.clone());
    let waits = blocking(move || Ok(cat.repo.pending_merges().map_err(vcs_err)?.into_iter().find(|m| m.into == into).map(|m| m.id))).await?;
    if let Some(id) = waits {
        return Err(conflict(format!("merge {id} into your branch waits for decisions: finish it first (merge_conflicts), so that the workers' results can land")));
    }

    let id: WorkflowId = format!("wf_{}", MessageId::new().0);
    let mut status = WorkflowStatus::from_spec(id.clone(), owner.category, Some(owner.id), &spec, now_ms());
    let worker_model = format!("{provider}:{model}");
    let at_once = crate::pragma::max_parallel(core);
    status.max_parallel = Some(spec.max_parallel.map_or(at_once, |n| n.min(at_once)));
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
        ledger: Ledger::default(),
        base: None,
        past: Vec::new(),
        from: BTreeMap::new(),
        asked: None,
        told_ms: now_ms(),
        outage: None,
        cut: Vec::new(),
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
    match statuses(core, None).into_iter().find(|s| s.id == id && mine(s.owner)) {
        Some(s) => Err(conflict(format!("workflow `{}` ({id}) has already ended", s.name))),
        None => Err(RpcError::not_found(format!("workflow {id}"))),
    }
}

// ───────────────────────────────── steering ─────────────────────────────────

/// Change a running workflow: `id` (none: the one `by` runs). `by`: its orchestrator, `None`: the owner.
async fn steer(core: &Arc<Core>, id: Option<&str>, by: Option<AgentId>, _steer: Steer) -> RpcResult<WorkflowStatus> {
    let found = match id.map(str::trim).filter(|i| !i.is_empty()) {
        Some(id) => live(core, id).filter(|l| l.read(|r| by.is_none() || by == Some(r.owner))).ok_or_else(|| RpcError::not_found(format!("a running workflow {id}")))?,
        None => by.and_then(|a| running_of(core, a)).ok_or_else(|| conflict("no workflow of yours runs now"))?,
    };
    let _ = found;
    Err(RpcError::new(ErrorCode::Unavailable, "a running workflow cannot be changed yet: wait for its report, or stop it with cancel_workflow"))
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
            let l = live(core, id.trim()).ok_or_else(|| RpcError::not_found(format!("a running workflow {id}")))?;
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
