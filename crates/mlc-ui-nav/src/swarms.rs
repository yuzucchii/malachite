//! The agents of one workflow, folded into one row (docs/specs/pragma-engine.md §12): under their orchestrator in the
//! sidebar and in the agents list, and as one group per workflow in the forum their threads are in. What the three places
//! share: who belongs together, the words of the row, and which rooms stay visible while it is folded. Pure.

use crate::status::AgentActivity;
use mlc_protocol::workflow::WorkflowId;
use mlc_protocol::{AgentId, AgentInfo, CategoryId, Room};
use mlc_ui_state::StoreState;
use std::collections::HashMap;

/// The agents of one workflow that are still on record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Swarm {
    pub id: WorkflowId,
    pub name: String,
    pub category: CategoryId,
    /// The orchestrator, while it exists.
    pub owner: Option<AgentId>,
    /// The workflow has not ended.
    pub running: bool,
    pub agents: usize,
    pub working: usize,
    /// Where they live, each once.
    pub rooms: Vec<Room>,
}

impl Swarm {
    pub fn label(&self) -> String { label(&self.name, self.agents, self.working) }
}

/// "csv-reports: 23 agents, 18 at work".
pub fn label(name: &str, agents: usize, working: usize) -> String {
    let s = if agents == 1 { "" } else { "s" };
    let work = if working > 0 { format!(", {working} at work") } else { String::new() };
    format!("{name}: {agents} agent{s}{work}")
}

/// The workflow an agent was started for.
pub fn of(agent: &AgentInfo) -> Option<&str> { agent.meta.workflow.as_ref().map(|r| r.id.as_str()) }

/// What the row calls it. mlcd keeps the last workflows; the agents of an older one are still a group.
pub fn name(state: &StoreState, id: &str) -> String { state.workflow(id).map_or_else(|| "Earlier workflow".into(), |w| w.name.clone()) }

/// Every workflow with agents on record, and which one the agent of a room works for.
#[derive(Default)]
pub struct Swarms {
    pub by_id: HashMap<WorkflowId, Swarm>,
    by_room: HashMap<Room, WorkflowId>,
    /// The running ones by the room of their orchestrator.
    by_owner: HashMap<Room, Vec<WorkflowId>>,
}

impl Swarms {
    pub fn of(state: &StoreState) -> Self {
        let mut all = Self::default();
        for a in state.agents.values() {
            let Some(id) = of(a) else { continue };
            let swarm = all.by_id.entry(id.to_string()).or_insert_with(|| {
                let w = state.workflow(id);
                Swarm {
                    id: id.to_string(),
                    name: name(state, id),
                    category: a.category,
                    owner: w.and_then(|w| w.owner).or(a.meta.parent).filter(|o| state.agents.contains_key(o)),
                    running: w.is_some_and(|w| !w.state.is_finished()),
                    agents: 0,
                    working: 0,
                    rooms: Vec::new(),
                }
            });
            // A second agent of a task may work in the room of the first.
            if all.by_room.insert(a.room, id.to_string()).is_none() {
                swarm.rooms.push(a.room);
            }
            swarm.agents += 1;
            swarm.working += usize::from(AgentActivity::of_agent(a) == AgentActivity::Busy);
        }
        for s in all.by_id.values().filter(|s| s.running) {
            if let Some(owner) = s.owner.and_then(|o| state.agents.get(&o)) {
                all.by_owner.entry(owner.room).or_default().push(s.id.clone());
            }
        }
        for ids in all.by_owner.values_mut() {
            ids.sort();
        }
        all
    }

    pub fn in_room(&self, room: Room) -> Option<&Swarm> { self.by_id.get(self.by_room.get(&room)?) }

    /// The running workflows of the agents that live in `room`.
    pub fn owned_in(&self, room: Room) -> impl Iterator<Item = &Swarm> { self.by_owner.get(&room).into_iter().flatten().filter_map(|id| self.by_id.get(id)) }
}

