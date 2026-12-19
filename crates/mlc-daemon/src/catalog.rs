//! The OpenRouter provider and model catalog at run time (docs/specs/providers.md §4). **Owner: package N2
//! (`backends-registry`).**
//!
//! The binary ships a snapshot; this module keeps a fresher one: a cached file under the data directory, refreshed
//! about daily from OpenRouter's public lists (anonymous GET, no key; off with the `catalog.refresh` setting) and on
//! `Request::RefreshCatalog`. Phase-0 state: a stub.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;

/// Starts the refresh schedule (called once at daemon start; never blocks start).
pub(crate) fn start(_core: &Arc<Core>) {}

pub(crate) async fn refresh(_core: &Arc<Core>) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "catalog refresh is not implemented yet"))
}
