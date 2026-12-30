//! # mlc-daemon — `mlcd`
//!
//! Wires every core crate together behind the Unix socket:
//! * [`Daemon::start`] → [`DaemonHandle`] (usable in-process from tests).
//! * One task per connection; a global `broadcast<Event>` bus filtered per
//!   connection by `Subscribe { category }`; lagging clients get `Event::Lagged`.
//! * Every `Request` is implemented (store, VCS, index, policy, auth, agents).
//! * Messages are persisted from events: insert on `MessageCreated`, deltas
//!   applied in memory, upsert on `MessageFinished`, plus a throttled
//!   checkpoint of streaming messages. A message that lands in a room moves the
//!   turns running there below it (`mlc_protocol::timeline`, `Event::MessageCut`).
//! * Agents: one actor per agent (`mlc-agent`) with a [`env`] implementation
//!   backed by store / policy / sandbox / VCS / index. Agents that were not
//!   stopped are respawned (idle) when the daemon restarts.
//! * Permissions and "allow always" approvals are persisted and reloaded;
//!   requests left pending by a previous run are expired on start.
//!
//! Setting conventions handled by the daemon:
//! * `providers.custom` = `Vec<mlc_providers::CustomProviderConfig>`; changing
//!   it re-registers the custom OpenAI-compatible backends.
//! * `auth.api_key.<provider>` (write-only) = API key string for a provider
//!   without subscription OAuth (e.g. `auth.api_key.xai`); `""` removes it.
//!   Same effect as `Request::SetApiKey { provider, key }`, which is preferred.
//! * `vcs.remote.<category>` = the project on a hub that a category belongs to
//!   (set it with `Request::Remote`, which checks the address).

mod adk; // gemini.md Part 2: hosted:google-adk, agents run by Google's ADK
mod agents;
mod attachments; // C4: docs/specs/agentic-ui.md Part 5
pub mod authorize;
pub mod logfile; // mlcd.log: its size limit, and panics written to it (called by main)
pub mod open_files; // the limit of open files, raised at the start (called by main)
mod backends;
mod capabilities; // capabilities §2.2, §7, §8: what Malachite provides, per-agent resolution, native wins
mod catalog; // providers §4: the OpenRouter catalog at run time
mod compaction; // providers §9
mod config;
mod core;
mod cutout_tool; // remove_background: Apple Vision cutouts written into working copies
mod delegate;
mod env;
mod files; // GUI port: read-only project files (ListFiles, ReadFile, Outline)
mod fire; // providers §11: letting agents go
mod fork; // GUI port: ForkRoom
mod grok; // grok.md: hosted:grok-cli, agents on the Grok subscription
mod google; // gemini.md §5: hosted:google-cloud, the Google sign-in
mod storage; // disk space: how much of what, and cleaning
mod resume; // turns a daemon restart cut short continue by themselves
mod gate; // skills spec §7: the permission gate (dedupe, deny memo, retry stop)
mod git_sync; // `main` and a branch of the project's git repository stay the same
mod guardrails; // providers §7: which preset an agent runs with
#[cfg(target_os = "linux")]
pub mod jail; // the sandboxes of the daemon's own programs, and the proof at the start
mod import_t3; // T3 Code history into a #t3 forum per project (mlc_protocol::history)
/// Automatic storage upkeep. Public only so its schedule can be tested (`tests/gc.rs`).
#[doc(hidden)]
pub mod gc;
mod chordinator;
mod defaults; // updates §11: managed defaults
mod handlers;
mod hello; // updates §3.4: the daemon's identity
mod landing; // agents bring branches in and land their own (merge_branch)
mod lifecycle;
mod builds; // build-store.md: builds nobody uses are packed
mod languages; // build-store.md §1: what is known about languages and their tools
mod build_slots; // pragma-engine §10.3: heavy commands of workflow agents take turns
pub mod mac; // pragma-engine §10: what this Mac has left for a swarm
mod manage; // GUI port: posts, messages, clearing, editing and removing agents
mod send_files; // agentic-ui spec: files between agents
mod media; // skills spec §11: send_media, convert_media, media tools, generated media
mod lsp;
mod mcp_servers;
mod memory;
mod merges;
mod ops;
#[doc(hidden)] pub mod perceive; // capabilities §5: sips, PDFKit, textutil, afconvert (public for tests/perceive_tools.rs)
mod processes; // `stop_process`: what an agent left running
mod plans; // skills spec §8: plans, questions and their cards
mod providers; // providers §3-§6: provider keys
mod quiesce; // updates §7.3
mod remote; // a project on a hub: clone, push and pull
mod routing;
mod spawn; // providers §8: agents that spawn agents
mod schedules;
mod skills; // skills spec §3-§4, §9: per-agent shelves, the state machine, skill_run
mod search; // providers §10: web search and fetch
mod server;
mod subzero;
mod system;
mod pragma; // who may be on Pragma, and the model of its workers
mod tuning; // providers §5, §7: effort, presets, per-agent tuning
mod updates; // updates §8: the update service
#[doc(hidden)] pub mod usage; // usage §3-§5: the book, spend, holds, caps (public for the tests' clock and hold hooks)
mod workflow; // phases of focused tasks: workflows
#[doc(hidden)] pub mod watch; // autonomy §2-§3, §8.1: watches, goals, nudges, the coordinator's subscriptions
mod policy_edit; // autonomy §4.4: blocked commands and pre-approvals, edited from the UI and the CLI
mod approvals; // autonomy §5: approval timeouts (the sweeper)