/// A room of a folded group that is shown all the same: it is open, it asks for something, or the owner has opened it
/// before and there is news. (Every line of an agent nobody looks at counts as unread: that alone would unfold the swarm.)
pub fn stays_visible(state: &StoreState, room: Room) -> bool {
    state.selected_room == Some(room)
        || state.room_needs_attention(room)
        || (state.rooms.contains_key(&room) && state.unread.get(&room).is_some_and(|n| *n > 0))
}

/// What is unread in those of `rooms` that a folded group does not list.
pub fn hidden_unread(state: &StoreState, rooms: impl IntoIterator<Item = Room>) -> u32 {
    rooms.into_iter().filter(|room| !stays_visible(state, *room)).filter_map(|room| state.unread.get(&room)).fold(0, |sum, n| sum.saturating_add(*n))
}

/// The row of a group for a screen reader.
pub fn spoken(label: &str, open: bool, unread: u32) -> String {
    let news = if unread > 0 { format!(", {unread} unread") } else { String::new() };
    format!("{label}{news}, {}", if open { "expanded" } else { "collapsed" })
}

/// What the groups depend on besides the navigation metadata: a workflow that is new here, or ended. (Progress of a workflow
/// does not touch [`StoreState::meta_revision`].)
pub fn signal(state: &StoreState) -> (usize, usize) {
    let list = &state.workflows.list;
    (list.len(), list.iter().filter(|w| w.state.is_finished()).count())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tree::tests::Fixture;
    use mlc_protocol::*;

    /// Give the fixture's agent (in #general) a workflow with `n` agents, each in a post of the fixture's forum.
    pub(crate) fn swarm(f: &mut Fixture, id: &str, name: &str, state: WorkflowState, n: usize) -> Vec<AgentId> {
        let used = f.state.agents.len() - 1;
        let base = f.state.agents[&f.agent].clone();
        f.state.upsert_workflow(WorkflowStatus { id: id.into(), name: name.into(), category: f.cat_a, owner: Some(f.agent), state, ..Default::default() });
        (0..n)
            .map(|i| {
                let mut a = base.clone();
                a.id = AgentId::new();
                a.spec.name = format!("{name}-{i}");
                a.room = Room::thread(f.forum, f.threads[used + i]);
                a.created_ms = 10 + (used + i) as u64;
                a.meta.parent = Some(f.agent);
                a.meta.depth = 1;
                a.meta.workflow = Some(mlc_protocol::pragma::WorkflowRole { id: id.into(), task: format!("t{i}") });
                let id = a.id;
                f.state.upsert_agent(a);
                id
            })
            .collect()
    }

    #[test]
    fn a_swarm_is_counted_in_words() {
        assert_eq!(label("csv-reports", 23, 18), "csv-reports: 23 agents, 18 at work");
        assert_eq!(label("csv-reports", 1, 0), "csv-reports: 1 agent");
        let mut f = crate::tree::tests::fixture();
        let ids = swarm(&mut f, "wf_a", "csv", WorkflowState::Running, 3);
        f.state.agents.get_mut(&ids[0]).unwrap().state = AgentState::Idle;
        let all = Swarms::of(&f.state);
        assert_eq!(all.by_id["wf_a"].label(), "csv: 3 agents, 2 at work");
        assert_eq!(all.owned_in(Room::channel(f.general)).count(), 1);
        assert_eq!(all.in_room(Room::thread(f.forum, f.threads[0])).map(|s| s.id.as_str()), Some("wf_a"));
        assert!(all.in_room(Room::channel(f.general)).is_none(), "the orchestrator is not one of its agents");
    }

    #[test]
    fn a_workflow_that_mlcd_forgot_is_still_a_group() {
        let mut f = crate::tree::tests::fixture();
        swarm(&mut f, "wf_a", "csv", WorkflowState::Done, 2);
        f.state.workflows.list.clear();
        let all = Swarms::of(&f.state);
        assert_eq!((all.by_id["wf_a"].label(), all.by_id["wf_a"].running), ("Earlier workflow: 2 agents, 2 at work".into(), false));
    }
}
