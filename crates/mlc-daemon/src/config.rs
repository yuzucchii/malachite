//! Daemon configuration.

use mlc_agent::AgentOptions;
use mlc_auth::TokenStore;
use mlc_llm::Backend;
use mlc_protocol::paths;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Everything [`crate::Daemon::start`] needs. `Default` follows
/// `mlc_protocol::paths` (so it honours `MLC_HOME` / `MLC_SOCKET`).
#[derive(Clone)]
pub struct DaemonConfig {
    /// Root data dir (db, auth, categories/…). Default `paths::data_dir()`.
    pub data_dir: PathBuf,
    /// Unix socket to serve. Default `paths::socket_path()`.
    pub socket: PathBuf,
    /// Token store for provider credentials. `None` = `MLC_TOKEN_STORE=keychain`
    /// → Keychain, else 0600 files under `data_dir/auth`.
    pub token_store: Option<Arc<dyn TokenStore>>,
    /// Extra / overriding backends, keyed by their `provider()`. Test hook:
    /// e.g. a `ScriptedChat` with `provider = Custom("scripted")`.
    pub extra_backends: Vec<Backend>,
    /// `claude` binary for Claude Code agents (`None` = locate it at spawn time).
    pub claude_binary: Option<PathBuf>,
    /// `mlc` binary handed to Claude Code for the MCP bridge
    /// (`None` = sibling of the current executable named `mlc`).
    pub mlc_binary: Option<PathBuf>,
    /// Run agent shell commands inside `sandbox-exec` (default true).
    pub sandbox: bool,
    /// Let sandboxed commands reach the network (default true: package
    /// managers need it; writes are still confined).
    pub allow_network: bool,
    /// Max bytes of stdout/stderr kept per stream for agent commands.
    pub exec_max_output: usize,
    /// Throttled checkpoint of streaming messages (default 2s).
    pub checkpoint_interval: Duration,
    /// Keep an fs watcher per category index (default true).
    pub index_watch: bool,
    /// Respawn agents that were not stopped when the daemon last exited (default true).
    pub restore_agents: bool,
    /// Options for every agent actor. `agent_options.idle_stop` (default 10
    /// min) stops an idle Claude Code process; the next message resumes it.
    pub agent_options: AgentOptions,
    /// Create a `#general` text channel in new categories (default true).
    pub create_general_channel: bool,
    /// Give every category its built-in `@chordinator` (on start and when a
    /// category is created; default true).
    pub chordinator: bool,
    /// Bus capacity (events buffered per lagging client).
    pub bus_capacity: usize,
    /// Link to sub-zero (proxy, events, leases), connecting in the background
    /// with backoff; its absence is normal (default true).
    pub subzero: bool,
    /// sub-zero socket. `None` = `paths::subzero_socket()` (honours
    /// `MLC_SUBZERO_SOCKET`), resolved when the daemon starts.
    pub subzero_socket: Option<PathBuf>,
    /// How often the lease of every active agent is renewed (default 30s).
    pub lease_interval: Duration,
    /// Lease length per renewal (default 120s).
    pub lease_ms: u64,
    /// How long an agent's actor may take to stop (turn cancelled, backend
    /// ended) before the daemon goes on without it (default 15s). Requests
    /// that restart or delete an agent (`UpdateAgent`, `ClearRoom`,
    /// `RemoveAgent`, a fork rolled back) wait up to four times as long.
    pub stop_timeout: Duration,
    /// Test hook for the skill installer: `(https URL, local git repository)`. A source with that URL is cloned from
    /// the local repository instead of the network. The URL still goes through the production rules first (an agent
    /// can never name a local path), and the hook is honoured only when `MLC_HOME` is set (tests).
    pub skill_clone_overrides: Vec<(String, PathBuf)>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            data_dir: paths::data_dir(),
            socket: paths::socket_path(),
            token_store: None,
            extra_backends: Vec::new(),
            claude_binary: None,
            mlc_binary: None,
            sandbox: true,
            allow_network: true,
            exec_max_output: 64 * 1024,
            checkpoint_interval: Duration::from_secs(2),
            index_watch: true,
            restore_agents: true,
            agent_options: AgentOptions::default(),
            create_general_channel: true,
            chordinator: true,
            bus_capacity: 4096,
            subzero: true,
            subzero_socket: None,
            lease_interval: Duration::from_secs(30),
            lease_ms: 120_000,
            stop_timeout: Duration::from_secs(15),
            skill_clone_overrides: Vec::new(),
        }
    }
}

