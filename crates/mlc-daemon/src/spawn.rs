//! Agents that spawn agents, server side (docs/specs/providers.md §8). **Owner: package N4 (`spawn-impl`).**
//!
//! Enforces [`SpawnLimits`] (depth, live children per agent, live spawned agents per project), creates the child with
//! `Core::spawn_agent_from` as a thread of the project's "spawned" forum (created on first use), records the parent
//! in `AgentMeta`, hands it the task with the parent as `mentioned_by`, and routes the child's `finish_task` summary
//! back to the parent. Phase-0 state: stubs.

use crate::core::Core;
use anyhow::{Result, anyhow};
use mlc_agent::AgentCtx;
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) fn limits(_core: &Core) -> SpawnLimits { SpawnLimits::default() }

pub(crate) fn enabled(core: &Core) -> bool { limits(core).enabled }

pub(crate) async fn spawn_child(_core: &Arc<Core>, _ctx: &AgentCtx, _req: SpawnChild) -> Result<ChildInfo> { Err(anyhow!("spawning agents is not implemented yet")) }

pub(crate) async fn children(_core: &Arc<Core>, _ctx: &AgentCtx) -> Result<Vec<ChildInfo>> { Ok(Vec::new()) }
