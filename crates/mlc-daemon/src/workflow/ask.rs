//! Questions to the orchestrator (docs/specs/pragma-engine.md §8): sent once, reminded of, then the owner's.
//! (A skeleton: it answers that there is nothing to do.)

use super::Live;
use super::run::{Mem, Step};
use crate::core::Core;
use mlc_protocol::*;
use std::sync::Arc;

/// Ask what has to be asked. The second answer is the hold: nothing of this phase or a later one starts now.
pub(super) async fn step(_core: &Arc<Core>, _live: &Live, _mem: &mut Mem, _owner: &AgentInfo) -> (Step, Option<usize>) { (Step::Idle, None) }
