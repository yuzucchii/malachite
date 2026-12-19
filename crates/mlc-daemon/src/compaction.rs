//! Compaction, server side (docs/specs/providers.md §9). **Owner: package N6 (`compaction-daemon`).**
//!
//! * `SummarizeAgent`: ask the agent's actor to summarize now.
//! * The rolling summary of an agent is kept in the settings table (`agent.<id>.summary`, [`StoredSummary`]); the
//!   messages themselves are never touched.
//! * The `claude` CLI compacts by itself; its threshold follows the policy through the session's environment.
//!
//! Phase-0 state: stubs.

use crate::core::{Core, RpcResult};
use anyhow::Result;
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) async fn compact_now(_core: &Arc<Core>, _agent: AgentId) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "compaction on request is not implemented yet"))
}

pub(crate) async fn load_summary(_core: &Arc<Core>, _ctx: &AgentCtx) -> Result<Option<StoredSummary>> { Ok(None) }

pub(crate) async fn save_summary(_core: &Arc<Core>, _ctx: &AgentCtx, _s: StoredSummary) -> Result<()> { Ok(()) }