pub use backends::{API_KEY_SETTING_PREFIX, CUSTOM_PROVIDERS_SETTING};
pub use config::{DaemonConfig, SwarmTimes};

use crate::core::Core;
use anyhow::Context;
use mlc_auth::{AuthManager, FileTokenStore, ProviderAuthConfig, TokenStore};
use mlc_policy::Policy;
use mlc_protocol::*;
use mlc_store::Store;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::broadcast;

/// Version reported in `Response::Hello`.
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Entry point.
pub struct Daemon;

impl Daemon {
    /// Open the store, reload state (categories, approvals, agents), bind the
    /// socket and start serving. Must be called inside a Tokio runtime.
    ///
    /// Fails if another daemon answers on the socket; a stale socket file is replaced.
    pub async fn start(mut cfg: DaemonConfig) -> anyhow::Result<DaemonHandle> {
        std::fs::create_dir_all(&cfg.data_dir).with_context(|| format!("create {}", cfg.data_dir.display()))?;
        cfg.data_dir = cfg.data_dir.canonicalize()?;
        // Conversations, the socket and the sign-ins: nothing of it is for the other users of this computer.
        close_to_others(&cfg.data_dir);
        if let Some(parent) = cfg.socket.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        // Exclusive lock on the data dir for the daemon's whole lifetime: two
        // daemons racing on startup would otherwise both pass the socket probe.
        let lock = acquire_data_lock(&cfg.data_dir)?;
        server::claim_socket(&cfg.socket).await?;

        // ── store + crash recovery ──
        let db = cfg.db_path();
        let store = tokio::task::spawn_blocking(move || Store::open(&db)).await??;
        let interrupted = store.finish_streaming_messages(&MessageStatus::Failed { error: spawn::INTERRUPTED.into() })?;
        if !interrupted.is_empty() {
            tracing::info!("marked {} interrupted streaming message(s) as failed", interrupted.len());
        }
        for p in store.list_pending_permissions(None)? {
            store.resolve_permission(p.id, PermissionResolution::Denied { reason: Some("expired: the daemon restarted".into()) })?;
        }

        // ── policy + approvals ──
        let policy = Policy::new();
        if let Err(e) = policy.reload_rules(&cfg.policy_path()) {
            tracing::warn!("policy rules {}: {e}", cfg.policy_path().display());
            // Everything else in it only says what agents are asked about. A folder that was to stay closed would be open.
            if std::fs::read_to_string(cfg.policy_path()).is_ok_and(|t| t.contains("never_read")) {
                anyhow::bail!("Malachite does not start: {} cannot be read ({e}), and it names folders that agents may never read. Repair it first.", cfg.policy_path().display());
            }
        }
        let closed = policy.rules().defaults.closed_folders().map_err(|e| anyhow::anyhow!("Malachite does not start: {e}"))?;
        mlc_policy::never_read(&closed);
        policy.load_approvals(store.list_approvals()?.into_iter().map(|a| mlc_policy::Approval {
            scope: a.scope,
            agent: a.agent,
            category: a.category,
            signature: a.signature,
        }));
        for a in store.list_agents(None)? {
            spawn::act_for_orchestrator(&policy, &a);
        }

        // ── auth + backends ──
        let token_store: Arc<dyn TokenStore> = match &cfg.token_store {
            Some(s) => s.clone(),
            None if std::env::var("MLC_TOKEN_STORE").is_ok_and(|v| v == "keychain") => mlc_auth::default_store(),
            None => Arc::new(FileTokenStore::new(cfg.auth_dir())),
        };
        let auth = AuthManager::new(vec![ProviderAuthConfig::openai(), ProviderAuthConfig::xai()], token_store);
        // A daemon with a data directory of its own (tests, a sandbox) must not pick up the keys exported in the real
        // user's shell files. `MLC_SHELL_HOME` still turns it on on purpose.
        if std::env::var_os("MLC_SHELL_HOME").is_none_or(|h| h.is_empty()) && cfg.data_dir != mlc_protocol::paths::data_dir() {
            auth.set_shell_home(None);
        }
        backends::install_shell_key_policy(&auth, &store);
        // A Vertex AI Express key saved under AI Studio (an import before key shapes were checked) moves to Vertex.
        let moved = auth.rehome_misplaced_keys();
        if moved > 0 {
            tracing::info!("moved {moved} stored key(s) to the provider their shape names");
        }
        let backends = backends::build_backends(&cfg, &auth, &backends::load_custom(&store));

        let socket = cfg.socket.clone();
        let core = Core::new(cfg, store, policy, auth, backends).shared();
        ops::load_categories(&core).await?;

        // ── socket ──
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("close {} to others", socket.display()))?;
        }
        // Before the first agent, and with the socket there: it is one of the things that must be out of reach.
        #[cfg(target_os = "linux")]
        {
            let core = core.clone();
            tokio::task::spawn_blocking(move || jail::prove(&core.cfg)).await?;
        }

        storage::put_back(&core.cfg.data_dir);
        builds::start(&core).await; // before any agent is back: a command without the store finds no build
        resume::split_notices(&core);
        core.unmake_left().await;
        core.restore_agents().await;
        // C2: default routing.toml / agents/chordinator.md (written if missing, kept current), then every project's @chordinator.
        chordinator::write_defaults(&core.cfg);
        chordinator::ensure_all(&core).await;
        subzero::start(&core);
        // Updates (docs/specs/updates.md §8) and managed defaults (§11): background services.
        updates::start(&core);
        defaults::start(&core);
        catalog::start(&core); // providers §4: the OpenRouter catalog refresh
        lsp::start(&core); // docs/specs/lsp.md
        mcp_servers::start(&core); // the owner's MCP servers (docs/specs/mcp.md)
        skills::start(&core); // skills: staging cleanup, held-card recovery, owed deliveries
        let workflows = workflow::find(&core); // before anybody works again: a worker's finish belongs to its workflow
        resume::continue_cut_short(&core, &interrupted);
        workflow::start(&core, workflows); // goes on where a restart cut them (after the cut-short workers were told to continue)
        watch::start(&core); // autonomy §2.3: the event loop and tick of watches, goals and nudges
        approvals::start(&core); // autonomy §5.3: prompts past their deadline take the recommended option
        storage::start(&core); // disk space: what a crash left half removed, cleaning by itself
        let gc_sched = gc::start(&core);
        git_sync::start(&core);

        // ── background tasks ──
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let ck_core = core.clone();
        let checkpoint = tokio::spawn(async move {
            let mut tick = tokio::time::interval(ck_core.cfg.checkpoint_interval.max(std::time::Duration::from_millis(50)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                ck_core.checkpoint_if_dirty().await;
            }
        });
        let run_core = core.clone();
        tokio::spawn(async move {
            server::accept_loop(run_core.clone(), listener).await;
            teardown(&run_core).await;
            checkpoint.abort();
            gc_sched.abort();
            // Said, not only dropped: a process that is being started right now has a copy of the file until it runs.
            let _ = lock.unlock();
            drop(lock);
            let _ = done_tx.send(true);
        });
        tracing::info!("mlcd {DAEMON_VERSION} listening on {}", socket.display());
        Ok(DaemonHandle { core, done: done_rx })
    }
}

