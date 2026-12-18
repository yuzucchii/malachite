//! The daemon's update service (docs/specs/updates.md §8). **Owner: work package K (`daemon-updates`)**;
//! Phase-0 stub: the status answers, everything else is unavailable.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;

/// State of the update service of one daemon (a field of `Core`). Work package K owns this type and may extend it.
#[derive(Default)]
pub(crate) struct State {}

/// Start the scheduler (check at start and about every 6 h, stage, apply policy). Called once at daemon start.
pub(crate) fn start(_core: &Arc<Core>) {}

/// Serve `UpdateStatus | UpdateCheck | UpdateDownload | UpdateApply | UpdateRollback | UpdateCancel`.
pub(crate) async fn handle(_core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::UpdateStatus => Ok(Response::Update(UpdateStatus { settings: Some(UpdateSettings::default()), ..Default::default() })),
        _ => Err(RpcError::new(ErrorCode::Unavailable, "updates are not implemented yet")),
    }
}
