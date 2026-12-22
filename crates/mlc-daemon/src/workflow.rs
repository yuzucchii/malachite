//! Workflows: phases (waves) of focused tasks, server side (`mlc_protocol::workflow`, docs/specs/pragma.md §4).
//! **Owner: package A (`engine`).**
//!
//! STUB from the contracts package: the entry points other code already calls, answering "not implemented yet". The
//! engine replaces every body and keeps the signatures:
//!
//! * [`handle`]: `StartWorkflow`, `ListWorkflows`, `CancelWorkflow` from a client.
//! * [`start`]: called once from the daemon start sequence; picks up what a restart left.
//! * [`offered`]: whether an agent is offered the workflow tools.
//! * [`start_workflow`], [`workflows`], [`cancel_workflow`]: the same for the agent that asked (`run_workflow`,
//!   `workflow_status`, `cancel_workflow`), through `DaemonEnv`. `ctx.agent` is the owner.

use crate::core::{Core, RpcResult};
use anyhow::{Result, anyhow, bail};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

const NOT_YET: &str = "workflows are not implemented yet";

pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, NOT_YET))
}

pub(crate) fn start(_core: &Arc<Core>) {}

/// The agent is on Pragma (or, once the engine runs, still has a workflow running).
pub(crate) fn offered(core: &Core, ctx: &AgentCtx) -> bool { core.agent_info(ctx.agent).is_ok_and(|i| crate::pragma::is_on(core, &i)) }

/// `run_workflow`: the checks every start makes, in this order (docs/specs/pragma.md §4.2), then the engine.
pub(crate) async fn start_workflow(core: &Arc<Core>, ctx: &AgentCtx, spec: WorkflowSpec) -> Result<WorkflowStatus> {
    crate::quiesce::refuse_if_quiesced(core).map_err(|e| anyhow!("{}", e.message))?;
    let owner = core.agent_info(ctx.agent).map_err(|e| anyhow!("{}", e.message))?;
    if !crate::pragma::is_on(core, &owner) {
        bail!("workflows are for agents on Pragma, and you are not on it: do the work yourself, or start single helpers with spawn_agent. Only the owner can turn Pragma on");
    }
    spec.validate().map_err(|e| anyhow!(e))?;
    let _worker = crate::pragma::worker_model(core, &owner).await.map_err(|e| anyhow!(e))?;
    bail!(NOT_YET)
}

/// The workflows `ctx.agent` started.
pub(crate) async fn workflows(_core: &Arc<Core>, _ctx: &AgentCtx) -> Result<Vec<WorkflowStatus>> {
    bail!(NOT_YET)
}

pub(crate) async fn cancel_workflow(_core: &Arc<Core>, _ctx: &AgentCtx, _id: &str) -> Result<()> {
    bail!(NOT_YET)
}
