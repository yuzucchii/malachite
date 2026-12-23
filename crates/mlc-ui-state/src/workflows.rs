//! Workflows in the store: phases (waves) of focused agents (`mlc_protocol::workflow`, docs/specs/pragma-engine.md §12).
//! **Owner: package U1.**
//!
//! `StoreState::workflows` holds what `Event::WorkflowChanged` pushed and what a `ListWorkflows` answer replaced (asked
//! on every connect, so a card survives a reconnect). Like the key actions, `start_workflow`, `steer_workflow` and
//! `cancel_workflow` are quiet: a refusal is returned as text for the caller to show where it asked.

use crate::state::StoreState;
use crate::store::{AppStore, unexpected};
use gpui::{Context, Task};
use mlc_protocol::workflow::TaskStatus;
use mlc_protocol::workflow::steer::WorkflowAction;
use mlc_protocol::{AgentId, CategoryId, Request, Response, WorkflowId, WorkflowSpec, WorkflowStatus};

/// Workflows kept in the store; past this the oldest finished ones are dropped (the daemon still has them).
const MAX_KEPT: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkflowsState {
    /// Newest first.
    pub list: Vec<WorkflowStatus>,
    /// `ListWorkflows` was answered at least once on this connection.
    pub loaded: bool,
    /// Moves with every change of the list ([`StoreState::meta_revision`] does not: a swarm reports often).
    pub revision: u64,
}

impl StoreState {
    /// Replace the list with a `ListWorkflows` answer. True when it changed what is shown.
    pub fn set_workflows(&mut self, mut list: Vec<WorkflowStatus>) -> bool {
        sort_and_trim(&mut list);
        if self.workflows.loaded && self.workflows.list == list {
            return false;
        }
        self.workflows.list = list;
        self.workflows.loaded = true;
        self.workflows_changed();
        true
    }

    /// Apply `Event::WorkflowChanged`. True when it changed what is shown.
    pub fn upsert_workflow(&mut self, w: WorkflowStatus) -> bool {
        match self.workflows.list.iter_mut().find(|x| x.id == w.id) {
            Some(x) if *x == w => return false,
            Some(x) => *x = w,
            None => {
                self.workflows.list.push(w);
                sort_and_trim(&mut self.workflows.list);
            }
        }
        self.workflows_changed();
        true
    }

    fn workflows_changed(&mut self) {
        self.workflows.revision += 1;
        self.touch();
    }

    pub fn workflow(&self, id: &str) -> Option<&WorkflowStatus> { self.workflows.list.iter().find(|w| w.id == id) }

    /// The workflow `agent` runs now (an agent runs one at a time).
    pub fn running_workflow(&self, agent: AgentId) -> Option<&WorkflowStatus> {
        self.workflows.list.iter().find(|w| w.owner == Some(agent) && !w.state.is_finished())
    }

    /// The running workflow that `agent` works for, and its task there.
    pub fn works_for(&self, agent: AgentId) -> Option<(&WorkflowStatus, &TaskStatus)> {
        self.workflows.list.iter().filter(|w| !w.state.is_finished()).find_map(|w| w.tasks().find(|t| t.agent == Some(agent)).map(|t| (w, t)))
    }

    /// The workflows of one project, newest first.
    pub fn workflows_of(&self, category: CategoryId) -> impl Iterator<Item = &WorkflowStatus> {
        self.workflows.list.iter().filter(move |w| w.category == category)
    }
}

fn sort_and_trim(list: &mut Vec<WorkflowStatus>) {
    list.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| b.id.cmp(&a.id)));
    while list.len() > MAX_KEPT {
        match list.iter().rposition(|w| w.state.is_finished()) {
            Some(i) => {
                list.remove(i);
            }
            // Everything left is running: keep them all rather than hide live work.
            None => break,
        }
    }
}

impl AppStore {
    /// Start a workflow run by `owner` (an agent on Pragma) in its project; the answer is its first status, later changes
    /// arrive as events.
    pub fn start_workflow(&mut self, category: CategoryId, owner: AgentId, spec: WorkflowSpec, cx: &mut Context<Self>) -> Task<Result<WorkflowStatus, String>> {
        let call = self.source.call(Request::StartWorkflow { category, spec, owner: Some(owner) });
        cx.spawn(async move |this, cx| {
            let w = match call.await? {
                Response::Workflow(w) => w,
                other => return Err(unexpected(other)),
            };
            let _ = this.update(cx, |s, cx| {
                // The event may have come first, with more done.
                if s.state.workflow(&w.id).is_none() && s.state.upsert_workflow(w.clone()) {
                    cx.notify();
                }
            });
            Ok(w)
        })
    }

    /// Pause, resume or limit a running workflow, or say what becomes of its tasks. The new status is an event.
    pub fn steer_workflow(&mut self, id: WorkflowId, action: WorkflowAction, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let call = self.source.call(Request::SteerWorkflow { id, action });
        cx.spawn(async move |_, _| match call.await? {
            Response::Workflow(_) => Ok(()),
            other => Err(unexpected(other)),
        })
    }

    /// Stop a workflow: its workers stop, later phases never start, committed work stays. The new status is an event.
    pub fn cancel_workflow(&mut self, id: WorkflowId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let call = self.source.call(Request::CancelWorkflow { id });
        cx.spawn(async move |_, _| match call.await? {
            Response::Ok => Ok(()),
            other => Err(unexpected(other)),
        })
    }

    /// Ask for every workflow and replace the list (on every (re)connect; an mlcd without `pragma.v1` is not asked).
    pub fn refresh_workflows(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.can_pragma() {
            return Task::ready(Ok(()));
        }
        let call = self.source.call(Request::ListWorkflows { category: None });
        cx.spawn(async move |this, cx| {
            let list = match call.await? {
                Response::Workflows(l) => l,
                other => return Err(unexpected(other)),
            };
            let _ = this.update(cx, |s, cx| {
                if s.state.set_workflows(list) {
                    cx.notify();
                }
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{WorkflowState, WorkflowStatus};

    fn wf(id: &str, created: u64, state: WorkflowState) -> WorkflowStatus {
        WorkflowStatus { id: id.into(), name: id.into(), category: CategoryId::nil(), state, created_ms: created, ..Default::default() }
    }

    #[test]
    fn events_replace_by_id_and_keep_newest_first() {
        let mut s = StoreState::default();
        assert!(s.upsert_workflow(wf("wf_a", 1, WorkflowState::Running)));
        assert!(s.upsert_workflow(wf("wf_b", 2, WorkflowState::Running)));
        assert!(!s.upsert_workflow(wf("wf_a", 1, WorkflowState::Running)), "an identical status changes nothing");
        assert!(s.upsert_workflow(wf("wf_a", 1, WorkflowState::Done)));
        let ids: Vec<_> = s.workflows.list.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["wf_b", "wf_a"]);
        assert_eq!(s.workflow("wf_a").unwrap().state, WorkflowState::Done);
        assert_eq!(s.workflows.revision, 3, "one step per change");
    }

    #[test]
    fn the_list_is_bounded_but_never_drops_running_work() {
        let mut s = StoreState::default();
        let mut list: Vec<_> = (0..MAX_KEPT as u64 + 5).map(|i| wf(&format!("wf_{i:04}"), i, WorkflowState::Done)).collect();
        list[0].state = WorkflowState::Running; // the oldest one is still running
        assert!(s.set_workflows(list));
        assert_eq!(s.workflows.list.len(), MAX_KEPT);
        assert!(s.workflow("wf_0000").is_some(), "the oldest was running, so it stays");
        assert!(s.workflows.loaded);
    }
}