/// Name of the lock file in the data dir (contains the owner's pid).
pub const LOCK_FILE: &str = "mlcd.lock";

/// Take `dir` away from the group and from everybody else.
fn close_to_others(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let closed = std::fs::metadata(dir).and_then(|m| {
        let mode = m.permissions().mode() & 0o7777;
        if mode & 0o077 == 0 { Ok(()) } else { std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o077)) }
    });
    if let Err(e) = closed {
        tracing::warn!("other users of this computer may read {}: {e}", dir.display());
    }
}

/// Take the exclusive advisory lock `<data_dir>/mlcd.lock` (flock), or fail
/// fast if another daemon holds it. Released when the returned file is dropped.
fn acquire_data_lock(data_dir: &Path) -> anyhow::Result<std::fs::File> {
    use std::io::Write;
    let path = data_dir.join(LOCK_FILE);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match f.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let pid = std::fs::read_to_string(&path).unwrap_or_default();
            let pid = pid.trim();
            anyhow::bail!(
                "another mlcd is running on {} (pid {})",
                data_dir.display(),
                if pid.is_empty() { "unknown" } else { pid }
            );
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("lock {}", path.display())),
    }
    f.set_len(0)?;
    write!(f, "{}", std::process::id())?;
    let _ = f.flush();
    Ok(f)
}

