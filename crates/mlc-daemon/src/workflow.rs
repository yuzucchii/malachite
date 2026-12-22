//! Workflows: phases (waves) of focused tasks, server side (`mlc_protocol::workflow`, docs/specs/pragma.md §4).
//!
//! An agent on Pragma (the orchestrator) starts one with `run_workflow`. Each task gets a worker: a normal spawned
//! child (`crate::spawn::spawn_worker`) with a branch made from the orchestrator's branch, that may not start agents.
//! When every task of a phase has ended the workers' branches are merged into the orchestrator's branch, one after the
//! other, and the next phase starts from there. One report wakes the orchestrator at the end.
//!
//! * This file: the entry points, the checks of a start, the registry of running workflows and their record.
//! * [`run`]: the loop of one workflow (look, act, wait for an event).
//! * [`integrate`]: a worker's branch into the orchestrator's branch.
//! * [`text`]: what workers, the orchestrator and the owner read.
//!
//! **The record** is the setting `workflow.<id>` ([`Record`]). It is written before every action that must not happen
//! twice (a worker is recorded before it gets its task, the report before it is posted), so a restarted mlcd goes on
//! where the last one stopped ([`start`]) and never runs a finished task again. Every write that changes the status
//! publishes `Event::WorkflowChanged`.
//!
//! Locks: [`Live::rec`] is held for a change and its write, never across an await.

mod integrate;
mod run;
mod text;

use crate::core::{Core, RpcResult, blocking, vcs_err};
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};

/// The settings key of a record is this and the workflow's id.
const PREFIX: &str = "workflow.";
/// Finished records kept per project.
const KEEP: usize = 50;
/// A task that names no effort runs at this one.
const DEFAULT_EFFORT: &str = "high";
/// Longest task summary kept in the record (the worker's room has all of it).
const SUMMARY_CHARS: usize = 2_000;

// ───────────────────────────────── the record ─────────────────────────────────

/// What is stored of a workflow. (`integrate.rs` reads `status` of the stored JSON.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    v: u32,
    status: WorkflowStatus,
    spec: WorkflowSpec,
    /// The orchestrator.
    owner: AgentId,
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
    /// The report's message: chosen before it is posted.
    #[serde(default)]
    report_message: Option<MessageId>,
    /// The report was handed to the orchestrator.
    #[serde(default)]
    reported: bool,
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
    /// Its task ended and it was turned off (or is gone).
    #[serde(default)]
    released: bool,
    /// Since when it waits for the owner or for room.
    #[serde(default)]
    waits_since: Option<Millis>,
}

/// A merge that waits for decisions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Merging {
    task: String,
    id: String,
    /// Times the orchestrator was reminded of it.
    #[serde(default)]
    nudges: u8,
    since_ms: Millis,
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
        if live(core, &s.id).is_some() {
            continue;
        }
        if let Err(e) = core.store.delete_setting(&key(&s.id)) {
            tracing::debug!("workflows: forget {}: {e}", s.id);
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

/// Start the loop of a stored workflow.
fn launch(core: &Arc<Core>, service: &Arc<Service>, rec: Record, restarted: bool) {
    let live = Arc::new(Live { id: rec.status.id.clone(), rec: Mutex::new(rec), wake: tokio::sync::Notify::new() });
    service.live.lock().insert(live.id.clone(), live.clone());
    let (core, service) = (core.clone(), service.clone());
    // Subscribed here: nothing that happens before the task first runs is missed.
    let events = core.bus.subscribe();
    tokio::spawn(async move {
        run::drive(&core, &live, events, restarted).await;
        service.live.lock().remove(&live.id);
        if !core.is_shutting_down() {
            prune(&core, live.read(|r| r.status.category));
        }
    });
}

/// Called once from the daemon's start sequence, after the agents are back and the cut-short ones were told to
/// continue: goes on with every workflow that had not ended, and hands over a report that was not delivered.
pub(crate) fn start(core: &Arc<Core>) {
    let service = Arc::new(Service { core: Arc::downgrade(core), live: Default::default(), starting: Default::default() });
    {
        let mut all = SERVICES.lock();
        all.retain(|s| s.core.strong_count() > 0);
        all.push(service.clone());
    }
    let mut open = Vec::new();
    for (k, v) in rows(core) {
        match serde_json::from_value::<Record>(v) {
            Ok(r) if !r.reported => open.push(r),
            Ok(_) => {}
            Err(e) => tracing::warn!("workflows: {k} is unreadable and stays as it is: {e}"),
        }
    }
    if open.is_empty() {
        return;
    }
    // The workers' finish summaries come through the spawn watcher.
    crate::spawn::watch(core);
    for r in open {
        tracing::info!("workflow {} goes on after the restart (phase {} of {})", r.status.id, r.status.current_phase + 1, r.status.phases.len());
        launch(core, &service, r, true);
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
    let state = text::outcome(summary);
    let taken = live.change(core, |r| {
        let Some(released) = r.runs.get(&role.task).filter(|x| x.agent == child.id).map(|x| x.released) else { return false };
        match r.task(&role.task).map(|t| t.state.clone()) {
            Some(TaskState::Running) => r.end_task(&role.task, state),
            // The same finish, already read from the room.
            Some(t) if t == state => true,
            // It was being stopped when it finished.
            Some(TaskState::Cancelled | TaskState::Failed { .. }) => !released,
            _ => false,
        }
    });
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
        v: 1,
        status: status.clone(),
        spec,
        owner: owner.id,
        provider,
        model,
        cancelling: false,
        cancelled_why: None,
        runs: BTreeMap::new(),
        merge: None,
        report_message: None,
        reported: false,
    };
    let value = serde_json::to_value(&rec).map_err(|e| RpcError::internal(e.to_string()))?;
    core.store.set_setting(&key(&id), &value)?;
    core.publish(Event::WorkflowChanged(status.clone()));
    tracing::info!("workflow {id} started by {:?}: {} tasks in {} phases on {worker_model}", owner.id, rec.spec.task_count(), rec.spec.phases.len());
    crate::spawn::watch(core);
    launch(core, &service, rec, false);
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
                r.cancelled_why = Some(if by.is_some() { "by you (cancel_workflow)" } else { "by the owner" }.to_string());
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

// ───────────────────────────────── entry points ─────────────────────────────────

/// `StartWorkflow`, `ListWorkflows`, `CancelWorkflow` from a client.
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
