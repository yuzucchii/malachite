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
//! └── categories/<category-id>/
//!     ├── vcs/               object store, op log, branches
//!     ├── index/             code index snapshot
//!     └── work/<agent-id>/   materialized working copy of each agent's branch (APFS clone)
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
