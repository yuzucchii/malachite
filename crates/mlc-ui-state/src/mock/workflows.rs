//! Workflows in [`super::MockSource`] (docs/specs/pragma.md §4, §8), so the chat's workflow strip and its Cancel work in
//! `malachite --mock` and in tests. **Owner: package D (`chat`).**
//!
//! `StartWorkflow` checks like mlcd (the spec, an agent on Pragma, one running workflow per agent) and starts the first
//! phase; `ListWorkflows` and `CancelWorkflow` answer like mlcd; every change is an `Event::WorkflowChanged`. Nothing
//! moves by itself: [`MockSource::step_workflow`] finishes one running task (tests, previews). The workers are not agents
//! of the mock yet (`TaskStatus::agent` is `None`): the chat package gives them rooms.

use super::{Db, MockInner, MockSource, not_found, rpc_err};
use mlc_protocol::pragma::{PragmaSettings, is_pragma};
use mlc_protocol::tuning::settings::{PRAGMA_ASK, PRAGMA_MAX_PARALLEL, PRAGMA_MODEL};
use mlc_protocol::*;

#[derive(Default)]
pub(super) struct MockWorkflows {
    pub(super) list: Vec<WorkflowStatus>,
    next_id: u64,
}

fn bad(msg: impl Into<String>) -> String { rpc_err(ErrorCode::BadRequest, msg) }

/// Start waiting tasks of the current phase while there is room.
fn fill(w: &mut WorkflowStatus, now: Millis) {
    let room = usize::from(w.max_parallel.unwrap_or(mlc_protocol::pragma::DEFAULT_MAX_PARALLEL));
    let Some(p) = w.phases.get_mut(w.current_phase) else { return };
    p.state = PhaseState::Running;
    let running = p.tasks.iter().filter(|t| t.state == TaskState::Running).count();
    for t in p.tasks.iter_mut().filter(|t| t.state == TaskState::Waiting).take(room.saturating_sub(running)) {
        t.state = TaskState::Running;
        t.started_ms = Some(now);
    }
}

impl MockInner {
    pub(super) fn handle_workflows(&self, db: &mut Db, req: Request) -> Result<Response, String> {
        match req {
            Request::ListWorkflows { category } => {
                Ok(Response::Workflows(db.workflows.list.iter().filter(|w| category.is_none_or(|c| w.category == c)).cloned().collect()))
            }
            Request::StartWorkflow { category, spec, owner } => {
                spec.validate().map_err(bad)?;
                let owner = owner.ok_or_else(|| bad("say which agent runs the workflow: it must be on Pragma"))?;
                let agent = db.agents.iter().find(|a| a.id == owner && a.category == category).cloned().ok_or_else(|| not_found("agent"))?;
                if !is_pragma(agent.spec.reasoning_effort.as_deref()) {
                    return Err(bad("workflows are for agents on Pragma"));
                }
                if db.workflows.list.iter().any(|w| w.owner == Some(owner) && !w.state.is_finished()) {
                    return Err(rpc_err(ErrorCode::Conflict, "its last workflow is still running"));
                }
                let settings = PragmaSettings::from_values(db.settings.get(PRAGMA_MODEL), db.settings.get(PRAGMA_MAX_PARALLEL), db.settings.get(PRAGMA_ASK));
                db.workflows.next_id += 1;
                let mut w = WorkflowStatus::from_spec(format!("wf_mock{:04}", db.workflows.next_id), category, Some(owner), &spec, now_ms());
                w.max_parallel = Some(spec.max_parallel.map_or(settings.max_parallel, |n| n.min(settings.max_parallel)));
                w.worker_model =
                    Some(settings.model.map_or_else(|| format!("{}:{}", agent.spec.provider, agent.spec.model), |m| format!("{}:{}", m.provider, m.model)));
                fill(&mut w, now_ms());
                db.workflows.list.push(w.clone());
                self.emit(Event::WorkflowChanged(w.clone()));
                Ok(Response::Workflow(w))
            }
            Request::CancelWorkflow { id } => {
                let w = db.workflows.list.iter_mut().find(|w| w.id == id).ok_or_else(|| not_found("workflow"))?;
                if w.state.is_finished() {
                    return Ok(Response::Ok);
                }
                let current = w.current_phase;
                for (i, p) in w.phases.iter_mut().enumerate().skip(current) {
                    for t in p.tasks.iter_mut().filter(|t| !t.state.is_finished()) {
                        t.state = if i == current { TaskState::Cancelled } else { TaskState::Skipped };
                    }
                    if i == current {
                        p.state = PhaseState::Failed;
                    }
                }
                w.state = WorkflowState::Cancelled;
                w.waiting = None;
                w.finished_ms = Some(now_ms());
                w.report = Some("Cancelled.".into());
                let w = w.clone();
                self.emit(Event::WorkflowChanged(w));
                Ok(Response::Ok)
            }
            other => Err(rpc_err(ErrorCode::Internal, format!("not a workflow request: {other:?}"))),
        }
    }
}

impl MockSource {
    /// Finish one running task of workflow `id` (and with the last one the phase, and with the last phase the workflow).
    /// Answers whether anything moved.
    pub fn step_workflow(&self, id: &str) -> bool {
        let mut db = self.inner.db.lock();
        let now = now_ms();
        let Some(w) = db.workflows.list.iter_mut().find(|w| w.id == id && !w.state.is_finished()) else { return false };
        let last = w.phases.len().saturating_sub(1);
        let Some(p) = w.phases.get_mut(w.current_phase) else { return false };
        let Some(t) = p.tasks.iter_mut().find(|t| t.state == TaskState::Running) else { return false };
        t.state = TaskState::Done { summary: format!("{} is done.", t.name) };
        t.finished_ms = Some(now);
        if p.tasks.iter().all(|t| t.state.is_finished()) {
            p.state = PhaseState::Done;
            if w.current_phase == last {
                w.state = WorkflowState::Done;
                w.finished_ms = Some(now);
                w.report = Some("Every phase is done.".into());
            } else {
                w.current_phase += 1;
            }
        }
        if !w.state.is_finished() {
            fill(w, now);
        }
        let w = w.clone();
        drop(db);
        self.inner.emit(Event::WorkflowChanged(w));
        true
    }
}
