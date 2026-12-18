//! Stable ordering, filters and section boundaries. No view state.
use crate::status::{AgentActivity, agent_state_long, provider_label};
use mlc_protocol::*;
use mlc_ui_state::StoreState;
use std::{cmp::Reverse, collections::HashMap};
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
}

impl AgentFilter {
    const ALL: [AgentFilter; 4] = [Self::All, Self::Live, Self::Review, Self::Stopped];

    /// Name in the saved state.
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Live => "live",
            Self::Review => "review",
            Self::Stopped => "stopped",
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
    for p in state.pending_permissions(None) {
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
    let mut agents: Vec<_> = state
        .agents
        .values()
        .filter(|a| cat.is_none_or(|id| id == a.category))
        .filter(|a| match filter {
            AgentFilter::All => true,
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
    match sort {
        AgentSort::Activity => agents.sort_by_key(|a| (activity_rank(activity(a)), a.created_ms, a.id)),
        AgentSort::Newest => agents.sort_by_key(|a| (Reverse(a.created_ms), a.id)),
        AgentSort::Name => agents.sort_by_cached_key(|a| (a.spec.name.to_lowercase(), a.id)),
    }
    agents
}

/// One-line summary of what a permission request is about.
pub fn permission_summary(subject: &PermissionSubject) -> String {
    match subject {
        PermissionSubject::Command { command, .. } => format!("$ {command}"),
        PermissionSubject::WriteOutside { path } => format!("write {}", path.display()),
        PermissionSubject::Network { host } => format!("network access to {host}"),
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

fn presence(agent: &AgentInfo, pending: &Requests<'_>) -> AgentActivity {
    if pending.contains_key(&agent.id) {
        AgentActivity::Waiting
    } else {
        AgentActivity::of(&agent.state)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PanelRow {
    pub id: AgentId,
    pub activity: AgentActivity,
    pub requests: Vec<PermissionId>,
    /// A heading belongs to the first row in its group, so keyboard indices always refer to an agent.
    pub section: Option<(&'static str, usize)>,
}

impl PanelRow {
    pub fn collect(agents: &[&AgentInfo], pending: &Requests<'_>, sort: AgentSort) -> Vec<Self> {
        let mut rows: Vec<_> = agents
            .iter()
            .map(|a| {
                let activity = presence(a, pending);
                let requests = pending.get(&a.id).into_iter().flatten().map(|p| p.id).collect();
                PanelRow {
                    id: a.id,
                    activity,
                    requests,
                    section: None,
                }
            })
            .collect();
        // Alphabetical and chronological sort must preserve one uninterrupted sequence.
        if sort != AgentSort::Activity {
            if let Some(first) = rows.first_mut() {
                first.section = Some(("Agents", agents.len()));
            }
            return rows;
        }
        for group in rows.chunk_by_mut(|a, b| a.activity == b.activity) {
            let title = match group[0].activity {
                AgentActivity::Waiting => "Needs approval",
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
