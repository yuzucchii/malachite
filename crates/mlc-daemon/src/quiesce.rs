//! Quiesce / resume before a restart (docs/specs/updates.md §7.3). **Owner: work package D (`buildinfo`)**;
//! Phase-0 stub (nothing is refused yet).

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Quiesce state of one daemon (a field of `Core`). Work package D owns this type and may extend it.
#[derive(Default)]
pub(crate) struct State {
    #[allow(dead_code)] // set by `quiesce`, read by `is_quiesced`: package D
    pub(crate) on: AtomicBool,
}

/// `Request::Quiesce`: stop accepting new work, wait for busy agents up to `deadline_ms`.
pub(crate) async fn quiesce(_core: &Arc<Core>, _deadline_ms: u64) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "quiesce is not implemented yet"))
}

/// `Request::Resume`.
pub(crate) fn resume(_core: &Arc<Core>) {}

/// Is new work being refused? Checked by the send and delivery paths.
#[allow(dead_code)] // wired into those paths by work package D
pub(crate) fn is_quiesced(_core: &Core) -> bool {
    false
}
