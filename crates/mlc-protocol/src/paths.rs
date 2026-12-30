//! On-disk layout. Everything lives under one data dir so macOS TCC never
//! needs to prompt for it (Application Support is not a protected location):
//!
//! ```text
//! $MLC_HOME (default ~/Library/Application Support/malachite)
//! ├── mlcd.sock              daemon socket
//! ├── mlcd.log
//! ├── malachite.db           SQLite (WAL): categories, channels, messages, agents, approvals, settings
//! ├── auth/                  OAuth tokens (0600) when the Keychain store is not used
//! ├── policy.toml            global command policy overrides
//! ├── subzero.sock           sub-zero (init system) socket
//! ├── subzero/               rules.toml, config.toml, schedules.toml, history, state, subzero.log
//! ├── daemons/<name>.bash    user-editable daemon scripts; daemons/enabled/<name> = enabled
//! ├── ui/builds/<id>/        versioned UI binaries (+ `current`, `previous` symlinks)
//! ├── ui/widgets/            live KDL widgets (materialized `main` of the system category)
//! ├── memory/                weights.toml, aliases.toml (hand-edited), aliases.proposed.toml
//! ├── routing.toml           routing rule for messages that name no agent (hand-edited)
//! ├── agents/chordinator.md  the Chordinator's system prompt (hand-edited)
//! ├── attachments/<2>/<id>   attached files, content-addressed
//! ├── builds/                packed builds of agents (docs/specs/build-store.md)
//! └── categories/<category-id>/
//!     ├── vcs/               object store, op log, branches
//!     ├── index/             code index snapshot
//!     ├── work/<agent-id>/   materialized working copy of each agent's branch (APFS clone)
//!     └── target/<agent-id>/ CARGO_TARGET_DIR of an agent; packed into builds/ when nobody uses it
//! ```

use crate::ids::{AgentId, CategoryId};
use std::path::PathBuf;

/// Root data dir. Override with `MLC_HOME` (tests always do).
pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("MLC_HOME") {
        return PathBuf::from(p);
    }
    dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".local/share"))
        .join("malachite")
}

pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MLC_SOCKET") {
        return PathBuf::from(p);
    }
    data_dir().join("mlcd.sock")
}

pub fn db_path() -> PathBuf { data_dir().join("malachite.db") }
pub fn log_path() -> PathBuf { data_dir().join("mlcd.log") }
pub fn auth_dir() -> PathBuf { data_dir().join("auth") }
pub fn global_policy_path() -> PathBuf { data_dir().join("policy.toml") }
pub fn category_dir(id: CategoryId) -> PathBuf { data_dir().join("categories").join(id.to_string()) }
pub fn vcs_dir(id: CategoryId) -> PathBuf { category_dir(id).join("vcs") }
pub fn index_dir(id: CategoryId) -> PathBuf { category_dir(id).join("index") }
pub fn workdir(cat: CategoryId, agent: AgentId) -> PathBuf { category_dir(cat).join("work").join(agent.to_string()) }

// ── sub-zero / UI / tasks (additive) ──

/// sub-zero socket. Override with `MLC_SUBZERO_SOCKET`.
pub fn subzero_socket() -> PathBuf {
    if let Some(p) = std::env::var_os("MLC_SUBZERO_SOCKET") {
        return PathBuf::from(p);
    }
    data_dir().join("subzero.sock")
}
/// sub-zero state: `rules.toml`, `config.toml`, `history.json`, `subzero.log`.
pub fn subzero_dir() -> PathBuf { data_dir().join("subzero") }
/// User-editable bash daemon scripts.
pub fn daemons_dir() -> PathBuf { data_dir().join("daemons") }
/// `daemons/enabled/<name>` symlinks mark enabled daemons.
pub fn daemons_enabled_dir() -> PathBuf { daemons_dir().join("enabled") }
pub fn ui_dir() -> PathBuf { data_dir().join("ui") }
/// `ui/builds/<id>/malachite-ui` + `current` / `previous` symlinks.
pub fn ui_builds_dir() -> PathBuf { ui_dir().join("builds") }
/// Live KDL widgets (`*.kdl`), watched by the UI.
pub fn ui_widgets_dir() -> PathBuf { ui_dir().join("widgets") }
/// Cargo target dir of an agent. When nobody uses it, the build store (`<data>/builds`) keeps it packed and it is not here;
/// a workflow's agents have theirs until their task ends.
pub fn target_dir(cat: CategoryId, agent: AgentId) -> PathBuf { category_dir(cat).join("target").join(agent.to_string()) }
/// `~/Library/LaunchAgents/<label>.plist` (not under the data dir).
pub fn launch_agent_plist() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", crate::subzero::LAUNCHD_LABEL))
}
/// The file that makes the system start sub-zero: the LaunchAgent, or on Linux the systemd unit (`crate::service`): the one
/// that is there, else the one `mlc subzero install` writes.
pub fn service_file() -> PathBuf {
    #[cfg(target_os = "linux")]
    return crate::service::unit_file(crate::service::installed().unwrap_or(crate::service::Kind::User));
    #[cfg(not(target_os = "linux"))]
    launch_agent_plist()
}

// ── memory (additive) ──

/// Hand-edited memory config: `weights.toml` (ranking), `aliases.toml` (query
/// term → alternate terms), and `aliases.proposed.toml` (written on request).
pub fn memory_dir() -> PathBuf { data_dir().join("memory") }

// ── agentic UI (docs/specs/agentic-ui.md; additive) ──

/// Routing rule for messages that name no agent (`crate::routing`).
pub fn routing_path() -> PathBuf { data_dir().join("routing.toml") }
/// Hand-edited agent config files (`chordinator.md`).
pub fn agents_config_dir() -> PathBuf { data_dir().join("agents") }
/// The Chordinator's system prompt. Written with a default once if missing, never overwritten.
pub fn chordinator_prompt_path() -> PathBuf { agents_config_dir().join("chordinator.md") }
/// sub-zero's schedule store (`crate::schedule`).
pub fn schedules_path() -> PathBuf { subzero_dir().join("schedules.toml") }
/// Attached files, content-addressed.
pub fn attachments_dir() -> PathBuf { data_dir().join("attachments") }
/// `attachments/<first two hex chars>/<id>`.
pub fn attachment_path(id: &crate::attachment::AttachmentId) -> PathBuf {
    attachments_dir().join(&id.as_str()[..2]).join(id.as_str())
}
