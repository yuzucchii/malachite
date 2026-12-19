//! Letting agents go (docs/specs/providers.md §11). **Owner: package N7 (`fire-agent`).**
//!
//! `FireAgent` stops the agent, marks it `AgentMeta::fired` (reason, who, when), posts a note in its room, releases
//! its process and working copy, and refuses to bring it online until `RehireAgent`. Its room, history and branch
//! stay. `fire_child` is the same for the agent that spawned it. Phase-0 state: stubs.

use crate::core::{Core, RpcResult};
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "firing agents is not implemented yet"))
}

pub(crate) async fn fire_child(_core: &Arc<Core>, _ctx: &AgentCtx, _child: &str, _reason: &str) -> Result<ChildInfo> { Err(anyhow!("firing agents is not implemented yet")) }
