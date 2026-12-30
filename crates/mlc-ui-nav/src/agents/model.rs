//! Stable ordering, filters and section boundaries. No view state.
use crate::swarms;
use crate::status::{AgentActivity, agent_state_long, provider_label};
use mlc_protocol::workflow::WorkflowId;
use mlc_protocol::*;
use mlc_ui_state::StoreState;
use std::{
    cell::RefCell,
    cmp::{Ordering, Reverse},
    collections::{HashMap, HashSet},
};
/// Which agents the panel lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AgentScope {
    /// Agents of the selected project (all when nothing is selected).
    #[default]
    Project,
    Pinned(CategoryId),
    All,
}

/// Panel order: waiting for a human, failed, busy, idle, stopped.
pub fn activity_rank(a: AgentActivity) -> u8 {
    match a {
        AgentActivity::Waiting => 0,
        AgentActivity::Error => 1,
        AgentActivity::Busy => 2,
        AgentActivity::Idle => 3,
        AgentActivity::Stopped => 4,
    }
}

/// Agents shown for `scope`, in panel order (stable by creation within a rank).
pub fn agents_for_panel(state: &StoreState, scope: AgentScope) -> Vec<&AgentInfo> {
    panel_agents(state, scope, "", AgentFilter::All, AgentSort::Activity, &requests(state))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum AgentFilter {
    All,
    Live,
    Review,
    Stopped,
    /// Agents that were let go (`meta.fired`). Every other filter leaves them out.
    Fired,
}

impl AgentFilter {
    const ALL: [AgentFilter; 5] = [Self::All, Self::Live, Self::Review, Self::Stopped, Self::Fired];

    /// Name in the saved state.
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Live => "live",
            Self::Review => "review",
            Self::Stopped => "stopped",
            Self::Fired => "fired",
        }
    }

    pub(super) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.key() == key)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentSort {
    Activity,
    Newest,
    Name,
}

impl AgentSort {
    /// Name in the saved state.
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Newest => "newest",
            Self::Name => "name",
        }
    }

    pub(super) fn from_key(key: &str) -> Option<Self> {
        [Self::Activity, Self::Newest, Self::Name].into_iter().find(|s| s.key() == key)
    }
}

pub(super) type Requests<'a> = HashMap<AgentId, Vec<&'a PermissionRequest>>;

pub(super) fn requests(state: &StoreState) -> Requests<'_> {
    let mut by_agent = HashMap::new();
    // The same request asked again by one agent is one card (the gate joins them): show the oldest.
    let mut seen = std::collections::HashSet::new();
    for p in state.pending_permissions(None) {
        if !seen.insert(p.ask()) {
            continue;
        }
        by_agent.entry(p.agent).or_insert_with(Vec::new).push(p);
    }
    by_agent
}

pub(super) fn project(state: &StoreState, scope: AgentScope) -> Option<CategoryId> {
    match scope {
        AgentScope::All => None,
        AgentScope::Pinned(id) => Some(id),
        AgentScope::Project => state
            .selected_room
            .and_then(|r| state.category_of_room(r))
            .or(state.selected_category),
    }
}

pub(super) fn panel_agents<'a>(
    state: &'a StoreState,
    scope: AgentScope,
    query: &str,
    filter: AgentFilter,
    sort: AgentSort,
    pending: &Requests<'_>,
) -> Vec<&'a AgentInfo> {
    let cat = project(state, scope);
    let query = query.to_lowercase();
    let terms: Vec<_> = query.split_whitespace().collect();
    let activity = |a: &AgentInfo| presence(a, pending);
    let matched: Vec<&AgentInfo> = state
        .agents
        .values()
        .filter(|a| cat.is_none_or(|id| id == a.category))
        .filter(|a| (filter == AgentFilter::Fired) == a.meta.fired.is_some())
        .filter(|a| match filter {
            AgentFilter::All | AgentFilter::Fired => true,
            AgentFilter::Live => AgentActivity::of(&a.state).is_live(),
            AgentFilter::Review => matches!(activity(a), AgentActivity::Waiting | AgentActivity::Error),
            AgentFilter::Stopped => !AgentActivity::of(&a.state).is_live(),
        })
        .filter(|a| {
            if terms.is_empty() {
                return true;
            }
            let project = state.category(a.category).map(|p| p.name.as_str()).unwrap_or_default();
            let channel = state.channel(a.room.channel).map(|ch| ch.name.as_str()).unwrap_or_default();
            let title = a
                .room
                .thread
                .and_then(|id| state.thread(a.room.channel, id))
                .map(|t| t.title.as_str())
                .unwrap_or_default();
            let model = model_label(state, a);
            let text = format!(
                "{} {} {} {model} {} {project} #{channel} {title} {}",
                a.spec.name,
                provider_label(&a.spec.provider),
                a.spec.model,
                a.branch,
                agent_state_long(&a.state)
            )
            .to_lowercase();
            // An explicit mention must not match another agent's branch or model.
            terms.iter().all(|term| {
                if let Some(name) = term.strip_prefix('@') {
                    a.spec.name.to_lowercase().contains(name)
                } else if let Some(room) = term.strip_prefix('#') {
                    channel.to_lowercase().contains(room)
                } else {
                    text.contains(*term)
                }
            })
        })
        .collect();
    arrange(with_parents(state, matched, cat), sort, &activity)
}

