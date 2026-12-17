//! The supervised UI: versioned builds + hot swap + rollback.
//!
//! Layout: `ui/builds/<id>/malachite-ui` (+ `meta.json`), symlinks
//! `ui/builds/current` and `ui/builds/previous`. When no build is staged yet,
//! the UI binary shipped next to `subzero` (`malachite-ui`) is imported as the
//! first build (status Good).
//!
//! * Crash → restart (backoff). A crash within [`PROBATION`] of an apply marks
//!   the build Bad and rolls back to `previous` (`SzEvent::UiRolledBack`).
//! * `apply(id)`: previous ← current, current ← id, restart the UI.
//! * UI state lives in mlcd, so a restart loses nothing; agents never stop.

use mlc_protocol::subzero::*;
use std::path::PathBuf;
use std::time::Duration;

pub const PROBATION: Duration = Duration::from_secs(30);
/// Binary name inside a build dir and next to `subzero`.
pub const UI_BINARY: &str = "malachite-ui";

pub struct UiBuilds {
    pub dir: PathBuf,
}

impl UiBuilds {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into() } }
    pub fn list(&self) -> anyhow::Result<Vec<UiBuild>> { todo!("ui workstream") }
    /// Copy `binary` into a new build dir (status Candidate). Verifies it is an
    /// executable Mach-O file.
    pub fn stage(&self, _binary: &std::path::Path, _note: Option<String>) -> anyhow::Result<UiBuild> { todo!("ui workstream") }
    pub fn apply(&self, _id: &str) -> anyhow::Result<UiBuild> { todo!("ui workstream") }
    /// current ← previous; returns (from, to).
    pub fn rollback(&self) -> anyhow::Result<(String, String)> { todo!("ui workstream") }
    pub fn mark(&self, _id: &str, _status: UiBuildStatus) -> anyhow::Result<UiBuild> { todo!("ui workstream") }
    /// Binary to run now (current, else import the shipped one).
    pub fn current_binary(&self, _shipped: Option<&std::path::Path>) -> anyhow::Result<(String, PathBuf)> { todo!("ui workstream") }
    /// Keep the newest 5 builds plus current/previous; delete the rest.
    pub fn prune(&self) -> anyhow::Result<u32> { todo!("ui workstream") }
}

/// What the UI supervisor reports after a tick.
#[derive(Clone, Debug, Default)]
pub struct UiDelta {
    /// pid of a UI process just started (adopt it in the proc table).
    pub started: Option<u32>,
    pub events: Vec<SzEvent>,
}

/// Owns the UI process. Driven by the supervisor's tick.
pub struct UiSupervisor {
    _private: (),
}

impl UiSupervisor {
    pub fn new(_builds: UiBuilds, _shipped: Option<PathBuf>, _run: String) -> Self { todo!("ui workstream") }
    /// Start the UI if not running (with `args`), else ask it to come to front
    /// (re-exec with `--activate` is not needed: just report Ok).
    pub fn launch(&mut self, _args: Vec<String>) -> anyhow::Result<UiDelta> { todo!("ui workstream") }
    /// The UI process exited.
    pub fn on_exit(&mut self, _pid: u32, _state: &ProcState, _now: mlc_protocol::Millis) -> UiDelta { todo!("ui workstream") }
    /// Restart with the current build after `apply`/`rollback`.
    pub fn restart(&mut self) -> anyhow::Result<UiDelta> { todo!("ui workstream") }
    /// Promote a candidate to Good after probation.
    pub fn tick(&mut self, _now: mlc_protocol::Millis) -> UiDelta { todo!("ui workstream") }
    pub fn builds(&self) -> &UiBuilds { todo!("ui workstream") }
    pub fn pid(&self) -> Option<u32> { todo!("ui workstream") }
    pub fn stop(&mut self, _grace: Duration) { todo!("ui workstream") }
}