async fn teardown(core: &Arc<Core>) {
    tracing::info!("mlcd shutting down");
    core.shutting_down.store(true, Ordering::SeqCst);
    core.builds.look_again(); // it sees that there is nothing more to do, and lets go of its store
    // From here on no agent starts and none is handed a message (`Core::start_actor`, `Core::deliver`). The workflows
    // finish the step they are in first: a worker made now is written down, and starts with the next mlcd.
    workflow::stopped(core).await;
    let working = resume::note(core);
    core.stop_agents_where(|_| true).await;
    core.mcp.stop();
    core.lsp.stop();
    resume::note_cut(core, &working);
    subzero::stop(core);
    let c = core.clone();
    let _ = tokio::task::spawn_blocking(move || c.checkpoint_live()).await;
    let rts: Vec<_> = core.cats.read().values().cloned().collect();
    for rt in rts {
        if let Some(w) = rt.watcher.lock().take() {
            drop(w);
        }
        let repo = rt.repo.clone();
        let _ = tokio::task::spawn_blocking(move || repo.checkpoint()).await;
    }
    core.gate.clear_all();
    let _ = std::fs::remove_file(&core.cfg.socket);
    if let Err(e) = core.store.checkpoint() {
        tracing::debug!("store checkpoint: {e}");
    }
}

/// A running daemon. Cloneable; dropping it does not stop the daemon.
#[derive(Clone)]
pub struct DaemonHandle {
    core: Arc<Core>,
    done: tokio::sync::watch::Receiver<bool>,
}

impl DaemonHandle {
    /// Socket the daemon serves.
    pub fn socket_path(&self) -> &Path { &self.core.cfg.socket }
    /// Canonical data dir.
    pub fn data_dir(&self) -> &Path { &self.core.cfg.data_dir }
    /// Working directory the daemon would give `agent` in `category`.
    pub fn workdir(&self, category: CategoryId, agent: AgentId) -> PathBuf { self.core.cfg.workdir(category, agent) }
    /// The daemon's store (read-only inspection in tests/tools).
    pub fn store(&self) -> &Store { &self.core.store }
    /// In-process event bus (every event, unfiltered).
    pub fn subscribe(&self) -> broadcast::Receiver<Event> { self.core.bus.subscribe() }
    /// Handle a request in-process, as if it came over the socket.
    pub async fn request(&self, req: Request) -> Result<Response, RpcError> { handlers::handle(&self.core, req).await }
    pub fn is_running(&self) -> bool { !*self.done.borrow() }
    /// Ask the daemon to shut down (returns immediately).
    pub fn request_shutdown(&self) { self.core.request_shutdown(); }
    /// Wait until the daemon has shut down (e.g. after `Request::Shutdown`).
    pub async fn wait(&self) {
        let mut rx = self.done.clone();
        let _ = rx.wait_for(|d| *d).await;
    }
    /// Shut down gracefully: stop agents (they are respawned on the next
    /// start), flush streaming messages, remove the socket.
    pub async fn shutdown(&self) {
        self.request_shutdown();
        self.wait().await;
    }
}
