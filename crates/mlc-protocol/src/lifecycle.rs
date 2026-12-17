//! Persistent agent lifecycle (docs/specs/agentic-ui.md, Part 1).
//!
//! An agent is **offline**, **online-idle**, **busy** or in **error**. The four
//! states are derived from [`AgentState`] (no new state is stored), so every
//! existing reader of `AgentInfo::state` keeps working:
//!
//! | `AgentState`                                   | [`Lifecycle`] |
//! |------------------------------------------------|---------------|
//! | `Stopped`, `Finished` (legacy task-scoped)      | `Offline`     |
//! | `Idle`                                         | `OnlineIdle`  |
//! | `Thinking`, `RunningTool`, `AwaitingPermission` | `Busy`        |
//! | `Failed`                                       | `Error`       |
//!
//! Completing a task returns the agent to `Idle` (online-idle). Only
//! `AgentOff` (or an error) takes it out of the online set. An online-idle
//! agent may have released its backend process (10 idle minutes, owner
//! decision 1 in `docs/ROADMAP.md`); it is still online and resumes with
//! `--resume` on the next mention ([`AgentStatusEntry::resident`]).
//!
//! Requests: `Request::AgentOn` / `AgentOff` answer [`Response::AgentSwitched`],
//! `Request::AgentStatus` answers [`Response::AgentStatuses`]. State changes are
//! published as the existing `Event::AgentUpserted`.
//!
//! [`Response::AgentSwitched`]: crate::rpc::Response::AgentSwitched
//! [`Response::AgentStatuses`]: crate::rpc::Response::AgentStatuses

use crate::ids::{AgentId, CategoryId};
use crate::model::{AgentInfo, AgentState};
use crate::Millis;
use serde::{Deserialize, Serialize};

/// Name of the built-in coordinator agent (one per category; it can't be turned off).
pub const CHORDINATOR: &str = "chordinator";

/// Setting key (`SetSetting`) of the online cap. Value: a JSON number.
pub const MAX_ONLINE_SETTING: &str = "agents.max_online";
/// Default online cap: beyond it the least recently active idle agent is turned off.
pub const DEFAULT_MAX_ONLINE: u32 = 8;
/// Setting key (`SetSetting`) of the provider new built-in agents (`@chordinator`) use.
/// Value: a JSON string such as `"claude-code"` or `"custom:mock"`. Unset: the first
/// provider the user is signed in to, else Claude Code when `claude` is installed, else
/// `custom:mock`.
pub const DEFAULT_PROVIDER_SETTING: &str = "agents.default_provider";
/// An online-idle agent releases its backend process after this long (owner decision 1).
pub const IDLE_RELEASE_MS: u64 = 10 * 60 * 1000;

/// The four lifecycle states of the spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    /// Busy first, so sorting by lifecycle lists working agents first.
    Busy,
    OnlineIdle,
    Error,
    Offline,
}

impl Lifecycle {
    /// Online = gets mentions routed to it without being brought online first.
    pub fn is_online(self) -> bool { matches!(self, Lifecycle::Busy | Lifecycle::OnlineIdle) }

    /// Short human label: `busy`, `online`, `error`, `offline`.
    pub fn label(self) -> &'static str {
        match self {
            Lifecycle::Busy => "busy",
            Lifecycle::OnlineIdle => "online",
            Lifecycle::Error => "error",
            Lifecycle::Offline => "offline",
        }
    }
}

impl std::fmt::Display for Lifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.label()) }
}

impl AgentState {
    /// The lifecycle state this agent state belongs to (see the module table).
    pub fn lifecycle(&self) -> Lifecycle {
        match self {
            AgentState::Idle => Lifecycle::OnlineIdle,
            AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. } => Lifecycle::Busy,
            AgentState::Failed { .. } => Lifecycle::Error,
            AgentState::Stopped | AgentState::Finished { .. } => Lifecycle::Offline,
        }
    }
}

/// Who an agent request is about: an id, or a name inside a category
/// (`@name` typed in a room of that category). Names match by [`crate::mention::handle`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum AgentRef {
    Id { id: AgentId },
    Name { category: CategoryId, name: String },
}

impl From<AgentId> for AgentRef {
    fn from(id: AgentId) -> Self { AgentRef::Id { id } }
}

/// One row of `/agent status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentStatusEntry {
    pub agent: AgentInfo,
    pub lifecycle: Lifecycle,
    /// What it is working on (first line of the message it is answering), if busy.
    #[serde(default)]
    pub current_task: Option<String>,
    /// Last time it started or finished a turn (LRU order of the online cap).
    #[serde(default)]
    pub last_active_ms: Millis,
    /// Its backend process is running. An online-idle agent may have released
    /// it; the next mention resumes it.
    #[serde(default)]
    pub resident: bool,
    /// The built-in `@chordinator` (never turned off).
    #[serde(default)]
    pub builtin: bool,
}

/// What `AgentOn` / `AgentOff` did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum SwitchOutcome {
    /// The agent is now in the requested state. `evicted`: idle agents turned
    /// off to stay within the online cap.
    Done {
        #[serde(default)]
        evicted: Vec<AgentId>,
    },
    /// It already was (no-op).
    Unchanged,
    /// `AgentOff` on a busy agent without `confirm_busy`: nothing changed; ask
    /// the person and send again with `confirm_busy: true`.
    NeedsConfirm { reason: String },
    /// Not allowed (e.g. `/agent off @chordinator`). Nothing changed.
    Refused { reason: String },
}

/// Answer to `AgentOn` / `AgentOff`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSwitch {
    /// The agent after the request.
    pub status: AgentStatusEntry,
    pub outcome: SwitchOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PermissionId;

    #[test]
    fn states_map_onto_the_four_lifecycle_states() {
        assert_eq!(AgentState::Idle.lifecycle(), Lifecycle::OnlineIdle);
        assert_eq!(AgentState::Thinking.lifecycle(), Lifecycle::Busy);
        assert_eq!(AgentState::RunningTool { name: "bash".into() }.lifecycle(), Lifecycle::Busy);
        assert_eq!(AgentState::AwaitingPermission { request: PermissionId::new() }.lifecycle(), Lifecycle::Busy);
        assert_eq!(AgentState::Failed { error: "x".into() }.lifecycle(), Lifecycle::Error);
        assert_eq!(AgentState::Stopped.lifecycle(), Lifecycle::Offline);
        assert_eq!(AgentState::Finished { summary: String::new() }.lifecycle(), Lifecycle::Offline);
        assert!(Lifecycle::Busy.is_online() && Lifecycle::OnlineIdle.is_online());
        assert!(!Lifecycle::Error.is_online() && !Lifecycle::Offline.is_online());
        let mut v = vec![Lifecycle::Offline, Lifecycle::OnlineIdle, Lifecycle::Error, Lifecycle::Busy];
        v.sort();
        assert_eq!(v, [Lifecycle::Busy, Lifecycle::OnlineIdle, Lifecycle::Error, Lifecycle::Offline]);
    }

    #[test]
    fn outcomes_roundtrip() {
        for o in [
            SwitchOutcome::Done { evicted: vec![AgentId::new()] },
            SwitchOutcome::Unchanged,
            SwitchOutcome::NeedsConfirm { reason: "busy".into() },
            SwitchOutcome::Refused { reason: "@chordinator can't be turned off".into() },
        ] {
            let j = serde_json::to_string(&o).unwrap();
            assert_eq!(serde_json::from_str::<SwitchOutcome>(&j).unwrap(), o);
        }
        let r = AgentRef::Name { category: CategoryId::new(), name: "planner".into() };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<AgentRef>(&j).unwrap(), r);
    }
}
