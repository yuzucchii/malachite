//! Approval timeouts (docs/specs/autonomy.md §5; caps `approvals.timeout.v1`).
//!
//! **Stub (wave 1).** Package P5 builds the sweeper: a 15 s tick that resolves each prompt past its `deadline_ms` with
//! its `recommended` option (commands through `resolve_permission_quiet`, plans and questions through
//! `plans::answer`), deadlines set from the `approvals.timeout*` settings, and `WaitForMe`.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;

/// The sweeper's tick.
#[allow(dead_code)]
pub(crate) const TICK_MS: u64 = 15_000;

/// Start the sweeper. Called once from `Daemon::start`.
pub(crate) fn start(_core: &Arc<Core>) {}

/// `WaitForMe`.
pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "approval timeouts are not built yet"))
}