/// A match keeps the agents that spawned it (as far as they are in scope), so a child is never shown without its
/// context. The parents are listed even when they do not match the search or the filter themselves.
fn with_parents<'a>(state: &'a StoreState, mut agents: Vec<&'a AgentInfo>, cat: Option<CategoryId>) -> Vec<&'a AgentInfo> {
    let mut listed: HashSet<AgentId> = agents.iter().map(|a| a.id).collect();
    // A parent chain may be cyclic in damaged data: the set stops it, the cursor walks only what is new.
    for i in 0..agents.len() {
        let mut cursor = agents.get(i).and_then(|a| a.meta.parent);
        while let Some(parent) = cursor {
            let Some(p) = state.agents.get(&parent).filter(|p| cat.is_none_or(|id| id == p.category)) else {
                break;
            };
            if !listed.insert(p.id) {
                break;
            }
            agents.push(p);
            cursor = p.meta.parent;
        }
    }
    agents
}

/// Roots in sort order, each followed by its descendants (siblings in the same sort). Nothing is dropped: agents
/// whose parent is not listed are roots, and members of a parent cycle are broken open at the first in sort order.
fn arrange<'a>(
    agents: Vec<&'a AgentInfo>,
    sort: AgentSort,
    activity: &dyn Fn(&AgentInfo) -> AgentActivity,
) -> Vec<&'a AgentInfo> {
    let n = agents.len();
    let (parent, own) = (parents(&agents), agents.iter().map(|a| activity_rank(activity(a))).collect::<Vec<_>>());
    // A top-level agent ranks as the most urgent of its family: a child waiting for approval must not hide
    // under an idle parent in the "Available" group.
    let mut best = own.clone();
    for (i, rank) in own.iter().enumerate() {
        for p in ancestors(&parent, i) {
            best[p] = best[p].min(*rank);
        }
    }
    let names: Vec<String> = match sort {
        AgentSort::Name => agents.iter().map(|a| a.spec.name.to_lowercase()).collect(),
        _ => Vec::new(),
    };
    let cmp = |i: usize, j: usize| -> Ordering {
        let (a, b) = (agents[i], agents[j]);
        match sort {
            AgentSort::Activity => {
                let rank = |k: usize| if parent[k].is_none() { best[k] } else { own[k] };
                rank(i).cmp(&rank(j)).then(a.created_ms.cmp(&b.created_ms)).then(a.id.cmp(&b.id))
            }
            AgentSort::Newest => Reverse(a.created_ms).cmp(&Reverse(b.created_ms)).then(a.id.cmp(&b.id)),
            AgentSort::Name => names[i].cmp(&names[j]).then(a.id.cmp(&b.id)),
        }
    };
    let mut children = vec![Vec::new(); n];
    let mut roots = Vec::new();
    for (i, p) in parent.iter().enumerate() {
        match p {
            Some(p) => children[*p].push(i),
            None => roots.push(i),
        }
    }
    roots.sort_by(|a, b| cmp(*a, *b));
    for kids in &mut children {
        kids.sort_by(|a, b| cmp(*a, *b));
    }
    // The agents of one workflow stand together, where the first of them in the sort order is.
    together(&agents, &mut roots);
    for kids in &mut children {
        together(&agents, kids);
    }
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    // Cycle members have a parent but are unreachable from any root: they come last, in sort order.
    let mut stray: Vec<usize> = (0..n).filter(|i| parent[*i].is_some()).collect();
    stray.sort_by(|a, b| cmp(*a, *b));
    for root in roots.into_iter().chain(stray) {
        // Explicit stack: a long chain of children must not be able to overflow the call stack.
        let mut stack = vec![root];
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            order.push(agents[i]);
            stack.extend(children[i].iter().rev());
        }
    }
    order
}

