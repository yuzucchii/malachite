//! sub-zero configuration.

use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    /// `$MLC_HOME`.
    pub data_dir: PathBuf,
    /// Socket to serve (default `paths::subzero_socket()`).
    pub socket: PathBuf,
    /// Directory holding `mlcd`, `mlc`, `malachite-ui` (default: next to the current exe).
    pub bin_dir: Option<PathBuf>,
    /// Full process-table scan interval (kqueue covers exits in between).
    pub scan_interval: Duration,
    /// Overdue after `estimate × grace_factor`.
    pub grace_factor: f32,
    /// Run enabled daemons (false in unit tests that only exercise supervision).
    pub run_daemons: bool,
    /// Own the UI process (false in tests).
    pub run_ui: bool,
    /// Reap tagged processes from previous runs at start.
    pub reap_orphans: bool,
    /// Consecutive over-budget CPU samples before enforcement starts.
    pub cpu_sustain_samples: u32,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            data_dir: mlc_protocol::paths::data_dir(),
            socket: mlc_protocol::paths::subzero_socket(),
            bin_dir: None,
            scan_interval: Duration::from_millis(500),
            grace_factor: 2.0,
            run_daemons: true,
            run_ui: true,
            reap_orphans: true,
            cpu_sustain_samples: 10,
        }
    }

    /// Test config rooted at `data_dir`: no daemons, no UI.
    pub fn for_tests(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            socket: data_dir.join("subzero.sock"),
            data_dir,
            run_daemons: false,
            run_ui: false,
            scan_interval: Duration::from_millis(100),
            cpu_sustain_samples: 2,
            ..Self::from_env()
        }
    }

    pub fn subzero_dir(&self) -> PathBuf { self.data_dir.join("subzero") }
    pub fn daemons_dir(&self) -> PathBuf { self.data_dir.join("daemons") }
    pub fn ui_builds_dir(&self) -> PathBuf { self.data_dir.join("ui").join("builds") }
}
