//! A workflow that stands still (docs/specs/pragma-engine.md §8): paused by the owner, its budget, a sign-in or the disk.
//! (A skeleton: it answers that there is nothing to do.)

use super::Live;
use super::run::Step;
use crate::core::{Core, RpcResult};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;

/// It is paused: every turn is cut and nothing starts. `Some`: look again after this.
pub(super) async fn hold(_core: &Arc<Core>, _live: &Live) -> Option<Duration> { None }

/// Money and disk: does it have to pause?
pub(super) fn check(_core: &Core, _live: &Live) -> Step { Step::Idle }

/// What the owner does with a running workflow. (`Decide` goes through `super::decide`.)
pub(crate) fn act(_core: &Core, _live: &Live, _action: WorkflowAction) -> RpcResult<()> { Err(RpcError::new(ErrorCode::Unavailable, "a workflow cannot be paused or limited yet")) }