/// Move the agents of a workflow up to the first of them; all others keep their order.
fn together(agents: &[&AgentInfo], list: &mut [usize]) {
    if list.iter().all(|i| swarms::of(agents[*i]).is_none()) {
        return;
    }
    let mut first: HashMap<&str, usize> = HashMap::new();
    list.sort_by_cached_key({
        let mut at = 0;
        move |i| {
            at += 1;
            swarms::of(agents[*i]).map_or(at, |id| *first.entry(id).or_insert(at))
        }
    });
}

/// Index of each agent's parent within `agents`; `None` for top-level agents and for orphans.
fn parents(agents: &[&AgentInfo]) -> Vec<Option<usize>> {
    let index: HashMap<AgentId, usize> = agents.iter().enumerate().map(|(i, a)| (a.id, i)).collect();
    agents
        .iter()
        .enumerate()
        .map(|(i, a)| a.meta.parent.and_then(|p| index.get(&p).copied()).filter(|p| *p != i))
        .collect()
}

/// The agents above `i`, nearest first. Bounded, so a cycle ends the walk.
fn ancestors(parent: &[Option<usize>], i: usize) -> impl Iterator<Item = usize> + '_ {
    std::iter::successors(parent.get(i).copied().flatten(), move |p| parent.get(*p).copied().flatten()).take(parent.len())
}

/// "spawned by @name" for an agent another agent created, whether or not that agent is listed.
pub(super) fn spawned_by(state: &StoreState, a: &AgentInfo) -> Option<String> {
    let parent = a.meta.parent?;
    Some(match state.agents.get(&parent) {
        Some(p) => format!("spawned by @{}", p.spec.name),
        None => "spawned by an unknown agent".into(),
    })
}

thread_local! {
    /// Parents whose children are folded away. One set for every agents panel (the interface runs on one
    /// thread): folding a parent in one panel folds it in the other, which is what people expect of an agent.
    static COLLAPSED: RefCell<HashSet<AgentId>> = RefCell::new(HashSet::new());
}

thread_local! {
    /// Workflows whose agents are listed (folded otherwise), like [`COLLAPSED`] for every panel.
    static OPEN_SWARMS: RefCell<HashSet<WorkflowId>> = RefCell::new(HashSet::new());
}

pub(super) fn toggle_swarm(id: &str) {
    OPEN_SWARMS.with(|c| {
        let mut set = c.borrow_mut();
        if !set.remove(id) {
            set.insert(id.to_string());
        }
    })
}

pub(super) fn collapsed_ids() -> HashSet<AgentId> {
    COLLAPSED.with(|c| c.borrow().clone())
}

/// Folds or unfolds the children of `id`; returns whether they are folded now.
pub(super) fn toggle_collapsed(id: AgentId) -> bool {
    COLLAPSED.with(|c| {
        let mut set = c.borrow_mut();
        let folded = set.insert(id);
        if !folded {
            set.remove(&id);
        }
        folded
    })
}

/// One-line summary of what a permission request is about.
pub fn permission_summary(subject: &PermissionSubject) -> String {
    match &subject.shown() {
        PermissionSubject::Command { command, .. } => format!("$ {command}"),
        PermissionSubject::WriteOutside { path } => format!("write {}", path.display()),
        PermissionSubject::Network { host } => format!("network access to {host}"),
        PermissionSubject::Tool { name, input } if name == "merge_branch" => format!("merge {}", mlc_protocol::merge::merge_branch_line(input)),
        PermissionSubject::Tool { name, .. } => format!("use tool {name}"),
    }
}

pub(super) fn model_label<'a>(state: &'a StoreState, a: &'a AgentInfo) -> &'a str {
    state
        .models
        .iter()
        .find(|m| m.provider == a.spec.provider && m.id == a.spec.model)
        .map(|m| m.display_name.as_str())
        .unwrap_or(&a.spec.model)
}

pub(super) fn permission_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Read only",
        PermissionMode::WorkspaceWrite => "Workspace write",
        PermissionMode::FullAuto => "Full auto",
    }
}