impl DaemonConfig {
    /// Config rooted at `data_dir` (socket = `data_dir/mlcd.sock`), other fields default.
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self { socket: data_dir.join("mlcd.sock"), data_dir, ..Self::default() }
    }

    /// The sub-zero socket this daemon links to.
    pub fn resolved_subzero_socket(&self) -> PathBuf { self.subzero_socket.clone().unwrap_or_else(paths::subzero_socket) }

    pub fn db_path(&self) -> PathBuf { self.data_dir.join("malachite.db") }
    pub fn auth_dir(&self) -> PathBuf { self.data_dir.join("auth") }
    /// The per-agent skill shelves (`<data>/skills/<agent-id>/<name>`), never writable or readable by an agent's tools.
    pub fn skills_dir(&self) -> PathBuf { self.data_dir.join(mlc_protocol::skills::SHELF_DIR) }
    pub fn policy_path(&self) -> PathBuf { self.data_dir.join("policy.toml") }
    pub fn category_dir(&self, id: mlc_protocol::CategoryId) -> PathBuf {
        self.data_dir.join("categories").join(id.to_string())
    }
    pub fn vcs_dir(&self, id: mlc_protocol::CategoryId) -> PathBuf { self.category_dir(id).join("vcs") }
    /// The fingerprint cache every category's working copies are cloned from
    /// (`docs/VCS_FINGERPRINT_PLAN.md` §4).
    pub fn fp_cache_dir(&self) -> PathBuf { self.data_dir.join("cache").join("fp") }
    pub fn index_dir(&self, id: mlc_protocol::CategoryId) -> PathBuf { self.category_dir(id).join("index") }
    pub fn workdir(&self, cat: mlc_protocol::CategoryId, agent: mlc_protocol::AgentId) -> PathBuf {
        self.category_dir(cat).join("work").join(agent.to_string())
    }
    /// Where the working copies of deleted agents go when their uncommitted
    /// work could not be saved to their branch (`kept/<name>-<id>-<ms>`).
    pub fn kept_dir(&self, cat: mlc_protocol::CategoryId) -> PathBuf { self.category_dir(cat).join("kept") }
    /// Per-task cargo target dir of an agent (`paths::target_dir` under this data dir).
    pub fn target_dir(&self, cat: mlc_protocol::CategoryId, agent: mlc_protocol::AgentId) -> PathBuf {
        self.category_dir(cat).join("target").join(agent.to_string())
    }
    /// Root of the sandbox's private state (tool caches, per-workdir `$TMPDIR`).
    pub fn sandbox_state_dir(&self) -> PathBuf { self.data_dir.join("sandbox") }

    /// The `mlc` binary path used for Claude Code's MCP bridge.
    pub fn resolved_mlc_binary(&self) -> PathBuf {
        if let Some(p) = &self.mlc_binary {
            return p.clone();
        }
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("mlc")))
            .unwrap_or_else(|| PathBuf::from("mlc"))
    }
}

impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonConfig")
            .field("data_dir", &self.data_dir)
            .field("socket", &self.socket)
            .field("extra_backends", &self.extra_backends.iter().map(|b| b.provider().to_string()).collect::<Vec<_>>())
            .field("sandbox", &self.sandbox)
            .field("allow_network", &self.allow_network)
            .field("subzero", &self.subzero)
            .finish_non_exhaustive()
    }
}
