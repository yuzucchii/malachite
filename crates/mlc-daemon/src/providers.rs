//! Provider and key requests (docs/specs/providers.md §3–§6). **Owner: package N1 (`key-rpcs`).**
//!
//! `ListProviders`, `SetKey`, `RemoveKey`, `UseKey`, `TestKey`, `SetProviderConfig`, `ImportDetectedKeys`: built on
//! `mlc_auth` (key slots, shell-file detection) and the catalog in `mlc_protocol::providers`. After every change the
//! affected provider's state is pushed as `Event::ProviderChanged` and the backends are rebuilt
//! (`crate::backends::reload_backends`). Phase-0 state: a stub.

use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;

pub(crate) async fn handle(_core: &Arc<Core>, _req: Request) -> RpcResult<Response> {
    Err(RpcError::new(ErrorCode::Unavailable, "provider keys are not implemented yet"))
}
