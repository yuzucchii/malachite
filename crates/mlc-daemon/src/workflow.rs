//! Workflows: phases (waves) of focused tasks, server side (`mlc_protocol::workflow`). **Owner: package WF1
//! (`workflow-exec`).**
//!
//! STUB from the contracts package (WF0): the entry points other code already calls, answering "not implemented
//! yet". WF1 replaces every body and keeps the signatures:
//!
//! * [`handle`]: `StartWorkflow`, `ListWorkflows`, `CancelWorkflow` from a client.
//! * [`start`]: called once from the daemon start sequence (next to `catalog::start`); picks up what a restart left.
//! * [`start_workflow`], [`workflows`], [`cancel_workflow`]: the same for the agent that asked (`run_workflow`,
//!   `workflow_status`, `cancel_workflow`), through `DaemonEnv`. `ctx.agent` is the owner.

use crate::core::{Core, RpcResult};
use anyhow::{Result, bail};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

const NOT_YET: &str = "workflows are not implemented yet";

pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, NOT_YET))
}

pub(crate) fn start(_core: &Arc<Core>) {}

pub(crate) async fn start_workflow(_core: &Arc<Core>, _ctx: &AgentCtx, _spec: WorkflowSpec) -> Result<WorkflowStatus> {
    bail!(NOT_YET)
}

/// The workflows `ctx.agent` started.
pub(crate) async fn workflows(_core: &Arc<Core>, _ctx: &AgentCtx) -> Result<Vec<WorkflowStatus>> {
    bail!(NOT_YET)
}

pub(crate) async fn cancel_workflow(_core: &Arc<Core>, _ctx: &AgentCtx, _id: &str) -> Result<()> {
    bail!(NOT_YET)
}
