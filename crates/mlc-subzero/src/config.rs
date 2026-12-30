//! sub-zero configuration.

use crate::enforce::EnforceConfig;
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
    /// Full process-table scan interval (the watcher covers exits in between).
    pub scan_interval: Duration,
    /// Overdue after `estimate × grace_factor`.
    pub grace_factor: f32,
    /// Run enabled daemons (false in unit tests that only exercise supervision).
    pub run_daemons: bool,
    /// Own the UI process (false in tests, and on Linux where there is no app or no display).
    pub run_ui: bool,
    /// Reap tagged processes from previous runs at start.
    pub reap_orphans: bool,
    /// Consecutive over-budget CPU samples before enforcement starts.
    pub cpu_sustain_samples: u32,
    /// Run id (`MLC_SZ_RUN`). `None` = a fresh ULID at start. The binary picks
    /// it before the runtime starts so it can export it in its own environment.
    pub run: Option<String>,
    /// Started by launchd, on Linux by systemd (reported in `SzStatus`).
    pub launchd: bool,
    /// Graduated enforcement timings (deprioritize → TERM → KILL, release grace).
    pub enforce: EnforceConfig,
    /// Lease a `Lease` process gets before its owner first renews it.
    pub default_lease: Duration,
    /// On shutdown: TERM → KILL grace for every supervised process.
    pub shutdown_grace: Duration,
    /// Minimum interval between `SzEvent::BudgetUpdated` events.
    pub budget_event_interval: Duration,
    /// How long exited processes stay in the table (for late `ListProcs` / events).
    pub keep_exited: Duration,
    /// Time source of the schedule loop (`crate::schedules`; tests drive a manual clock).
    pub schedule_clock: crate::schedules::ScheduleClock,
    /// How often the schedule loop looks for due schedules.
    pub schedule_tick: Duration,
    /// Deadline of a fired command when no `rules.toml` rule matches it.
    pub schedule_run_timeout: Duration,
    /// Working directory of fired commands (`None` = the user's home).
    pub schedule_cwd: Option<PathBuf>,
    /// Timings of release activation (health check, probation, ...). The defaults are the spec's; tests that start
    /// sub-zero with an activation to take over ([`crate::releases::reconcile`]) set them here, before the start.
    pub release_tuning: crate::releases::ReleaseTuning,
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
            run_ui: may_run_ui(),
            reap_orphans: true,
            cpu_sustain_samples: 10,
            run: None,
            launchd: false,
            enforce: EnforceConfig::default(),
            default_lease: Duration::from_secs(120),
            shutdown_grace: Duration::from_secs(5),
            budget_event_interval: Duration::from_secs(2),
            keep_exited: Duration::from_secs(60),
            schedule_clock: crate::schedules::ScheduleClock::System,
            schedule_tick: Duration::from_millis(500),
            schedule_run_timeout: Duration::from_millis(mlc_protocol::schedule::DEFAULT_RUN_TIMEOUT_MS),
            schedule_cwd: None,
            release_tuning: crate::releases::ReleaseTuning::default(),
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
            shutdown_grace: Duration::from_secs(2),
            schedule_tick: Duration::from_millis(20),
            ..Self::from_env()
        }
    }

    pub fn subzero_dir(&self) -> PathBuf { self.data_dir.join("subzero") }
    pub fn daemons_dir(&self) -> PathBuf { self.data_dir.join("daemons") }
    pub fn ui_builds_dir(&self) -> PathBuf { self.data_dir.join("ui").join("builds") }
    /// Budget overrides (`[budget]` table).
    pub fn config_toml(&self) -> PathBuf { self.subzero_dir().join("config.toml") }
    /// `{run, pid, started_ms}` of the running (or last) sub-zero.
    pub fn state_json(&self) -> PathBuf { self.subzero_dir().join("state.json") }
    /// The schedules (`crate::schedules`), meant to be human-editable.
    pub fn schedules_toml(&self) -> PathBuf { self.subzero_dir().join(crate::schedules::SCHEDULES_FILE) }
    /// Where the binaries live: `bin_dir`, else the directory of the current exe.
    pub fn resolved_bin_dir(&self) -> PathBuf {
        self.bin_dir
            .clone()
            .or_else(crate::daemons::bin_dir_of_current_exe)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// A Mac has a screen, and sub-zero owns the app there. A Linux machine may be a server or a WSL distribution: there the
/// app runs if it lies beside sub-zero (or was installed as a build of its own) and sub-zero was started where a display
/// is.
fn may_run_ui() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let beside = crate::daemons::bin_dir_of_current_exe().map(|d| d.join(crate::ui::UI_BINARY));
    let own = mlc_protocol::paths::ui_builds_dir().join("current").join(crate::ui::UI_BINARY);
    let display = ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()));
    ui_can_run(beside.into_iter().chain([own]), display)
}

fn ui_can_run(programs: impl IntoIterator<Item = PathBuf>, display: bool) -> bool { display && programs.into_iter().any(|p| p.is_file()) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_needs_its_program_and_a_display() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("malachite-ui");
        assert!(!ui_can_run([app.clone()], true), "a server has no app");
        std::fs::write(&app, "").unwrap();
        assert!(!ui_can_run([app.clone()], false), "a service has no display");
        assert!(ui_can_run([tmp.path().join("other"), app], true));
    }
}
