//! `delegate` tool backend: run one self-contained sub-task on an installed
//! subscription CLI (auto-detected; `claude` today, `codex` / `gemini` when
//! present) as a supervised create-wait-delete child.
//!
//! * The child gets the sub-zero tag of the delegating agent
//!   (`LifetimeKind::Bounded`, deadline = now + timeout), its own process group,
//!   is reported via `mlc_protocol::subzero::report_spawn`, and the whole group
//!   is killed at the timeout or when the call is dropped.
//! * Anthropic models only through the official `claude` CLI (`claude -p`),
//!   never with `--dangerously-skip-permissions`, never touching OAuth tokens.
//! * Only the final answer comes back; reasoning and tool chatter are dropped
//!   as they stream (artifacts are never kept).

use crate::core::Core;
use anyhow::Result;
use mlc_agent::{AgentCtx, DelegateOutput, DelegateRequest};
use std::sync::Arc;

/// Installed delegate CLIs, in preference order.
pub(crate) fn available(_core: &Arc<Core>) -> Vec<String> {
    Vec::new()
}

/// Run `req` to completion (or its timeout).
pub(crate) async fn run(_core: &Arc<Core>, _ctx: &AgentCtx, _req: DelegateRequest) -> Result<DelegateOutput> {
    anyhow::bail!("delegation is not implemented yet")
}
