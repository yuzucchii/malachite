//! `subzero` — Malachite's init system.
//!
//! ```text
//! subzero run                 # what launchd runs (RunAtLoad + KeepAlive)
//! subzero install|uninstall   # LaunchAgent (also via `mlc subzero install`)
//! subzero status
//! ```

fn main() -> anyhow::Result<()> {
    todo!("supervisor workstream: CLI entry (run / install / uninstall / status)")
}
