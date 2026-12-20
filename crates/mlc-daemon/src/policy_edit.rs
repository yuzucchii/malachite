//! Blocked commands and pre-approvals, edited from the UI and the CLI (docs/specs/autonomy.md §4.4; caps
//! `policy.edit.v1`).
//!
//! **Stub (wave 1).** Package P4 builds it: `GetPolicy` (defaults from `mlc_protocol::locks::DEFAULT_LOCKS` with the
//! effective texts, the owner's `[[block]]` tables, `unblocked`, rules and approvals), `SetBlocks` (validate, write
//! `policy.toml` with toml_edit so comments survive, `Policy::set_rules`), and the approval requests.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;

/// `GetPolicy`, `SetBlocks`, `ListApprovals`, `AddApproval`, `RevokeApproval`.
pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "editing blocked commands is not built yet"))
}
