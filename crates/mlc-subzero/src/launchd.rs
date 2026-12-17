//! LaunchAgent `dev.malachite.subzero` (KeepAlive, RunAtLoad).
//!
//! Install is always an explicit user action (`mlc subzero install`); agents
//! cannot do it (`launchctl` is hard-locked by mlc-policy).

use std::path::Path;

/// The plist XML: runs `<subzero_bin> run`, `MLC_HOME` in its environment,
/// stdout/stderr → `<data_dir>/subzero/subzero.log`, KeepAlive + RunAtLoad,
/// ProcessType Interactive.
pub fn plist_xml(_subzero_bin: &Path, _data_dir: &Path) -> String { todo!("launchd workstream") }

/// Write the plist (0644) and `launchctl bootstrap gui/<uid> <plist>`
/// (falls back to `launchctl load -w`). Idempotent.
pub fn install(_subzero_bin: &Path, _data_dir: &Path) -> anyhow::Result<()> { todo!("launchd workstream") }

/// `launchctl bootout gui/<uid>/<label>` and remove the plist.
pub fn uninstall() -> anyhow::Result<()> { todo!("launchd workstream") }

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchdStatus {
    NotInstalled,
    Installed { running: bool, pid: Option<u32> },
}

pub fn status() -> LaunchdStatus { todo!("launchd workstream") }

/// True when this process was started by launchd for our label
/// (`XPC_SERVICE_NAME == LAUNCHD_LABEL`).
pub fn started_by_launchd() -> bool {
    std::env::var("XPC_SERVICE_NAME").is_ok_and(|v| v == mlc_protocol::subzero::LAUNCHD_LABEL)
}
