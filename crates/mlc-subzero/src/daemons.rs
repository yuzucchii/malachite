//! Bash daemons: `$MLC_HOME/daemons/<name>.bash`, enabled by a symlink in
//! `daemons/enabled/<name>`. Only enabled daemons may run without an end.
//!
//! Header (first comment block, any order):
//! ```bash
//! #!/usr/bin/env bash
//! # mlc: description="Malachite daemon" mem=2G cpu=2 restart=on-failure
//! exec "$MLC_BIN_DIR/mlcd" --socket "$MLC_HOME/mlcd.sock"
//! ```
//! Scripts run as `/bin/bash <script>` with `MLC_HOME`, `MLC_BIN_DIR`, `MLC_SZ_RUN`
//! and the tag env (`owner = daemon:<name>`, `lifetime = daemon`). Restart uses
//! exponential backoff (1s … 60s) and gives up after 5 failures in 2 minutes.

use mlc_protocol::subzero::*;
use std::path::{Path, PathBuf};

/// Shipped `mlcd.bash` (written on install when missing, enabled with the user's OK).
pub const MLCD_SCRIPT: &str = include_str!("../assets/mlcd.bash");

pub fn parse_header(_script: &str) -> anyhow::Result<DaemonHeader> { todo!("daemons workstream") }

pub struct DaemonSet {
    pub dir: PathBuf,
    pub enabled_dir: PathBuf,
}

impl DaemonSet {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self { enabled_dir: dir.join("enabled"), dir }
    }
    /// All scripts with header + enabled flag (`running`/`restarts` filled by the runner).
    pub fn list(&self) -> anyhow::Result<Vec<DaemonInfo>> { todo!("daemons workstream") }
    pub fn enable(&self, _name: &str) -> anyhow::Result<DaemonInfo> { todo!("daemons workstream") }
    pub fn disable(&self, _name: &str) -> anyhow::Result<DaemonInfo> { todo!("daemons workstream") }
    /// Write `mlcd.bash` if missing (does not enable it).
    pub fn ensure_defaults(&self) -> anyhow::Result<()> { todo!("daemons workstream") }
    /// Write a disabled script that runs `argv` (PromoteToDaemon). Refuses to overwrite.
    pub fn write_promoted(&self, _name: &str, _argv: &[String]) -> anyhow::Result<PathBuf> { todo!("daemons workstream") }
    pub fn script_path(&self, name: &str) -> PathBuf { self.dir.join(format!("{name}.bash")) }
}

/// Names are `[a-z0-9][a-z0-9_-]{0,31}`.
pub fn valid_name(_name: &str) -> bool { todo!("daemons workstream") }

/// Runs enabled daemons and restarts them per policy. Driven by the supervisor's tick.
pub struct DaemonRunner {
    _private: (),
}

/// What the runner wants the supervisor to know after a tick.
#[derive(Clone, Debug, Default)]
pub struct RunnerDelta {
    /// (name, pid) of daemons just (re)started — adopt them in the proc table.
    pub started: Vec<(String, u32)>,
    pub changed: Vec<DaemonInfo>,
}

impl DaemonRunner {
    /// `bin_dir` = directory holding `mlcd`, `mlc`, … (exported as `MLC_BIN_DIR`).
    pub fn new(_set: DaemonSet, _bin_dir: PathBuf, _run: String) -> Self { todo!("daemons workstream") }
    /// Start missing enabled daemons, restart exited ones (policy + backoff),
    /// stop disabled ones (graduated: TERM, KILL after 5s).
    pub fn tick(&mut self, _now: mlc_protocol::Millis) -> RunnerDelta { todo!("daemons workstream") }
    /// A daemon's process exited (from the proc table / kqueue).
    pub fn on_exit(&mut self, _pid: u32, _state: &ProcState) { todo!("daemons workstream") }
    pub fn restart(&mut self, _name: &str) -> anyhow::Result<()> { todo!("daemons workstream") }
    pub fn info(&self) -> Vec<DaemonInfo> { todo!("daemons workstream") }
    /// TERM every daemon, KILL after `grace` (shutdown).
    pub fn stop_all(&mut self, _grace: std::time::Duration) { todo!("daemons workstream") }
    pub fn set(&self) -> &DaemonSet { todo!("daemons workstream") }
}

pub fn bin_dir_of_current_exe() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.canonicalize().ok()).and_then(|p| p.parent().map(Path::to_path_buf))
}
