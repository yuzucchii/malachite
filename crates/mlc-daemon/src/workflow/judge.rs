//! A report judged (docs/specs/pragma-engine.md §3, §13): what the branch changed, and the task's `check`.
//! (A skeleton: it answers that there is nothing to do.)

use super::Live;
use super::run::{Mem, Step};
use crate::core::Core;
use mlc_protocol::*;
use std::sync::Arc;

/// The tasks in [`TaskStep::Check`].
pub(super) async fn step(_core: &Arc<Core>, _live: &Live, _mem: &mut Mem, _owner: &AgentInfo) -> Step { Step::Idle }
