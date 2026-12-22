//! Room for another agent (docs/specs/pragma-engine.md §10): this Mac, the ramp, a provider that does not answer.
//! (A skeleton: there is room.)
#![allow(dead_code)]

use super::Live;
use super::run::{Mem, Step};
use crate::core::Core;
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;

/// There is no room for another agent now.
pub(super) struct Full {
    /// For people; `None`: the owner's own number is reached.
    pub why: Option<String>,
    /// Ask again after this.
    pub after: Duration,
}

/// May one more agent start (or come back) on `provider`? `first`: nothing of this workflow runs.
pub(super) fn room(_core: &Core, _live: &Live, _mem: &mut Mem, _provider: &ProviderId, _first: bool) -> Result<(), Full> { Ok(()) }

/// The agent of `task` ended with `error`. True: that is not the task's fault, and no try is used up.
pub(super) fn trouble(_core: &Core, _live: &Live, _mem: &mut Mem, _task: &str, _error: &str) -> bool { false }

/// A provider that did not answer: try again when it is time.
pub(super) async fn outage(_core: &Arc<Core>, _live: &Live, _mem: &mut Mem) -> Step { Step::Idle }
