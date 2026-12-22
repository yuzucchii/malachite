//! Reviews (docs/specs/pragma-engine.md §7): the glue of `mlc_protocol::workflow::review` and the record.
//! (A skeleton: it answers that there is nothing to do.)

use super::Live;
use super::run::Step;
use crate::core::Core;
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

/// The tasks in [`TaskStep::Review`].
pub(super) fn step(_core: &Core, _live: &Live) -> Step { Step::Idle }

/// Every task has ended: the review of the whole result, or its repairs. True: tasks were added.
#[allow(dead_code)]
pub(super) fn close(_core: &Core, _live: &Live) -> bool { false }

/// Before the first message of an agent that looks: what was changed, as a file in its copy.
#[allow(dead_code)]
pub(super) async fn prepare(_core: &Arc<Core>, _live: &Live, _task: &str, _info: &AgentInfo) {}

/// `finish_task`: what it asks of this agent besides a summary.
pub(crate) fn form(_core: &Core, _ctx: &AgentCtx) -> Option<TaskForm> { None }

/// `finish_task`: check the report and keep it until the agent's turn ends.
pub(crate) fn file(_core: &Core, _ctx: &AgentCtx, _report: &TaskReport) -> anyhow::Result<()> { Ok(()) }