/// What an agent's dot says: waiting while it asks for a permission or is on hold.
fn presence(agent: &AgentInfo, pending: &Requests<'_>) -> AgentActivity {
    if pending.contains_key(&agent.id) {
        AgentActivity::Waiting
    } else {
        AgentActivity::of_agent(agent)
    }
}

/// What an agent has spawned (all generations) among the listed agents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Descendants {
    pub total: usize,
    pub working: usize,
    /// Waiting for approval or failed: shown even while the children are folded.
    pub attention: usize,
}

/// The row the agents of one workflow are folded into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SwarmRow {
    pub id: WorkflowId,
    /// "csv-reports: 23 agents, 18 at work", of the agents the panel lists.
    pub label: String,
    pub working: bool,
    pub open: bool,
}

/// One item of the drawn list. The headings are items of their own, so that a row that comes to lead its group, or stops
/// doing so, does not move under the reader.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Item {
    Heading(&'static str),
    Agent(AgentId),
    Swarm(WorkflowId),
}

/// The items `rows` are drawn as, each with the index of its row (for a heading, of the first row under it).
pub(super) fn items(rows: &[PanelRow], sort: AgentSort) -> Vec<(Item, usize)> {
    let mut items = Vec::with_capacity(rows.len() + 4);
    for (ix, row) in rows.iter().enumerate() {
        if let Some((title, _)) = row.section.filter(|_| sort == AgentSort::Activity) {
            items.push((Item::Heading(title), ix));
        }
        items.push((row.swarm.as_ref().map_or(Item::Agent(row.id), |swarm| Item::Swarm(swarm.id.clone())), ix));
    }
    items
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PanelRow {
    /// For a [`SwarmRow`]: the first agent of the workflow.
    pub id: AgentId,
    pub swarm: Option<SwarmRow>,
    pub activity: AgentActivity,
    pub requests: Vec<PermissionId>,
    /// A heading belongs to the first row in its group, so keyboard indices always refer to an agent.
    pub section: Option<(&'static str, usize)>,
    /// Generations below a top-level row; orphans (parent not listed) are top level.
    pub depth: usize,
    /// The activity the group heading is about: for a top-level row, the most urgent of its family.
    pub group: AgentActivity,
    /// Someone in the family asks for an approval (a Waiting family may only be on hold, for a limit or a cap).
    pub asks: bool,
    pub descendants: Descendants,
    /// The children of this row exist but are folded away.
    pub collapsed: bool,
}

impl PanelRow {
    /// Rows for `agents` (in the order `panel_agents` returns them) with the parents folded in the panels. The agents of a
    /// workflow are one row until it is opened; `searching` lists what was found instead.
    pub fn collect(state: &StoreState, agents: &[&AgentInfo], pending: &Requests<'_>, sort: AgentSort, searching: bool) -> Vec<Self> {
        let open = OPEN_SWARMS.with(|c| c.borrow().clone());
        Self::collect_folded(agents, pending, sort, &collapsed_ids(), (!searching).then_some((state, &open)))
    }

    #[cfg(test)]
    pub fn collect_with(agents: &[&AgentInfo], pending: &Requests<'_>, sort: AgentSort, collapsed: &HashSet<AgentId>) -> Vec<Self> {
        Self::collect_folded(agents, pending, sort, collapsed, None)
    }

    /// The same place in the list (it stays under the cursor).
    pub fn is(&self, other: &Self) -> bool {
        match (&self.swarm, &other.swarm) {
            (None, None) => self.id == other.id,
            (Some(a), Some(b)) => a.id == b.id,
            _ => false,
        }
    }

    /// `swarms`: the store and the workflows that are open; `None` lists every agent by itself.
    pub fn collect_folded(
        agents: &[&AgentInfo],
        pending: &Requests<'_>,
        sort: AgentSort,
        collapsed: &HashSet<AgentId>,
        swarms: Option<(&StoreState, &HashSet<WorkflowId>)>,
    ) -> Vec<Self> {
        let n = agents.len();
        let parent = parents(agents);
        let activity: Vec<_> = agents.iter().map(|a| presence(a, pending)).collect();
        let mut best = activity.clone();
        let mut below = vec![Descendants::default(); n];
        for (i, act) in activity.iter().enumerate() {
            for p in ancestors(&parent, i) {
                let d = &mut below[p];
                d.total += 1;
                d.working += usize::from(*act == AgentActivity::Busy);
                d.attention += usize::from(matches!(act, AgentActivity::Waiting | AgentActivity::Error));
                if activity_rank(*act) < activity_rank(best[p]) {
                    best[p] = *act;
                }
            }
        }
        // Tree order puts a parent before its children; a parent that comes later (a broken cycle) starts a family.
        let mut depth = vec![0usize; n];
        let mut group = best.clone();
        let mut hidden = vec![false; n];
        // A family asks for approval when any of its members does: the rest of the Waiting group is on hold.
        let mut asks: Vec<bool> = agents.iter().map(|a| pending.contains_key(&a.id) || matches!(a.state, AgentState::AwaitingPermission { .. })).collect();
        for i in 0..n {
            if asks[i] {
                for p in ancestors(&parent, i) {
                    asks[p] = true;
                }
            }
        }
        for i in 0..n {
            if let Some(p) = parent[i].filter(|p| *p < i) {
                depth[i] = depth[p] + 1;
                group[i] = group[p];
                asks[i] = asks[p];
                hidden[i] = hidden[p] || collapsed.contains(&agents[p].id);
            }
        }
        // Runs of agents of one workflow with the same parent (`together` made them so): one row above each.
        let mut folds: Vec<Option<SwarmRow>> = vec![None; n];
        if let Some((state, open)) = swarms {
            let mut runs: HashMap<(&str, Option<usize>), Vec<usize>> = HashMap::new();
            for (i, a) in agents.iter().enumerate() {
                if let Some(id) = swarms::of(a) {
                    runs.entry((id, parent[i])).or_default().push(i);
                }
            }
            for ((id, _), run) in runs {
                let (first, is_open) = (run[0], open.contains(id));
                let working = run.iter().filter(|i| activity[**i] == AgentActivity::Busy).count();
                let label = swarms::label(&swarms::name(state, id), run.len(), working);
                if !hidden[first] {
                    folds[first] = Some(SwarmRow { id: id.to_string(), label, working: working > 0, open: is_open });
                }
                let asked = run.iter().any(|i| asks[*i]);
                for i in run {
                    depth[i] += 1;
                    // Without a parent in the list they are a family of their own.
                    (group[i], asks[i]) = (group[first], asked);
                    hidden[i] |= !is_open && !pending.contains_key(&agents[i].id) && !swarms::stays_visible(state, agents[i].room);
                }
            }
        }
        let mut rows: Vec<_> = (0..n)
            .flat_map(|i| [folds[i].take().map(|f| (i, Some(f))), (!hidden[i]).then_some((i, None))])
            .flatten()
            .map(|(i, swarm)| {
                let a = agents[i];
                if let Some(swarm) = swarm {
                    return PanelRow {
                        id: a.id,
                        swarm: Some(swarm),
                        activity: activity[i],
                        requests: Vec::new(),
                        section: None,
                        depth: depth[i] - 1,
                        group: group[i],
                        asks: asks[i],
                        descendants: Descendants::default(),
                        collapsed: false,
                    };
                }
                PanelRow {
                    id: a.id,
                    swarm: None,
                    activity: activity[i],
                    requests: pending.get(&a.id).into_iter().flatten().map(|p| p.id).collect(),
                    section: None,
                    depth: depth[i],
                    group: group[i],
                    asks: asks[i],
                    descendants: below[i],
                    collapsed: below[i].total > 0 && collapsed.contains(&a.id),
                }
            })
            .collect();
        // Alphabetical and chronological sort must preserve one uninterrupted sequence.
        if sort != AgentSort::Activity {
            let count = rows.len();
            if let Some(first) = rows.first_mut() {
                first.section = Some(("Agents", count));
            }
            return rows;
        }
        // Children stay with their parent, so the groups are those of the top-level agents.
        for group in rows.chunk_by_mut(|a, b| a.group == b.group) {
            let title = match group[0].group {
                AgentActivity::Waiting if group.iter().any(|r| r.asks) => "Needs approval",
                // On hold only: for a limit's reset, the owner or a raised cap.
                AgentActivity::Waiting => "Waiting",
                AgentActivity::Error => "Failed",
                AgentActivity::Busy => "Working",
                AgentActivity::Idle => "Available",
                AgentActivity::Stopped => "Stopped",
            };
            group[0].section = Some((title, group.len()));
        }
        rows
    }
}

pub(super) fn next_index(key: &str, command: bool, editing: bool, index: usize, len: usize) -> Option<usize> {
    let end = len.checked_sub(1)?;
    Some(match (command, key) {
        (false, "up") if index == 0 => end,
        (false, "up") => index - 1,
        (false, "down") => (index + 1) % len,
        (false, "pageup") => index.saturating_sub(6),
        (false, "pagedown") => (index + 6).min(end),
        (_, "home") if command || !editing => 0,
        (_, "end") if command || !editing => end,
        _ => return None,
    })
}

#[cfg(test)]
mod family_tests {
    use super::*;
    use crate::tree::tests::fixture;

    struct Family {
        f: crate::tree::tests::Fixture,
    }

    impl Family {
        fn new() -> Self {
            let mut f = fixture();
            // Atlas is created at 5; keep it Idle so it is not "working" by itself.
            f.state.agents.get_mut(&f.agent).unwrap().state = AgentState::Idle;
            Family { f }
        }
        fn add(&mut self, name: &str, parent: Option<AgentId>, state: AgentState, created: u64) -> AgentId {
            let mut a = self.f.state.agents[&self.f.agent].clone();
            a.id = AgentId::new();
            a.spec.name = name.into();
            a.state = state;
            a.created_ms = created;
            a.meta.parent = parent;
            a.meta.depth = u8::from(parent.is_some());
            let id = a.id;
            self.f.state.upsert_agent(a);
            id
        }
        fn names(&self, query: &str, filter: AgentFilter, sort: AgentSort) -> Vec<String> {
            let pending = requests(&self.f.state);
            panel_agents(&self.f.state, AgentScope::All, query, filter, sort, &pending)
                .into_iter()
                .map(|a| a.spec.name.clone())
                .collect()
        }
        fn rows(&self, sort: AgentSort, collapsed: &[AgentId]) -> Vec<(String, usize)> {
            let pending = requests(&self.f.state);
            let agents = panel_agents(&self.f.state, AgentScope::All, "", AgentFilter::All, sort, &pending);
            PanelRow::collect_with(&agents, &pending, sort, &collapsed.iter().copied().collect())
                .into_iter()
                .map(|r| (self.f.state.agents[&r.id].spec.name.clone(), r.depth))
                .collect()
        }
    }

    fn row(name: &str, depth: usize) -> (String, usize) {
        (name.into(), depth)
    }

    #[test]
    fn children_follow_their_parent_in_the_sort_order_of_their_siblings() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let zed = fam.add("Zed", None, AgentState::Idle, 6);
        // Created out of order, named out of order.
        let c2 = fam.add("Cobalt", Some(atlas), AgentState::Idle, 9);
        let c1 = fam.add("Beryl", Some(atlas), AgentState::Idle, 8);
        fam.add("Deep", Some(c1), AgentState::Idle, 10);
        fam.add("Zinc", Some(zed), AgentState::Idle, 7);
        let _ = c2;
        assert_eq!(
            fam.rows(AgentSort::Name, &[]),
            vec![
                row("Atlas", 0),
                row("Beryl", 1),
                row("Deep", 2),
                row("Cobalt", 1),
                row("Zed", 0),
                row("Zinc", 1)
            ]
        );
        assert_eq!(
            fam.names("", AgentFilter::All, AgentSort::Newest),
            // Newest root first; inside Atlas the newest child first.
            vec!["Zed", "Zinc", "Atlas", "Cobalt", "Beryl", "Deep"]
        );
    }

    #[test]
    fn folding_a_parent_hides_every_generation_below_it() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let kid = fam.add("Beryl", Some(atlas), AgentState::Thinking, 8);
        fam.add("Deep", Some(kid), AgentState::Thinking, 9);
        fam.add("Other", None, AgentState::Idle, 20);
        assert_eq!(fam.rows(AgentSort::Name, &[atlas]), vec![row("Atlas", 0), row("Other", 0)]);
        // Folding only the child keeps the parent's other lines.
        assert_eq!(
            fam.rows(AgentSort::Name, &[kid]),
            vec![row("Atlas", 0), row("Beryl", 1), row("Other", 0)]
        );
        let pending = requests(&fam.f.state);
        let agents = panel_agents(&fam.f.state, AgentScope::All, "", AgentFilter::All, AgentSort::Name, &pending);
        let rows = PanelRow::collect_with(&agents, &pending, AgentSort::Name, &HashSet::from([atlas]));
        assert!(rows[0].collapsed);
        assert_eq!(rows[0].descendants, Descendants { total: 2, working: 2, attention: 0 });
        // The heading counts what is listed, so keyboard "n / m" stays true.
        assert_eq!(rows[0].section, Some(("Agents", 2)));
        // A leaf that is "folded" has nothing to fold.
        let rows = PanelRow::collect_with(&agents, &pending, AgentSort::Name, &HashSet::from([kid, atlas]));
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn a_matching_child_keeps_its_parents_visible() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let kid = fam.add("Beryl", Some(atlas), AgentState::Stopped, 8);
        fam.add("Deep", Some(kid), AgentState::Thinking, 9);
        fam.add("Sibling", Some(atlas), AgentState::Idle, 10);
        fam.add("Loner", None, AgentState::Idle, 11);
        // The search matches the grandchild only: both ancestors come along, nothing else does.
        assert_eq!(fam.names("deep", AgentFilter::All, AgentSort::Name), vec!["Atlas", "Beryl", "Deep"]);
        // The filter matches the grandchild only (Live): same.
        assert_eq!(fam.names("@deep", AgentFilter::Review, AgentSort::Name), Vec::<String>::new());
        assert_eq!(
            fam.names("", AgentFilter::Stopped, AgentSort::Name),
            vec!["Atlas", "Beryl"],
            "a stopped child is shown under its parent although the parent is not stopped"
        );
    }

    /// Each line of the tree ends at the last one it leads to.
    #[test]
    fn lines_lead_from_a_parent_to_its_last_child() {
        let row = |depth| PanelRow {
            id: AgentId::new(),
            swarm: None,
            activity: AgentActivity::Idle,
            requests: Vec::new(),
            section: None,
            depth,
            group: AgentActivity::Idle,
            asks: false,
            descendants: Descendants::default(),
            collapsed: false,
        };
        let rows: Vec<_> = [0, 1, 2, 2, 1, 0, 1].map(row).into();
        let lines: Vec<_> = (0..rows.len()).map(|ix| super::super::row::branches(&rows, ix)).collect();
        assert_eq!(
            lines,
            vec![
                (vec![], true),
                (vec![true], true),
                (vec![true, true], false),
                (vec![true, false], false),
                (vec![false], false),
                (vec![], true),
                (vec![false], false),
            ]
        );
    }

    #[test]
    fn orphans_are_top_level_and_say_who_spawned_them() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let kid = fam.add("Beryl", Some(atlas), AgentState::Idle, 8);
        // The parent lives in another project: out of scope when only the other project is listed.
        let other = fam.f.cat_b;
        fam.f.state.agents.get_mut(&kid).unwrap().category = other;
        let pending = requests(&fam.f.state);
        let listed = panel_agents(&fam.f.state, AgentScope::Pinned(other), "", AgentFilter::All, AgentSort::Name, &pending);
        let rows = PanelRow::collect_with(&listed, &pending, AgentSort::Name, &HashSet::new());
        assert_eq!(rows.iter().map(|r| (r.id, r.depth)).collect::<Vec<_>>(), vec![(kid, 0)]);
        assert_eq!(spawned_by(&fam.f.state, &fam.f.state.agents[&kid]).as_deref(), Some("spawned by @Atlas"));
        // A parent the store has never heard of.
        let ghost = fam.add("Ghost child", Some(AgentId::new()), AgentState::Idle, 12);
        assert_eq!(
            spawned_by(&fam.f.state, &fam.f.state.agents[&ghost]).as_deref(),
            Some("spawned by an unknown agent")
        );
        assert_eq!(spawned_by(&fam.f.state, &fam.f.state.agents[&atlas]), None);
        assert_eq!(fam.rows(AgentSort::Name, &[]).iter().filter(|r| r.0 == "Ghost child").map(|r| r.1).collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn a_child_that_needs_approval_surfaces_its_family_even_when_folded() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let kid = fam.add("Beryl", Some(atlas), AgentState::Idle, 8);
        fam.add("Quiet", None, AgentState::Idle, 2);
        let perm = PermissionRequest {
            id: PermissionId::new(),
            agent: kid,
            category: fam.f.cat_a,
            subject: PermissionSubject::Network { host: "x.ai".into() },
            reason: "r".into(),
            signature: "s".into(),
            resolution: PermissionResolution::Pending,
            created_ms: 1,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        fam.f.state.set_permissions(None, vec![perm]);
        let pending = requests(&fam.f.state);
        let agents = panel_agents(&fam.f.state, AgentScope::All, "", AgentFilter::All, AgentSort::Activity, &pending);
        let rows = PanelRow::collect_with(&agents, &pending, AgentSort::Activity, &HashSet::from([atlas]));
        // Atlas is idle but its family comes first, under the heading that says why.
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![atlas, agents[2].id]);
        assert_eq!(rows[0].activity, AgentActivity::Idle);
        assert_eq!(rows[0].section, Some(("Needs approval", 1)));
        assert_eq!(rows[0].descendants.attention, 1);
        assert_eq!(rows[1].section, Some(("Available", 1)));
    }

    #[test]
    fn a_held_agent_waits_under_its_own_heading() {
        let mut fam = Family::new();
        let held = fam.add("Held", None, AgentState::Idle, 8);
        fam.add("Free", None, AgentState::Idle, 9);
        fam.f.state.agents.get_mut(&held).unwrap().meta.hold = Some(mlc_protocol::usage::UsageHold::new(
            ProviderId::ClaudeCode,
            mlc_protocol::usage::SUBSCRIPTION,
            mlc_protocol::usage::HoldReason::LimitReached,
            1,
        ));
        let pending = requests(&fam.f.state);
        let agents = panel_agents(&fam.f.state, AgentScope::All, "", AgentFilter::All, AgentSort::Activity, &pending);
        let rows = PanelRow::collect_with(&agents, &pending, AgentSort::Activity, &HashSet::new());
        // Not "Available" (it does not take work now) and not "Needs approval" (nobody asks for one).
        assert_eq!(rows[0].id, held);
        assert_eq!((rows[0].activity, rows[0].section), (AgentActivity::Waiting, Some(("Waiting", 1))));
        assert_eq!(rows[1].section, Some(("Available", 2)), "Atlas and Free");
        assert_eq!(fam.names("", AgentFilter::Review, AgentSort::Name), vec!["Held"], "it needs a look");
        // Next to an agent asking for approval, the group says what is most urgent.
        let kid = fam.add("Asker", None, AgentState::AwaitingPermission { request: PermissionId::new() }, 10);
        let pending = requests(&fam.f.state);
        let agents = panel_agents(&fam.f.state, AgentScope::All, "", AgentFilter::All, AgentSort::Activity, &pending);
        let rows = PanelRow::collect_with(&agents, &pending, AgentSort::Activity, &HashSet::new());
        assert!(rows.iter().take(2).any(|r| r.id == kid));
        assert_eq!(rows[0].section, Some(("Needs approval", 2)));
    }

    #[test]
    fn a_parent_cycle_in_damaged_data_loses_nobody() {
        let mut fam = Family::new();
        let a = fam.add("A", None, AgentState::Idle, 1);
        let b = fam.add("B", Some(a), AgentState::Idle, 2);
        fam.f.state.agents.get_mut(&a).unwrap().meta.parent = Some(b);
        // A lone agent that is its own parent is simply a top-level agent.
        let me = fam.add("Me", None, AgentState::Idle, 3);
        fam.f.state.agents.get_mut(&me).unwrap().meta.parent = Some(me);
        let mut names = fam.names("", AgentFilter::All, AgentSort::Name);
        names.sort();
        assert_eq!(names, vec!["A", "Atlas", "B", "Me"]);
        assert_eq!(fam.rows(AgentSort::Name, &[]).len(), 4);
    }

    #[test]
    fn fired_agents_appear_only_under_the_fired_filter_and_bring_their_parent() {
        let mut fam = Family::new();
        let atlas = fam.f.agent;
        let kid = fam.add("Beryl", Some(atlas), AgentState::Stopped, 8);
        fam.f.state.agents.get_mut(&kid).unwrap().meta.fired = Some(Fired {
            reason: "slow".into(),
            by: None,
            ms: 1,
        });
        for filter in [AgentFilter::All, AgentFilter::Stopped] {
            assert!(!fam.names("", filter, AgentSort::Name).contains(&"Beryl".to_string()));
        }
        assert_eq!(fam.names("", AgentFilter::Fired, AgentSort::Name), vec!["Atlas", "Beryl"]);
        assert_eq!(AgentFilter::from_key("fired"), Some(AgentFilter::Fired));
    }
}
