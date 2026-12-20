//! # mlc-adk
//!
//! A Malachite agent run by Google's Agent Development Kit (docs/specs/gemini.md Part 2).
//!
//! * [`AdkBackend`] — an [`mlc_llm::AgentBackend`] for `hosted:google-adk`: one long-lived Python process per agent
//!   (`<data>/adk/venv/bin/python -I <data>/adk/runner/malachite_adk_runner.py`), fed user lines on stdin, read as
//!   `/run_sse`-style ADK events on stdout ([`stream::StreamMapper`]). Own process group, sub-zero tag, lease.
//! * [`stream`] — the line protocol and the mapping of ADK events to [`mlc_llm::AgentEvent`]s.
//! * [`install`] — the install plan (`uv venv`, `uv pip install google-adk[mcp]==<pin>`) as argv lists, and the
//!   runtime status. The person runs it with `mlc adk install`.
//! * [`RUNNER_SOURCE`] — the runner script, embedded and written to `<data>/adk/runner/` ([`ensure_runner`]).
//!
//! This crate depends only on `mlc-protocol` and `mlc-llm` (G20): the daemon hands it the sandbox wrapper, the ADC
//! path, the project, the location and the model list. It never reads a credential and never passes an API key
//! variable to the child (G15).

pub mod backend;
pub mod install;
pub mod stream;

pub use backend::{
    adk_env, effort_for_adk, AdkBackend, AdkSession, GoogleEnv, GoogleEnvSource, SandboxPlan, SandboxWrapper, StateDirFn,
    ADK_PROVIDER_SLUG, ENV_ALLOW,
};
pub use install::{
    adk_status, install_plan, locate_uv, run_step, AdkStatus, InstallPlan, InstallStep, StepOutput, INSTALL_HINT,
    INSTALL_TIMEOUT, UV_BIN_ENV,
};
pub use stream::{interrupt_line, user_line, Incoming, Mapped, StreamMapper, MAX_LINE_BYTES};

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The pinned ADK release (G16). `google-adk` 2.11.0 is what the agents-cli scaffold lock pins; the runner was
/// checked against it (`SqliteSessionService`, `Runner.run_async(abort_signal=…)`, `McpToolset(tool_filter=…)`).
pub const ADK_VERSION: &str = "2.11.0";

/// The pip requirement installed into the venv: ADK with its MCP extra (the `mlc mcp` bridge is an MCP server).
pub fn adk_requirement() -> String { format!("google-adk[mcp]=={ADK_VERSION}") }

/// File name of the runner script.
pub const RUNNER_FILE: &str = "malachite_adk_runner.py";

/// The runner script (gemini.md §8), embedded at build time.
pub const RUNNER_SOURCE: &str = include_str!("../runner/malachite_adk_runner.py");

/// SHA-256 of [`RUNNER_SOURCE`], hex (shown by `mlc adk status`; the written copy is replaced when it differs).
pub fn runner_hash() -> String { hex(&Sha256::digest(RUNNER_SOURCE.as_bytes())) }

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

/// Where ADK lives under the data dir: `<data>/adk/{venv,runner,agents}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdkPaths {
    pub root: PathBuf,
}

impl Default for AdkPaths {
    fn default() -> Self { Self::from_data_dir(&mlc_protocol::paths::data_dir()) }
}

impl AdkPaths {
    /// `<data>/adk`.
    pub fn from_data_dir(data: &Path) -> Self { Self { root: data.join("adk") } }
    pub fn venv(&self) -> PathBuf { self.root.join("venv") }
    /// The venv's interpreter (`<venv>/bin/python`).
    pub fn python(&self) -> PathBuf { self.venv().join("bin").join("python") }
    pub fn runner_dir(&self) -> PathBuf { self.root.join("runner") }
    pub fn runner(&self) -> PathBuf { self.runner_dir().join(RUNNER_FILE) }
    /// Per-agent state (the SQLite session store, the instruction file) when the daemon names no other place.
    pub fn agent_state(&self, agent_id: &str) -> PathBuf { self.root.join("agents").join(agent_id) }
}

/// Write the runner to `<adk>/runner/` unless an identical copy is there. Atomic (temp file + rename), mode 0644.
pub fn ensure_runner(paths: &AdkPaths) -> std::io::Result<PathBuf> {
    let target = paths.runner();
    if std::fs::read(&target).is_ok_and(|b| b == RUNNER_SOURCE.as_bytes()) {
        return Ok(target);
    }
    let dir = paths.runner_dir();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".{RUNNER_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, RUNNER_SOURCE)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runner_is_written_once_and_replaced_when_it_differs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AdkPaths::from_data_dir(dir.path());
        let p = ensure_runner(&paths).unwrap();
        assert_eq!(p, dir.path().join("adk/runner/malachite_adk_runner.py"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), RUNNER_SOURCE);
        std::fs::write(&p, "old").unwrap();
        ensure_runner(&paths).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), RUNNER_SOURCE);
        assert_eq!(std::fs::read_dir(paths.runner_dir()).unwrap().count(), 1, "no temp file left");
        assert_eq!(runner_hash().len(), 64);
        assert_eq!(adk_requirement(), format!("google-adk[mcp]=={ADK_VERSION}"));
    }
}
