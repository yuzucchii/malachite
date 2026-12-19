//! Workflows in the store: phases (waves) of focused agents (`mlc_protocol::workflow`). **Owner: package WF4
//! (`ui-workflow`).**
//!
//! `StoreState::workflows` holds what `Event::WorkflowChanged` pushed and what a `ListWorkflows` answer replaced.
//! The state half (apply an event, replace the list, look one up) is real; the three `AppStore` actions
//! (`start_workflow`, `cancel_workflow`, `refresh_workflows`) are STUBS from the contracts package (WF0) that answer
//! an error until WF4 sends the requests. Like the key actions, they are quiet: the refusal text (a vague spec is
//! refused with what to fix) is returned for the caller to show next to the form.

use crate::state::StoreState;
use crate::store::AppStore;
use gpui::{Context, Task};
use mlc_protocol::{CategoryId, WorkflowId, WorkflowSpec, WorkflowStatus};

/// Workflows kept in the store; past this the oldest finished ones are dropped (the daemon still has them).
const MAX_KEPT: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkflowsState {
    /// Newest first.
    pub list: Vec<WorkflowStatus>,
    /// `ListWorkflows` was answered at least once on this connection.
    pub loaded: bool,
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
        self.touch();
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
        self.touch();
        true
    }

    pub fn workflow(&self, id: &str) -> Option<&WorkflowStatus> { self.workflows.list.iter().find(|w| w.id == id) }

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

const NOT_YET: &str = "Workflows are not implemented yet.";

impl AppStore {
    /// Start a workflow in a project; the answer is its first status, later changes arrive as events.
    pub fn start_workflow(&mut self, _category: CategoryId, _spec: WorkflowSpec, _cx: &mut Context<Self>) -> Task<Result<WorkflowStatus, String>> {
        Task::ready(Err(NOT_YET.into()))
    }

    pub fn cancel_workflow(&mut self, _id: WorkflowId, _cx: &mut Context<Self>) -> Task<Result<(), String>> { Task::ready(Err(NOT_YET.into())) }

    /// Ask for the workflows of one project (`None`: all) and replace the list.
    pub fn refresh_workflows(&mut self, _category: Option<CategoryId>, _cx: &mut Context<Self>) -> Task<Result<(), String>> { Task::ready(Err(NOT_YET.into())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{WorkflowState, WorkflowStatus};

    fn wf(id: &str, created: u64, state: WorkflowState) -> WorkflowStatus {
        WorkflowStatus {
            id: id.into(),
            name: id.into(),
            goal: String::new(),
            category: CategoryId::nil(),
            owner: None,
            state,
            current_phase: 0,
            phases: Vec::new(),
            created_ms: created,
            finished_ms: None,
            report: None,
        }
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
