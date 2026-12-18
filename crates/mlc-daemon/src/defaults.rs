//! Managed defaults for the system category: shipped widgets merged into the user's through the VCS
//! (docs/specs/updates.md §11.2). **Owner: work package F (`defaults`)**; Phase-0 stub.

use crate::core::Core;
use std::sync::Arc;

/// Sync once at daemon start and after a release activation; idempotent. Called at daemon start.
pub(crate) fn start(_core: &Arc<Core>) {}
