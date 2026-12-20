//! Watches, goals, nudges and the coordinator's subscriptions (docs/specs/autonomy.md §2-§3, §8.1).
//!
//! **Stub (wave 1).** Package P3 builds this service: one `core.bus.subscribe()` loop plus a 30 s tick
//! (`mlc_protocol::watch::TICK_MS`) that computes the `AgentEvent`s of §2.1, fires watches within the storm limits of
//! §2.4, stores each as the setting `watch.<id>`, digests the coordinator's events (§8.1) and answers the requests and
//! coordinator tools below. Until then every entry point says it is not built yet.

use crate::core::{Core, RpcResult};
use mlc_agent::{AgentCtx, CoordinatorAction};
use mlc_protocol::*;
use std::sync::Arc;

const NOT_BUILT: &str = "goals, nudges and watches are not built yet";

/// Start the evaluator (event loop and tick). Called once from `Daemon::start`.
pub(crate) fn start(_core: &Arc<Core>) {}

/// `WatchAdd`, `WatchList`, `WatchRemove`, `WatchPause`, `WatchResume`, `GoalSet`, `GoalClear`, `NudgeSet`, `NudgeOff`.
pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> { Err(RpcError::new(ErrorCode::Unavailable, NOT_BUILT)) }

/// The coordinator's `goal_set`, `goal_clear`, `nudge_set`, `nudge_off`, `watch_list`, `nudge_agent`, `watch_add` and
/// `watch_rm` (from `chordinator::coordinate`).
pub(crate) async fn coordinate(_core: &Arc<Core>, _ctx: &AgentCtx, _action: CoordinatorAction) -> Result<String, String> { Err(NOT_BUILT.into()) }
