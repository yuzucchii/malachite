//! Between two phases (docs/specs/pragma.md §4.3, "Barrier and merging"): a worker's branch goes into the
//! orchestrator's branch. The merge itself, who is asked and what a working copy does live in [`crate::merges`]; this is
//! the engine's side of it, in the engine's words.
//!
//! * [`integrate`] can be called again at any time (after a restart, after the orchestrator was brought online): work
//!   that is on the branch already is [`Integrated::Nothing`], a merge that waits already is the same
//!   [`Integrated::Waiting`], and an orchestrator that was not told about it yet is told then.
//! * Nobody's work is overwritten: a merge moves the orchestrator's branch only. Its working copy follows when it is
//!   idle and clean; uncommitted edits stay as they are and are merged by its next commit.
//! * [`merge_state`] is decided from the repository, never from an event, so a restart ends in the same place.

use crate::core::Core;
use crate::merges::{self, WorkerMerge};
use mlc_protocol::*;
use std::sync::Arc;

/// What became of a worker's branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Integrated {
    /// Its work is on the orchestrator's branch now.
    Done,
    /// It had nothing the orchestrator's branch does not have (no commits, or merged before).
    Nothing,
    /// Files need a decision; the orchestrator was asked for it. Nothing has moved. See [`merge_state`].
    Waiting { merge: String },
    /// It could not be merged and nothing has moved. `why` is for the orchestrator: what happened and what to do.
    Refused { why: String },
}

/// Where a merge that had to wait ([`Integrated::Waiting`]) is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeState {
    /// Still waiting for decisions, or for its finish (also as a newer merge that took its place).
    Open,
    /// The worker's work is on the orchestrator's branch.
    Finished,
    /// Somebody abandoned it: the work is on the worker's branch only.
    Abandoned,
}

/// Merge `worker`'s branch into `owner`'s (the orchestrator's) branch.
pub(crate) async fn integrate(core: &Arc<Core>, owner: &AgentInfo, worker: &AgentInfo) -> Integrated {
    let who = crate::routing::at_name(&worker.spec.name);
    if owner.category != worker.category {
        return Integrated::Refused { why: format!("{who} works in another project; its branch cannot be merged into yours.") };
    }
    if owner.branch == worker.branch {
        return Integrated::Nothing;
    }
    match merges::merge_worker(core, owner, &worker.branch, message(core, owner, worker)).await {
        Ok(WorkerMerge::Landed) => Integrated::Done,
        Ok(WorkerMerge::UpToDate) => Integrated::Nothing,
        Ok(WorkerMerge::Waits(merge)) => Integrated::Waiting { merge },
        Err(e) => {
            tracing::warn!("workflow: {:?} could not be merged into {:?}'s branch: {}", worker.id, owner.id, e.message);
            Integrated::Refused {
                why: format!(
                    "The branch `{}` of {who} could not be merged into your branch `{}`: {}. Your branch and your files are as they were, and its work is still on its own branch: tell the owner, who can merge it.",
                    worker.branch,
                    owner.branch,
                    e.message.trim_end_matches('.'),
                ),
            }
        }
    }
}

/// Where the waiting merge `merge` of [`integrate`] is now.
pub(crate) fn merge_state(core: &Core, category: CategoryId, merge: &str) -> MergeState {
    match merges::worker_merge_state(core, category, merge) {
        Ok(Some(true)) => MergeState::Finished,
        Ok(Some(false)) => MergeState::Abandoned,
        Ok(None) => MergeState::Open,
        Err(e) => {
            // Not known right now is not "abandoned": the next look tells.
            tracing::warn!("workflow: merge {merge} could not be looked up: {}", e.message);
            MergeState::Open
        }
    }
}

/// The message of the merge: "{phase}: {task} (workflow {name})", as far as the worker's place in its workflow is known.
fn message(core: &Core, owner: &AgentInfo, worker: &AgentInfo) -> String {
    let Some(role) = crate::tuning::load_meta(core, worker.id).workflow else {
        return format!("merge {} into {}", worker.branch, owner.branch);
    };
    let status = core.store.get_setting(&format!("workflow.{}", role.id)).ok().flatten().and_then(|mut r| serde_json::from_value::<WorkflowStatus>(r.get_mut("status")?.take()).ok());
    let phase = status.as_ref().and_then(|s| s.phases.iter().find(|p| p.tasks.iter().any(|t| t.name == role.task)));
    match (&status, phase) {
        (Some(s), Some(p)) => format!("{}: {} (workflow {})", p.name, role.task, s.name),
        _ => format!("{} ({})", role.task, crate::routing::at_name(&worker.spec.name)),
    }
}
