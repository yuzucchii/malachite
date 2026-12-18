//! Release activation, rollback and listing (docs/specs/updates.md §7). **Owner: work package J
//! (`sz-activate`)**; this is the Phase-0 stub that keeps the workspace compiling.

use mlc_protocol::subzero::*;
use mlc_protocol::{ErrorCode, RpcError};

/// Serve `ActivateRelease`, `RollbackRelease` and `ListReleases`.
pub fn handle(_req: SzRequest) -> Result<SzResponse, RpcError> {
    Err(RpcError::new(ErrorCode::Unavailable, "release activation is not implemented yet"))
}
