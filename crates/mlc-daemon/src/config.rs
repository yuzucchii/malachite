//! Daemon configuration.

use crate::mac::{Mac, RoomyMac, ThisMac};
use mlc_agent::AgentOptions;
use mlc_auth::TokenStore;
use mlc_llm::Backend;
use mlc_protocol::{Millis, paths};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The clocks of the workflows' engine (docs/specs/pragma-engine.md; the section is named with each). Tests make them
/// short.
#[derive(Clone, Debug)]
pub struct SwarmTimes {
    /// §10.2: more agents may start this long after a full ramp without a limit.
    pub ramp: Duration,
    /// §10.2: nothing starts for this long after a rate limit.
    pub limited: Duration,
    /// §10.2: an agent counts with all the memory it may need for this long after its start.
    pub settling: Duration,
    /// §8, §10.4, §11: agents that all go on again (a restart, an outage, a pause) begin this far apart.
    pub apart: Duration,
    /// §10.4: the wait before one agent tries a provider that does not answer, by how often it was tried.
    pub probe_after_ms: fn(u32) -> Millis,
    /// §10.3: a build slot given to Claude Code comes back after this at the latest.
    pub build_slot: Duration,
    /// §13: the longest a task's `check` may take.
    pub check: Duration,
    /// §6: an agent that stopped with an error is brought back after this.
    pub crashed: Duration,
    /// §6: an agent is silent when nothing was heard of it for this long.
    pub silent: Duration,
    /// The same, while it waits for `delegate`.
    pub silent_delegate: Duration,
    /// §6: waits before an agent that could not be started is tried again.
    pub not_started: [Duration; 3],
    /// §5: waits before a refused merge is tried again.
    pub not_merged: [Duration; 2],
    /// §5: times an agent combines its finished work with what was merged before it; then the orchestrator decides.
    pub combines: u8,
    /// §8: questions to the orchestrator are gathered this long.
    pub gather: Duration,
    /// §4: the longest a new phase waits for the end of the orchestrator's turn.
    pub owner_turn: Duration,
}

impl Default for SwarmTimes {
    fn default() -> Self {
        let (s, min) = (Duration::from_secs, |n: u64| Duration::from_secs(60 * n));
        Self {
            ramp: s(10),
            limited: s(30),
            settling: s(20),
            apart: s(2),
            probe_after_ms: mlc_protocol::workflow::faults::probe_after_ms,
            build_slot: min(15),
            check: min(20),
            crashed: s(20),
            silent: min(20),
            silent_delegate: min(45),
            not_started: [s(30), min(2), min(10)],
            not_merged: [s(30), min(2)],
            combines: 2,
            gather: s(20),
            owner_turn: min(10),
        }
    }
}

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
    /// Run agent shell commands inside `sandbox-exec` (default true). Has no effect on Linux, where they always run in the
    /// sandbox.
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
    /// Keep `main` and the git branch of a project's folder the same (`crate::git_sync`), unless the person said
    /// otherwise for that project. Default true; `MLC_GIT_SYNC=0` is for a container, where git does not know the
    /// settings of the person's own.
    pub git_sync: bool,
    /// How often every project's git repository is looked at for new commits (default 2s).
    pub git_look: Duration,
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
    /// What the Mac has left, for the swarms (`crate::mac`). [`DaemonConfig::with_data_dir`]: one that has room.
    pub mac: Arc<dyn Mac>,
    /// The clocks of the workflows' engine.
    pub swarm: SwarmTimes,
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
            git_sync: std::env::var_os("MLC_GIT_SYNC").is_none_or(|v| v != "0"),
            git_look: Duration::from_secs(2),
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
            mac: Arc::new(ThisMac::default()),
            swarm: SwarmTimes::default(),
        }
    }
}

impl DaemonConfig {
    /// Config of a test, rooted at `data_dir` (socket = `data_dir/mlcd.sock`), other fields default. How much memory the
    /// machine has left right now does not decide what a test sees: [`DaemonConfig::mac`] has room.
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self { socket: data_dir.join("mlcd.sock"), data_dir, mac: Arc::new(RoomyMac), ..Self::default() }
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
    /// The build store (docs/specs/build-store.md): packed builds of all agents and projects.
    pub fn builds_dir(&self) -> PathBuf { self.data_dir.join("builds") }
    /// The owner's language presets, and the learned ones (docs/specs/build-store.md §1).
    pub fn languages_dir(&self) -> PathBuf { self.data_dir.join("languages") }
    /// The cargo target dir of an agent (`paths::target_dir` under this data dir).
    pub fn target_dir(&self, cat: mlc_protocol::CategoryId, agent: mlc_protocol::AgentId) -> PathBuf {
        self.category_dir(cat).join("target").join(agent.to_string())
    }
    /// Root of the sandbox's private state (tool caches, per-workdir `$TMPDIR`).
    pub fn sandbox_state_dir(&self) -> PathBuf { self.data_dir.join("sandbox") }

    /// Does a sandbox enclose everything that agents run: the daemon's commands, `claude` and the ADK runners? On macOS the
    /// switches are [`Self::sandbox`] and `MLC_CLAUDE_SANDBOX=0`. On Linux there is none: where it cannot enclose them, no
    /// agent starts ([`may_start`]).
    pub fn enclosed(&self) -> bool {
        cfg!(target_os = "linux") || self.sandbox && mlc_policy::sandbox::sandbox_available() && mlc_claude_code::sandbox::sandbox_default()
    }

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

/// May an agent start on this machine? The error is one sentence for the owner.
pub(crate) fn may_start() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    mlc_jail::ready().map_err(|r| r.0)?;
    Ok(())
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
