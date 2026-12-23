//! The supervisor: one scan thread (proc table + kqueue + enforcement) and the
//! socket server, sharing state behind a mutex. Emits [`SzEvent`]s on a broadcast bus.
//!
//! Each tick: daemons/UI ticks (new children are adopted) → `ProcTable::scan` →
//! estimate deadlines for new processes → lifetimes (bounded past
//! `deadline × grace` / lapsed lease → NeedsAttention + `ProcState::Overdue`;
//! unbounded → NeedsAttention once) → budget violations →
//! `Enforcer::escalate`/`relax`/`tick` → events.
//! Exited processes feed `Estimator::record` (normal exits of root processes only).
//! Shutdown: stop the UI, stop daemons, then TERM/KILL everything still tracked.
//!
//! ## Threads and locking
//! * The scan thread (a plain `std::thread`) owns the kqueue [`ProcWatcher`]
//!   and wakes on kqueue notices or every `scan_interval`. It takes the state
//!   mutex only for the duration of one tick / one batch of notices.
//! * Requests run on Tokio's blocking pool ([`SubZeroHandle::request`]) and
//!   take the same mutex. Some of them block briefly (UI restart).
//! * Events are sent on a `broadcast` channel straight from under the lock
//!   (non-blocking); a lagging subscriber silently loses events.
//!
//! ## Releases (docs/specs/updates.md §7)
//! `ActivateRelease`, `RollbackRelease`, `ListReleases` and `RestartUi` are routed in [`Shared::request`], like
//! the schedule requests, **before** [`Shared::handle`]: they run in `crate::releases` on the blocking pool and
//! reach the supervisor only through the small facade here ([`Shared::with_daemons`],
//! [`Shared::apply_release_to_ui`], [`Shared::restart_ui_with_policy`]), each of which takes the state mutex
//! for one short call. An activation's long part (health check, probation) runs on its own thread and never
//! holds the mutex while it waits.
//!
//! ## Attention and enforcement
//! * `NeedsAttention` is sent once per process (until it is extended), and not
//!   for a process whose tracked parent (same owner, same lifetime) was
//!   already flagged, so `bash -c 'tail -f x'` raises one notice, not two.
//! * Lifetimes never kill. Only the budget (graduated), a human `Kill`,
//!   `ReleaseOwner`, startup reaping and shutdown terminate processes.
//! * Budget enforcement keeps working on the same target process per
//!   (owner, resource) while the violation lasts, so deprioritizing the
//!   heaviest process does not flip-flop to the next one.

use crate::budget::{self, Resource};
use crate::config::Config;
use crate::daemons::{DaemonRunner, DaemonSet, RunnerDelta};
use crate::enforce::{DarwinEffects, Effects, Enforcer};
use crate::estimate::{signature_of, Estimator};
use crate::proc::{darwin, ProcNotice, ProcTable, ProcWatcher};
use crate::releases::{ReleaseRuntime, ReleaseTuning};
use crate::ui::{ReleaseFacts, UiBuilds, UiDelta, UiSupervisor, UI_BINARY};
use mlc_protocol::subzero::*;
use mlc_protocol::{now_ms, ErrorCode, Millis, RpcError};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

/// Event bus capacity (a lagging subscriber loses the oldest events).
const EVENT_CAPACITY: usize = 1024;
/// How often `history.json` is saved (when it changed).
const HISTORY_SAVE_MS: u64 = 30_000;
/// How often daemon headers (`mem=` / `cpu=` limits) are re-read.
const HEADERS_REFRESH_MS: u64 = 5_000;
/// UI stop grace on shutdown.
const UI_STOP_GRACE: Duration = Duration::from_secs(2);
/// Daemon stop grace on shutdown.
const DAEMON_STOP_GRACE: Duration = Duration::from_secs(5);

pub struct SubZero;

impl SubZero {
    /// Start supervising and serving `cfg.socket`. Must be called in a Tokio runtime.
    ///
    /// Fails when another sub-zero already answers on the socket.
    pub async fn start(cfg: Config) -> anyhow::Result<SubZeroHandle> {
        let run = cfg.run.clone().unwrap_or_else(|| ulid::Ulid::new().to_string());
        std::fs::create_dir_all(cfg.subzero_dir())?;

        // Socket first: refuse before touching anything when another sub-zero is live.
        let (listener, socket_ino) = crate::server::bind(&cfg.socket)?;

        let state = match State::new(&cfg, &run) {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&cfg.socket);
                return Err(e);
            }
        };
        let previous = read_state_file(&cfg.state_json());
        if let Some(p) = &previous {
            tracing::info!(previous_run = %p.run, previous_pid = p.pid, "previous sub-zero run");
        }
        let started_ms = now_ms();
        write_state_file(
            &cfg.state_json(),
            &StateFile { run: run.clone(), pid: std::process::id(), started_ms, previous_run: previous.map(|p| p.run) },
        );

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (done, _) = watch::channel(false);
        let schedules = crate::schedules::Scheduler::open(&cfg);
        let shared = Arc::new(Shared {
            schedules,
            cfg: cfg.clone(),
            run: run.clone(),
            started_ms,
            events: events.clone(),
            state: Mutex::new(state),
            shutting: AtomicBool::new(false),
            done,
            socket_ino: AtomicU64::new(socket_ino),
            release: ReleaseRuntime::with_tuning(cfg.release_tuning.clone()),
        });
        shared.state.lock().events = Some(events);
        // Installed mode: the UI follows `releases/current` from the first spawn on, also after a sub-zero restart
        // (without this a restarted sub-zero would fall back to the dev-mode mtime logic until the next activation).
        shared.state.lock().init_release_policy();

        let watcher = ProcWatcher::new()?;
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("subzero-scan".into())
            .spawn(move || scan_loop(thread_shared, watcher))?;
        let sched_shared = shared.clone();
        std::thread::Builder::new()
            .name("subzero-schedules".into())
            .spawn(move || crate::schedules::run_loop(sched_shared))?;

        tokio::spawn(crate::server::accept_loop(shared.clone(), listener));
        // An activation that an earlier sub-zero left unfinished gets an owner again.
        crate::releases::reconcile(&shared);
        tracing::info!(run = %run, socket = %cfg.socket.display(), data_dir = %cfg.data_dir.display(), "sub-zero started");
        Ok(SubZeroHandle { guard: Arc::new(Guard(shared.clone())), shared })
    }
}

/// Cloneable handle (in-process tests, the binary's main). Dropping the last
/// clone starts a shutdown (nothing is left running behind a lost handle).
#[derive(Clone)]
pub struct SubZeroHandle {
    shared: Arc<Shared>,
    #[allow(dead_code)]
    guard: Arc<Guard>,
}

struct Guard(Arc<Shared>);

impl Drop for Guard {
    fn drop(&mut self) { self.0.begin_shutdown("handle dropped"); }
}

impl SubZeroHandle {
    pub fn socket_path(&self) -> &std::path::Path { &self.shared.cfg.socket }
    pub fn run_id(&self) -> &str { &self.shared.run }
    /// Handle a request in-process, exactly as the server would.
    pub async fn request(&self, req: SzRequest) -> Result<SzResponse, RpcError> { self.shared.clone().request(req).await }
    pub fn subscribe(&self) -> broadcast::Receiver<SzEvent> { self.shared.events.subscribe() }
    /// Stop everything (UI, daemons, every supervised process) and wait until done.
    pub async fn shutdown(&self) {
        self.shared.begin_shutdown("shutdown requested");
        self.wait().await;
    }
    /// Wait until sub-zero has shut down.
    pub async fn wait(&self) {
        let mut rx = self.shared.done.subscribe();
        let _ = rx.wait_for(|d| *d).await;
    }
    pub fn config(&self) -> &Config { &self.shared.cfg }
    /// Replace the timings of release activation (health check, probation, waits). Tests make them short.
    pub fn set_release_tuning(&self, tuning: ReleaseTuning) { self.shared.release.set_tuning(tuning); }
}

// ───────────────────────────── shared state ─────────────────────────────

pub(crate) struct Shared {
    pub(crate) cfg: Config,
    pub(crate) run: String,
    started_ms: Millis,
    pub(crate) events: broadcast::Sender<SzEvent>,
    state: Mutex<State>,
    shutting: AtomicBool,
    pub(crate) done: watch::Sender<bool>,
    /// Inode of the socket we bound (only that file is removed on shutdown).
    socket_ino: AtomicU64,
    /// Schedules: store, loop and outbox (`crate::schedules`). Own lock, never
    /// held together with `state`.
    pub(crate) schedules: crate::schedules::Scheduler,
    /// Release activation: timings and the one-activation-at-a-time book (`crate::releases`). Own locks, never
    /// held together with `state`.
    pub(crate) release: ReleaseRuntime,
}

impl Shared {
    pub(crate) fn begin_shutdown(&self, why: &str) {
        if !self.shutting.swap(true, Ordering::SeqCst) {
            tracing::info!("sub-zero shutting down: {why}");
        }
    }

    pub(crate) fn is_shutting(&self) -> bool { self.shutting.load(Ordering::SeqCst) }

    pub(crate) async fn request(self: Arc<Self>, req: SzRequest) -> Result<SzResponse, RpcError> {
        match req {
            SzRequest::Hello { .. } => Ok(hello()),
            SzRequest::Subscribe => Ok(SzResponse::Ok),
            SzRequest::Shutdown => {
                self.begin_shutdown("Shutdown request");
                Ok(SzResponse::Ok)
            }
            req => {
                if self.is_shutting() {
                    return Err(RpcError::new(ErrorCode::Unavailable, "sub-zero is shutting down"));
                }
                if is_release_request(&req) {
                    return tokio::task::spawn_blocking(move || crate::releases::handle(&self, req))
                        .await
                        .unwrap_or_else(|e| Err(RpcError::internal(format!("request task failed: {e}"))));
                }
                if is_schedule_request(&req) {
                    return tokio::task::spawn_blocking(move || self.schedules.request(req, &self.events))
                        .await
                        .unwrap_or_else(|e| Err(RpcError::internal(format!("request task failed: {e}"))));
                }
                tokio::task::spawn_blocking(move || self.handle(req))
                    .await
                    .unwrap_or_else(|e| Err(RpcError::internal(format!("request task failed: {e}"))))
            }
        }
    }

    /// A fired schedule's process: supervised like one a spawner reported.
    /// A command that already exited is not an error.
    pub(crate) fn register_spawn(&self, pid: u32, owner: ProcOwner, deadline_ms: Millis, signature: String) {
        let req = SzRequest::Register { pid, owner, lifetime: LifetimeKind::Bounded, deadline_ms: Some(deadline_ms), signature: Some(signature) };
        if let Err(e) = self.handle(req) {
            tracing::debug!(pid, "registering a fired schedule: {e}");
        }
    }

    /// Terminate whatever `owner` still has (graduated, short grace).
    pub(crate) fn release(&self, owner: &ProcOwner) {
        let mut st = self.state.lock();
        st.release_owner(owner, now_ms());
    }

    /// Deadline a matching `rules.toml` rule gives a command (× the grace
    /// factor, where the supervisor would call it overdue). Built-in
    /// estimates and learned history don't shorten a schedule's deadline.
    pub(crate) fn schedule_timeout(&self, words: &[String]) -> Option<Duration> {
        let st = self.state.lock();
        let est = st.estimator.estimate(words, &signature_of(words));
        match (&est.source, est.timeout_ms) {
            (EstimateSource::Rule { pattern }, Some(ms)) if !pattern.starts_with("builtin:") => {
                let grace = self.cfg.grace_factor.max(1.0) as f64;
                Some(Duration::from_millis((ms as f64 * grace) as u64))
            }
            _ => None,
        }
    }

    fn status(&self, st: &State) -> SzStatus {
        let live: Vec<&ProcInfo> = st.live().collect();
        SzStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            run: self.run.clone(),
            pid: std::process::id(),
            started_ms: self.started_ms,
            launchd: self.cfg.launchd,
            procs: live.len() as u32,
            overdue: live.iter().filter(|p| p.state == ProcState::Overdue).count() as u32,
            unbounded: live.iter().filter(|p| p.lifetime == LifetimeKind::Unbounded).count() as u32,
        }
    }

    /// Run `f` on the daemon runner (one short call under the state mutex). `None` when this sub-zero does not
    /// run daemons.
    pub(crate) fn with_daemons<R>(&self, f: impl FnOnce(&mut DaemonRunner) -> R) -> Option<R> {
        let mut st = self.state.lock();
        st.daemons.as_mut().map(f)
    }

    /// Pid of the UI process sub-zero runs, if any.
    pub(crate) fn ui_pid(&self) -> Option<u32> { self.state.lock().ui.as_ref().and_then(|u| u.pid()) }

    /// Tell the UI supervisor which release is active (`None`: dev mode), publish what the policy decided
    /// (`UiFellBack`, `UiBuildChanged`) and restart the UI when it must run another build: `current` changed, or
    /// the running UI is not the current build. A UI whose build is unchanged is never disturbed (`force` restarts
    /// it anyway). No UI (tests) or an UI nobody launched: nothing to restart.
    pub(crate) fn apply_release_to_ui(&self, facts: Option<ReleaseFacts>, force: bool) -> anyhow::Result<()> {
        let mut st = self.state.lock();
        let Some(ui) = st.ui.as_mut() else { return Ok(()) };
        let before = ui.builds().current_id();
        // Back to dev mode while the UI runs a build imported from a release: it must be replaced at the next
        // spawn by the dev-mode logic, so the UI is restarted even though `current` has not moved yet.
        let leaving_release = facts.is_none()
            && before.as_deref().and_then(|id| ui.builds().get(id).ok()).is_some_and(|b| b.origin == UiOrigin::Shipped && b.release.is_some());
        let delta = ui.set_release(facts)?;
        st.apply_ui_delta(delta);
        let Some(ui) = st.ui.as_mut() else { return Ok(()) };
        let after = ui.builds().current_id();
        let wrong_build = ui.running_build().is_some_and(|running| after.as_deref() != Some(running));
        if force || leaving_release || before != after || wrong_build {
            let delta = ui.restart()?;
            st.apply_ui_delta(delta);
        }
        Ok(())
    }

    /// `RestartUi`: re-run the custom-vs-default policy for `facts` and restart the UI. Unlike `ApplyUiBuild`
    /// this records no acceptance of a build.
    pub(crate) fn restart_ui_with_policy(&self, facts: Option<ReleaseFacts>) -> Result<(), RpcError> {
        if self.state.lock().ui.is_none() {
            return Err(RpcError::new(ErrorCode::Unavailable, "this sub-zero does not run the UI"));
        }
        self.apply_release_to_ui(facts, true).map_err(RpcError::internal)
    }

    /// Blocking request handling (Tokio blocking pool).
    fn handle(&self, req: SzRequest) -> Result<SzResponse, RpcError> {
        let mut st = self.state.lock();
        let now = now_ms();
        match req {
            SzRequest::Hello { .. } => Ok(hello()),
            // Release requests are routed in `Shared::request` (they wait, so they must not hold this mutex).
            SzRequest::ActivateRelease { .. } | SzRequest::RollbackRelease | SzRequest::ListReleases | SzRequest::RestartUi => {
                Err(RpcError::internal("release requests are routed by Shared::request"))
            }
            SzRequest::Subscribe | SzRequest::Shutdown => Ok(SzResponse::Ok),
            SzRequest::Status => Ok(SzResponse::Status(self.status(&st))),
            SzRequest::ListProcs { owner } => {
                let mut v: Vec<ProcInfo> =
                    st.live().filter(|p| owner.as_ref().is_none_or(|o| &p.owner == o)).cloned().collect();
                v.sort_by_key(|p| (p.started_ms, p.key));
                Ok(SzResponse::Procs(v))
            }
            SzRequest::Register { pid, owner, lifetime, deadline_ms, signature } => {
                let key = st
                    .table
                    .register(pid, owner, lifetime, deadline_ms, signature)
                    .ok_or_else(|| RpcError::not_found(format!("live process {pid} of this user")))?;
                st.to_watch.push(pid);
                // Re-estimate a re-attributed process from scratch.
                if let Some(s) = st.sup.get_mut(&key) {
                    s.prepared = false;
                    s.overdue_at = None;
                }
                st.prepare(key, now);
                st.sync_state(key);
                Ok(SzResponse::Proc(st.info(&key)?))
            }
            SzRequest::RenewLease { owner, lease_ms } => {
                st.renew_lease(&owner, now.saturating_add(lease_ms));
                Ok(SzResponse::Ok)
            }
            SzRequest::ReleaseOwner { owner } => {
                st.release_owner(&owner, now);
                Ok(SzResponse::Ok)
            }
            SzRequest::Extend { key, by_ms } => {
                st.extend(key, by_ms, now)?;
                Ok(SzResponse::Proc(st.info(&key)?))
            }
            SzRequest::Kill { key } => {
                st.kill(key, now)?;
                Ok(SzResponse::Proc(st.info(&key)?))
            }
            SzRequest::PromoteToDaemon { key, name } => {
                let argv = st.info(&key)?.argv;
                st.daemon_set.write_promoted(&name, &argv).map_err(bad)?;
                let info = st.daemon_info(&name)?;
                st.emit(SzEvent::DaemonChanged(info.clone()));
                Ok(SzResponse::Daemon(info))
            }
            SzRequest::Budget => Ok(SzResponse::Budget(st.compute_usage())),
            SzRequest::SetBudget { overrides } => {
                if overrides.cpu_cores.is_some_and(|c| !c.is_finite() || c <= 0.0) {
                    return Err(RpcError::bad_request("cpu_cores must be a positive number"));
                }
                budget::save_overrides(&self.cfg.config_toml(), &overrides).map_err(RpcError::internal)?;
                st.budget = budget::derive(&st.hw, &overrides);
                st.overrides = overrides;
                st.cpu_strikes.clear();
                let usage = st.compute_usage();
                st.last_budget_emit = now;
                st.last_budget = Some(usage.clone());
                st.emit(SzEvent::BudgetUpdated(usage.clone()));
                Ok(SzResponse::Budget(usage))
            }
            SzRequest::ListDaemons => Ok(SzResponse::Daemons(st.daemon_list())),
            SzRequest::EnableDaemon { name } => {
                st.daemon_set.enable(&name).map_err(bad)?;
                let info = st.daemon_info(&name)?;
                st.emit(SzEvent::DaemonChanged(info.clone()));
                Ok(SzResponse::Daemon(info))
            }
            SzRequest::DisableDaemon { name } => {
                st.daemon_set.disable(&name).map_err(bad)?;
                let info = st.daemon_info(&name)?;
                st.emit(SzEvent::DaemonChanged(info.clone()));
                Ok(SzResponse::Daemon(info))
            }
            SzRequest::RestartDaemon { name } => {
                let Some(runner) = st.daemons.as_mut() else {
                    return Err(RpcError::new(ErrorCode::Unavailable, "this sub-zero does not run daemons"));
                };
                runner.restart(&name).map_err(bad)?;
                Ok(SzResponse::Daemon(st.daemon_info(&name)?))
            }
            SzRequest::ListUiBuilds => Ok(SzResponse::UiBuilds(st.builds().list().map_err(RpcError::internal)?)),
            SzRequest::StageUiBuild { binary, note } => {
                let b = st.builds().stage(&binary, note).map_err(bad)?;
                if let Err(e) = st.builds().prune() {
                    tracing::warn!("pruning UI builds: {e:#}");
                }
                st.emit(SzEvent::UiBuildChanged(b.clone()));
                Ok(SzResponse::UiBuild(b))
            }
            SzRequest::ApplyUiBuild { id } => {
                let old = st.builds().current_id();
                let b = st.builds().apply(&id).map_err(bad)?;
                if let Some(old) = old.filter(|o| *o != id)
                    && let Ok(ob) = st.builds().get(&old)
                {
                    st.emit(SzEvent::UiBuildChanged(ob));
                }
                st.emit(SzEvent::UiBuildChanged(b.clone()));
                st.restart_ui()?;
                Ok(SzResponse::UiBuild(st.builds().get(&id).unwrap_or(b)))
            }
            SzRequest::RollbackUi => {
                let (from, to) = st.builds().rollback().map_err(bad)?;
                for id in [&from, &to] {
                    if let Ok(b) = st.builds().get(id) {
                        st.emit(SzEvent::UiBuildChanged(b));
                    }
                }
                st.restart_ui()?;
                Ok(SzResponse::UiBuild(st.builds().get(&to).map_err(RpcError::internal)?))
            }
            SzRequest::LaunchUi { args } => {
                let Some(ui) = st.ui.as_mut() else {
                    return Err(RpcError::new(ErrorCode::Unavailable, "this sub-zero does not run the UI"));
                };
                let delta = ui.launch(args).map_err(RpcError::internal)?;
                st.apply_ui_delta(delta);
                Ok(SzResponse::Ok)
            }
            // Schedules have their own lock (`crate::schedules`).
            req @ (SzRequest::ScheduleAdd { .. }
            | SzRequest::ScheduleList
            | SzRequest::ScheduleRemove { .. }
            | SzRequest::SchedulePause { .. }
            | SzRequest::ScheduleResume { .. }
            | SzRequest::ScheduleUndelivered
            | SzRequest::ScheduleDelivered { .. }) => {
                drop(st);
                self.schedules.request(req, &self.events)
            }
        }
    }
}

fn is_release_request(req: &SzRequest) -> bool {
    matches!(req, SzRequest::ActivateRelease { .. } | SzRequest::RollbackRelease | SzRequest::ListReleases | SzRequest::RestartUi)
}

fn is_schedule_request(req: &SzRequest) -> bool {
    matches!(
        req,
        SzRequest::ScheduleAdd { .. }
            | SzRequest::ScheduleList
            | SzRequest::ScheduleRemove { .. }
            | SzRequest::SchedulePause { .. }
            | SzRequest::ScheduleResume { .. }
            | SzRequest::ScheduleUndelivered
            | SzRequest::ScheduleDelivered { .. }
    )
}

fn hello() -> SzResponse {
    SzResponse::Hello {
        protocol_version: SUBZERO_PROTOCOL_VERSION,
        version: env!("CARGO_PKG_VERSION").to_string(),
        build: Some(mlc_protocol::build::current("subzero")),
    }
}

fn bad(e: anyhow::Error) -> RpcError { RpcError::bad_request(format!("{e:#}")) }

fn is_exited(s: &ProcState) -> bool { matches!(s, ProcState::Exited { .. }) }

fn mtime(p: &Path) -> Option<std::time::SystemTime> { std::fs::metadata(p).and_then(|m| m.modified()).ok() }

// ───────────────────────────── state file ─────────────────────────────

#[derive(Serialize, Deserialize, Debug, Clone)]
struct StateFile {
    run: String,
    pid: u32,
    started_ms: Millis,
    #[serde(default)]
    previous_run: Option<String>,
}

fn read_state_file(path: &Path) -> Option<StateFile> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_state_file(path: &Path, s: &StateFile) {
    let res = serde_json::to_vec_pretty(s)
        .map_err(anyhow::Error::from)
        .and_then(|b| crate::budget::write_atomic(path, &b));
    if let Err(e) = res {
        tracing::warn!(path = %path.display(), "cannot write sub-zero state: {e:#}");
    }
}

// ───────────────────────────── per-process bookkeeping ─────────────────────────────

/// What the supervisor adds on top of the table's entry.
#[derive(Default, Debug)]
struct Sup {
    /// Estimate / lease defaults filled in.
    prepared: bool,
    /// Bounded: overdue after this (deadline × grace).
    overdue_at: Option<Millis>,
    /// Lifetime overdue right now (past grace / lease lapsed).
    overdue: bool,
    /// `NeedsAttention` sent (or suppressed because the parent's was).
    attention_sent: bool,
    /// Terminated by release / shutdown: the KILL step is not announced.
    quiet: bool,
    /// Last announced (state, deadline, lifetime, mem, cpu).
    emitted: Option<(ProcState, Option<Millis>, LifetimeKind, u64, f32)>,
}

struct State {
    cfg: Config,
    table: ProcTable,
    sup: HashMap<ProcKey, Sup>,
    enforcer: Enforcer<DarwinEffects>,
    estimator: Estimator,
    daemon_set: DaemonSet,
    daemons: Option<DaemonRunner>,
    ui_builds: UiBuilds,
    ui: Option<UiSupervisor>,
    hw: Hardware,
    overrides: BudgetOverrides,
    budget: Budget,
    cpu_strikes: HashMap<ProcOwner, u32>,
    /// Budget enforcement target per (owner, is_cpu).
    targets: HashMap<(ProcOwner, bool), ProcKey>,
    /// Owner-level lease expiry (RenewLease).
    leases: HashMap<ProcOwner, Millis>,
    daemon_headers: HashMap<String, DaemonHeader>,
    headers_at: Millis,
    last_budget: Option<BudgetUsage>,
    last_budget_emit: Millis,
    last_history_save: Millis,
    /// Pids the scan thread must add to the kqueue.
    to_watch: Vec<u32>,
    events: Option<broadcast::Sender<SzEvent>>,
    first_scan_done: bool,
    /// Orphans reaped at start; daemons wait until they are gone (or the deadline).
    reaped: HashSet<ProcKey>,
    hold_daemons_until: Millis,
    /// `data_dir` is the default (real) instance: a tagged process without a
    /// visible `MLC_HOME` is ours.
    default_home: bool,
    /// `rules.toml` mtime last loaded, and when it was last checked.
    rules_mtime: Option<std::time::SystemTime>,
    rules_checked: Millis,
}

fn same_path(a: &str, b: &Path) -> bool {
    let b = b.to_string_lossy();
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

impl State {
    fn new(cfg: &Config, run: &str) -> anyhow::Result<Self> {
        let mut table = ProcTable::new(run);
        table.set_home(Some(cfg.data_dir.to_string_lossy().into_owned()));
        let estimator = Estimator::open(&cfg.subzero_dir())?;
        let hw = darwin::hardware();
        let overrides = match budget::load_overrides(&cfg.config_toml()) {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("invalid {}: {e:#}; using hardware defaults", cfg.config_toml().display());
                BudgetOverrides::default()
            }
        };
        let budget = budget::derive(&hw, &overrides);
        let daemon_set = DaemonSet::new(cfg.daemons_dir());
        // The shipped scripts exist even without `subzero install` (writing one
        // never enables it, and user edits are never overwritten), so
        // `mlc daemon` can enable mlcd on any supervised data dir.
        if cfg.run_daemons
            && let Err(e) = daemon_set.ensure_defaults()
        {
            tracing::warn!("writing the default daemon scripts: {e:#}");
        }
        let bin_dir = cfg.resolved_bin_dir();
        let daemons = cfg
            .run_daemons
            .then(|| DaemonRunner::new(DaemonSet::new(cfg.daemons_dir()), bin_dir.clone(), run.to_string()));
        let ui = cfg.run_ui.then(|| {
            let shipped = bin_dir.join(UI_BINARY);
            UiSupervisor::new(UiBuilds::new(cfg.ui_builds_dir()), Some(shipped), run.to_string())
        });
        let default_home = dirs::data_dir().is_some_and(|d| same_path(&d.join("malachite").to_string_lossy(), &cfg.data_dir));
        Ok(Self {
            cfg: cfg.clone(),
            table,
            sup: HashMap::new(),
            enforcer: Enforcer::new(cfg.enforce.clone(), DarwinEffects),
            estimator,
            daemon_set,
            daemons,
            ui_builds: UiBuilds::new(cfg.ui_builds_dir()),
            ui,
            hw,
            overrides,
            budget,
            cpu_strikes: HashMap::new(),
            targets: HashMap::new(),
            leases: HashMap::new(),
            daemon_headers: HashMap::new(),
            headers_at: 0,
            last_budget: None,
            last_budget_emit: 0,
            last_history_save: now_ms(),
            to_watch: Vec::new(),
            events: None,
            first_scan_done: false,
            reaped: HashSet::new(),
            hold_daemons_until: 0,
            default_home,
            rules_mtime: mtime(&cfg.subzero_dir().join("rules.toml")),
            rules_checked: now_ms(),
        })
    }

    fn emit(&self, ev: SzEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(ev);
        }
    }

    fn live(&self) -> impl Iterator<Item = &ProcInfo> {
        self.table.iter().map(|t| &t.info).filter(|i| !is_exited(&i.state))
    }

    fn is_live(&self, key: &ProcKey) -> bool { self.table.get(key).is_some_and(|t| !is_exited(&t.info.state)) }

    fn info(&self, key: &ProcKey) -> Result<ProcInfo, RpcError> {
        self.table
            .get(key)
            .map(|t| t.info.clone())
            .ok_or_else(|| RpcError::not_found(format!("supervised process {} (start {})", key.pid, key.start_us)))
    }

    fn builds(&self) -> &UiBuilds { self.ui.as_ref().map(|u| u.builds()).unwrap_or(&self.ui_builds) }

    fn daemon_list(&self) -> Vec<DaemonInfo> {
        match &self.daemons {
            Some(r) => r.info(),
            None => self.daemon_set.list().unwrap_or_default(),
        }
    }

    fn daemon_info(&self, name: &str) -> Result<DaemonInfo, RpcError> {
        self.daemon_list().into_iter().find(|d| d.name == name).ok_or_else(|| RpcError::not_found(format!("daemon `{name}`")))
    }

    /// Live tracked pid → key (for parent lookups).
    fn live_by_pid(&self) -> HashMap<u32, ProcKey> {
        self.live().map(|i| (i.key.pid, i.key)).collect()
    }

    /// `key` plus its live tracked descendants (by current parent pid).
    fn subtree(&self, key: ProcKey) -> Vec<ProcKey> {
        let mut children: HashMap<u32, Vec<ProcKey>> = HashMap::new();
        for i in self.live() {
            if i.key.start_us >= key.start_us {
                children.entry(i.ppid).or_default().push(i.key);
            }
        }
        let mut out = vec![key];
        let mut i = 0;
        while i < out.len() {
            if let Some(c) = children.get(&out[i].pid) {
                for k in c {
                    if !out.contains(k) {
                        out.push(*k);
                    }
                }
            }
            i += 1;
        }
        out
    }

    // ── new processes ──

    /// Fill in signature, estimate / deadline / overdue time and lease for a
    /// newly tracked process. Idempotent.
    fn prepare(&mut self, key: ProcKey, now: Millis) {
        let Some(t) = self.table.get(&key) else { return };
        if is_exited(&t.info.state) || self.sup.get(&key).is_some_and(|s| s.prepared) {
            return;
        }
        let info = t.info.clone();
        let lease = t.lease_until_ms;
        let grace = self.cfg.grace_factor.max(1.0) as f64;
        let mut sig = info.signature.clone();
        if sig.is_empty() {
            sig = signature_of(&info.argv);
        }
        let mut lifetime = info.lifetime;
        let mut deadline = info.deadline_ms;
        let mut estimate = info.estimate.clone();
        let mut overdue_at = None;
        let mut lease_until = lease;
        match lifetime {
            LifetimeKind::Bounded => {
                // A descendant sharing its parent's deadline also shares its overdue time.
                let parent = self.live_by_pid().get(&info.ppid).copied().filter(|p| p.start_us <= key.start_us);
                let inherited = parent.and_then(|p| {
                    let pt = self.table.get(&p)?;
                    let ps = self.sup.get(&p)?;
                    (pt.info.owner == info.owner && pt.info.deadline_ms == deadline && deadline.is_some())
                        .then_some(ps.overdue_at)
                        .flatten()
                });
                match deadline {
                    Some(d) => {
                        overdue_at = inherited.or_else(|| {
                            let timeout = d.saturating_sub(info.started_ms);
                            Some(info.started_ms.saturating_add((timeout as f64 * grace) as u64))
                        });
                    }
                    None => {
                        let est = self.estimator.estimate(&info.argv, &sig);
                        estimate = est.source;
                        match est.timeout_ms {
                            Some(ms) => {
                                deadline = Some(info.started_ms.saturating_add(ms));
                                overdue_at = Some(info.started_ms.saturating_add((ms as f64 * grace) as u64));
                            }
                            None => lifetime = LifetimeKind::Unbounded,
                        }
                    }
                }
            }
            LifetimeKind::Lease => {
                if lease_until.is_none() {
                    let owner_lease = self.leases.get(&info.owner).copied();
                    lease_until = Some(
                        owner_lease.unwrap_or_else(|| now.saturating_add(self.cfg.default_lease.as_millis() as u64)),
                    );
                }
            }
            LifetimeKind::Unbounded | LifetimeKind::Daemon => {}
        }
        if let Some(t) = self.table.get_mut(&key) {
            t.info.signature = sig;
            t.info.lifetime = lifetime;
            t.info.deadline_ms = if lifetime == LifetimeKind::Bounded { deadline } else { None };
            t.info.estimate = estimate;
            t.lease_until_ms = lease_until;
        }
        let s = self.sup.entry(key).or_default();
        s.prepared = true;
        s.overdue_at = overdue_at;
    }

    /// Current wire state of a live process: enforcement stage, else lifetime overdue, else running.
    fn effective_state(&self, key: &ProcKey) -> ProcState {
        if let Some(s) = self.enforcer.stage(key) {
            return s;
        }
        if self.sup.get(key).is_some_and(|s| s.overdue) { ProcState::Overdue } else { ProcState::Running }
    }

    fn snapshot(info: &ProcInfo) -> (ProcState, Option<Millis>, LifetimeKind, u64, f32) {
        (info.state.clone(), info.deadline_ms, info.lifetime, info.mem_bytes, info.cpu_cores)
    }

    /// Re-derive the wire state of a live process and announce a change.
    fn sync_state(&mut self, key: ProcKey) {
        if !self.is_live(&key) {
            return;
        }
        let state = self.effective_state(&key);
        if let Some(t) = self.table.get_mut(&key) {
            t.info.state = state;
        }
        self.announce_update(key, false);
    }

    /// Send `ProcUpdated` when the state / deadline / lifetime differ from what
    /// was last announced, or (`usage`) when mem moved ±10% / cpu ±0.25 cores.
    fn announce_update(&mut self, key: ProcKey, usage: bool) {
        let Some(t) = self.table.get(&key) else { return };
        let snap = Self::snapshot(&t.info);
        let Some(s) = self.sup.get_mut(&key) else { return };
        let Some(prev) = &s.emitted else { return };
        let meta_changed = prev.0 != snap.0 || prev.1 != snap.1 || prev.2 != snap.2;
        let usage_changed = usage && {
            let mem = if prev.3 == 0 { snap.3 > 0 } else { (snap.3 as f64 - prev.3 as f64).abs() > prev.3 as f64 * 0.10 };
            mem || (snap.4 - prev.4).abs() >= 0.25
        };
        if meta_changed || usage_changed {
            s.emitted = Some(snap);
            let info = t.info.clone();
            self.emit(SzEvent::ProcUpdated(info));
        }
    }

    fn announce_started(&mut self, key: ProcKey) {
        let Some(t) = self.table.get(&key) else { return };
        let mut info = t.info.clone();
        if is_exited(&info.state) {
            info.state = ProcState::Running;
        }
        let s = self.sup.entry(key).or_default();
        if s.emitted.is_some() {
            return;
        }
        s.emitted = Some(Self::snapshot(&info));
        self.emit(SzEvent::ProcStarted(info));
    }

    // ── exits ──

    fn on_exit(&mut self, key: ProcKey, state: ProcState, now: Millis) {
        // Announce the start of a process that exited before its first scan.
        if self.sup.get(&key).is_none_or(|s| s.emitted.is_none()) {
            self.prepare(key, now);
            self.announce_started(key);
        }
        self.enforcer.forget(&key);
        self.targets.retain(|_, k| *k != key);
        self.reaped.remove(&key);
        let sup = self.sup.remove(&key);
        let Some(info) = self.table.get(&key).map(|t| t.info.clone()) else { return };
        let enforced = sup.as_ref().is_some_and(|s| s.quiet);
        if matches!(state, ProcState::Exited { code: Some(0), signal: None })
            && info.lifetime == LifetimeKind::Bounded
            && info.tracked_via != TrackedVia::Ancestry
            && !enforced
            && !info.signature.is_empty()
        {
            self.estimator.record(&info.signature, now.saturating_sub(info.started_ms));
        }
        if let Some(d) = self.daemons.as_mut() {
            d.on_exit(key.pid, &state);
        }
        if let Some(u) = self.ui.as_mut() {
            let delta = u.on_exit(key.pid, &state, now);
            self.apply_ui_delta(delta);
        }
        self.emit(SzEvent::ProcExited { key, owner: info.owner, state });
    }

    fn on_notices(&mut self, notices: Vec<ProcNotice>, now: Millis) {
        for n in notices {
            match n {
                ProcNotice::Forked { pid } => {
                    let keys = self.table.track_descendants(pid);
                    self.to_watch.extend(keys.iter().map(|k| k.pid));
                }
                ProcNotice::Exited { pid, status } => match self.table.mark_exited(pid, status) {
                    Some((key, state)) => self.on_exit(key, state, now),
                    None => {
                        let state = crate::proc::exit_state(status);
                        if let Some(d) = self.daemons.as_mut() {
                            d.on_exit(pid, &state);
                        }
                        if let Some(u) = self.ui.as_mut() {
                            let delta = u.on_exit(pid, &state, now);
                            self.apply_ui_delta(delta);
                        }
                    }
                },
            }
        }
    }

    // ── launched children ──

    fn adopt(&mut self, pid: u32, owner: ProcOwner) {
        if self.table.adopt_launched(pid, owner.clone(), LifetimeKind::Daemon).is_some() {
            self.to_watch.push(pid);
        } else {
            tracing::warn!(pid, owner = %owner, "could not adopt a process sub-zero launched");
        }
    }

    fn apply_ui_delta(&mut self, delta: UiDelta) {
        if let Some(pid) = delta.started {
            self.adopt(pid, ProcOwner::Ui);
        }
        for ev in delta.events {
            self.emit(ev);
        }
    }

    fn apply_daemon_delta(&mut self, delta: RunnerDelta) {
        for (name, pid) in delta.started {
            self.adopt(pid, ProcOwner::Daemon(name));
        }
        for info in delta.changed {
            self.emit(SzEvent::DaemonChanged(info));
        }
        for ev in delta.events {
            self.emit(ev);
        }
    }

    /// At start: apply the §10.2 UI policy for `releases/current` (no restart: the UI is not running yet). Dev
    /// mode (no `current`) leaves the supervisor on the mtime-based logic.
    fn init_release_policy(&mut self) {
        let facts = crate::releases::current_facts(&self.cfg.data_dir);
        let Some(ui) = self.ui.as_mut() else { return };
        // `None` (dev mode) is told to the UI supervisor too: it is what lets it drop a release import that an
        // earlier run left behind when it rolled back to dev mode.
        match ui.set_release(facts) {
            Ok(delta) => self.apply_ui_delta(delta),
            Err(e) => tracing::warn!("UI policy for the active release: {e:#}"),
        }
    }

    fn restart_ui(&mut self) -> Result<(), RpcError> {
        if let Some(ui) = self.ui.as_mut() {
            let delta = ui.restart().map_err(RpcError::internal)?;
            self.apply_ui_delta(delta);
        }
        Ok(())
    }

    // ── the tick ──

    fn tick(&mut self, now: Millis) {
        // Before daemons start, so a foreign mlcd is on its way out (and holds
        // them back) before the supervised one races it for the lock.
        // Cheap: one lstat, one tiny read, one proc_pidinfo.
        self.check_foreign_mlcd(now);
        let hold = !self.first_scan_done
            || (!self.reaped.is_empty() && now < self.hold_daemons_until);
        if !hold {
            if let Some(d) = self.daemons.as_mut() {
                let delta = d.tick(now);
                self.apply_daemon_delta(delta);
            }
            if let Some(u) = self.ui.as_mut() {
                let delta = u.tick(now);
                self.apply_ui_delta(delta);
            }
        }
        self.scan(now);
        if !self.first_scan_done {
            self.first_scan_done = true;
            if self.cfg.reap_orphans {
                self.reap_orphans(now);
            }

        }
        self.lifetimes(now);
        self.enforce_budget(now);
        for (key, action) in self.enforcer.tick(now) {
            let quiet = self.sup.get(&key).is_some_and(|s| s.quiet);
            if !quiet && let Some(t) = self.table.get(&key) {
                let owner = t.info.owner.clone();
                self.emit(SzEvent::Enforced { key, owner, action, reason: "still running after SIGTERM".into() });
            }
            self.sync_state(key);
        }
        self.table.prune(now, self.cfg.keep_exited.as_millis() as u64);
        if now.saturating_sub(self.rules_checked) >= HEADERS_REFRESH_MS {
            self.rules_checked = now;
            self.reload_rules_if_changed();
        }
        if now.saturating_sub(self.last_history_save) >= HISTORY_SAVE_MS {
            self.last_history_save = now;
            if let Err(e) = self.estimator.save() {
                tracing::warn!("saving duration history: {e:#}");
            }
        }
    }

    /// Pick up edits to `subzero/rules.toml` (a broken file keeps the old rules).
    fn reload_rules_if_changed(&mut self) {
        let m = mtime(&self.cfg.subzero_dir().join("rules.toml"));
        if m == self.rules_mtime {
            return;
        }
        self.rules_mtime = m;
        match self.estimator.reload_rules() {
            Ok(()) => tracing::info!("reloaded rules.toml ({} rules)", self.estimator.rules().len()),
            Err(e) => tracing::warn!("rules.toml not reloaded, keeping the previous rules: {e:#}"),
        }
    }

    fn scan(&mut self, now: Millis) {
        let delta = self.table.scan(now);
        let mut started = delta.started;
        started.sort_by_key(|k| (k.start_us, k.pid));
        started.dedup();
        for key in started {
            if self.table.get(&key).is_none_or(|t| is_exited(&t.info.state)) {
                // Exited before its first scan: `on_exit` announces start + exit.
                continue;
            }
            self.prepare(key, now);
            let state = self.effective_state(&key);
            if let Some(t) = self.table.get_mut(&key) {
                t.info.state = state;
            }
            self.to_watch.push(key.pid);
            self.announce_started(key);
        }
        for (key, state) in delta.exited {
            self.on_exit(key, state, now);
        }
        for key in delta.updated {
            self.announce_update(key, true);
        }
    }

    /// Bounded past grace / lapsed lease → Overdue + NeedsAttention; unbounded →
    /// NeedsAttention. Never kills.
    fn lifetimes(&mut self, now: Millis) {
        let by_pid = self.live_by_pid();
        let mut keys: Vec<ProcKey> = by_pid.values().copied().collect();
        keys.sort_by_key(|k| (k.start_us, k.pid));
        for key in keys {
            self.prepare(key, now);
            let Some(t) = self.table.get(&key) else { continue };
            let (lifetime, owner, ppid, ack) = (t.info.lifetime, t.info.owner.clone(), t.info.ppid, t.acknowledged);
            let lease = t.lease_until_ms.max(self.leases.get(&owner).copied());
            let Some(s) = self.sup.get(&key) else { continue };
            let overdue = !ack
                && match lifetime {
                    LifetimeKind::Bounded => s.overdue_at.is_some_and(|at| now > at),
                    LifetimeKind::Lease => lease.is_some_and(|l| now > l),
                    LifetimeKind::Unbounded | LifetimeKind::Daemon => false,
                };
            let wants_attention = !ack && (overdue || lifetime == LifetimeKind::Unbounded);
            let send = wants_attention && !s.attention_sent;
            if let Some(s) = self.sup.get_mut(&key) {
                s.overdue = overdue;
                if send {
                    s.attention_sent = true;
                }
            }
            self.sync_state(key);
            if send {
                let parent_flagged = by_pid.get(&ppid).filter(|p| p.start_us <= key.start_us).is_some_and(|p| {
                    self.table.get(p).is_some_and(|pt| pt.info.owner == owner && pt.info.lifetime == lifetime)
                        && self.sup.get(p).is_some_and(|ps| ps.attention_sent)
                });
                if !parent_flagged && let Some(t) = self.table.get(&key) {
                    let info = t.info.clone();
                    tracing::info!(pid = key.pid, owner = %info.owner, lifetime = ?info.lifetime, "needs attention: {}", info.argv.join(" "));
                    self.emit(SzEvent::NeedsAttention(info));
                }
            }
        }
    }

    /// Usage with daemon `mem=` / `cpu=` header limits applied to their shares.
    fn compute_usage(&mut self) -> BudgetUsage {
        let now = now_ms();
        if now.saturating_sub(self.headers_at) >= HEADERS_REFRESH_MS {
            self.headers_at = now;
            self.daemon_headers =
                self.daemon_set.list().unwrap_or_default().into_iter().map(|d| (d.name, d.header)).collect();
        }
        let live: Vec<&ProcInfo> = self.live().collect();
        let mut usage = budget::usage(&self.hw, &self.budget, &live);
        for ou in &mut usage.per_owner {
            if let ProcOwner::Daemon(name) = &ou.owner
                && let Some(h) = self.daemon_headers.get(name)
            {
                if let Some(m) = h.mem_bytes {
                    ou.share.mem_bytes = m;
                }
                if let Some(c) = h.cpu_cores {
                    ou.share.cpu_cores = c;
                }
            }
        }
        usage
    }

    fn enforce_budget(&mut self, now: Millis) {
        let usage = self.compute_usage();
        let live: Vec<ProcInfo> = self.live().cloned().collect();
        let refs: Vec<&ProcInfo> = live.iter().collect();
        let viol = budget::violations(&usage, &refs, &mut self.cpu_strikes, self.cfg.cpu_sustain_samples);
        let mut active: HashSet<(ProcOwner, bool)> = HashSet::new();
        // What may end a process first: one that is held back too must not have its grace restarted by that.
        let (hard, soft): (Vec<_>, Vec<_>) = viol.into_iter().partition(|v| !v.soft);
        let mut ending: HashSet<ProcKey> = HashSet::new();
        for v in hard.into_iter().chain(soft) {
            let cpu = v.resource == Resource::Cpu;
            let tk = (v.owner.clone(), cpu);
            active.insert(tk.clone());
            let target = self.targets.get(&tk).copied().filter(|k| self.is_live(k)).unwrap_or(v.worst);
            self.targets.insert(tk, target);
            let Some(pgid) = self.table.get(&target).map(|t| t.info.pgid) else { continue };
            let action = if !v.soft {
                ending.insert(target);
                self.enforcer.escalate(target, pgid, now)
            } else if ending.contains(&target) {
                None
            } else {
                self.enforcer.hold_back(target, now)
            };
            if let Some(action) = action {
                let what = if cpu { "CPU" } else { "memory" };
                let reason = format!("{} is {:.0}% over its {what} budget", v.owner, v.over * 100.0);
                tracing::warn!(pid = target.pid, ?action, "{reason}");
                self.emit(SzEvent::Enforced { key: target, owner: v.owner.clone(), action, reason });
                self.sync_state(target);
            }
        }
        let stale: Vec<((ProcOwner, bool), ProcKey)> =
            self.targets.iter().filter(|(tk, _)| !active.contains(*tk)).map(|(tk, k)| (tk.clone(), *k)).collect();
        for (tk, key) in stale {
            self.targets.remove(&tk);
            if !self.targets.values().any(|k| *k == key) {
                self.enforcer.relax(key);
                self.sync_state(key);
            }
        }
        let due = now.saturating_sub(self.last_budget_emit) >= self.cfg.budget_event_interval.as_millis() as u64;
        if due && self.last_budget.as_ref() != Some(&usage) {
            self.last_budget_emit = now;
            self.last_budget = Some(usage.clone());
            self.emit(SzEvent::BudgetUpdated(usage));
        }
    }

    /// Does this process belong to this instance's data dir? Used before
    /// reaping, where a mistake would hit another Malachite instance.
    fn home_verified(&self, pid: u32) -> Option<bool> {
        let args = darwin::proc_args(pid)?;
        if args.env.is_empty() {
            return None; // environment not visible (platform binary)
        }
        Some(match args.env_get("MLC_HOME") {
            Some(h) => same_path(h, &self.cfg.data_dir),
            None => self.default_home,
        })
    }

    /// Terminate processes tagged by a previous run (graduated, `Reaped`).
    fn reap_orphans(&mut self, now: Millis) {
        let mut orphans = self.table.orphans_of_other_runs();
        orphans.sort_by_key(|k| (k.start_us, k.pid));
        let mut verified: HashSet<ProcKey> = HashSet::new();
        let by_pid = self.live_by_pid();
        for key in orphans {
            let ok = match self.home_verified(key.pid) {
                Some(v) => v,
                None => {
                    let ppid = self.table.get(&key).map(|t| t.info.ppid).unwrap_or(0);
                    self.default_home || by_pid.get(&ppid).is_some_and(|p| verified.contains(p))
                }
            };
            if !ok {
                tracing::info!(pid = key.pid, "not reaping a previous-run process of unknown instance");
                continue;
            }
            verified.insert(key);
            let Some(t) = self.table.get(&key) else { continue };
            let (pgid, owner) = (t.info.pgid, t.info.owner.clone());
            let old_run = self.table.run_of(&key).unwrap_or_default().to_string();
            let action = self.enforcer.terminate(key, pgid, self.cfg.enforce.term_grace, now);
            debug_assert!(matches!(action, EnforceAction::Term | EnforceAction::Kill));
            self.reaped.insert(key);
            let reason = format!("left over from a previous sub-zero run ({old_run})");
            tracing::warn!(pid = key.pid, owner = %owner, "{reason}");
            self.emit(SzEvent::Enforced { key, owner, action: EnforceAction::Reaped, reason });
            self.sync_state(key);
        }
        if !self.reaped.is_empty() {
            self.hold_daemons_until = now.saturating_add(self.cfg.enforce.term_grace.as_millis() as u64 + 1_000);
        }
    }

    /// An mlcd started before sub-zero (by hand, or by a pre-sub-zero build)
    /// holds this data dir's lock, so the supervised one could only crash-loop
    /// on "another mlcd is running" while clients talk to a daemon of another
    /// version. It is Malachite's own process: terminate it (with its agents,
    /// which share its process group) like a leftover of a previous run, and
    /// start the supervised mlcd once it is gone.
    fn check_foreign_mlcd(&mut self, now: Millis) {
        let Some(d) = self.daemons.as_ref() else { return };
        if !d.set().is_enabled("mlcd") {
            return; // a hand-run mlcd is the user's business while mlcd is disabled
        }
        if self.replace_unsupervised_mlcd(now)
            && let Some(d) = self.daemons.as_mut()
            && d.gave_up("mlcd")
        {
            // It crash-looped on the lock; start it again once the old one is gone.
            let _ = d.restart("mlcd");
        }
    }

    /// Returns whether a foreign mlcd is being terminated.
    fn replace_unsupervised_mlcd(&mut self, now: Millis) -> bool {
        let lock = self.cfg.data_dir.join("mlcd.lock");
        let Some(pid) = std::fs::read_to_string(&lock).ok().and_then(|s| s.trim().parse::<u32>().ok()) else {
            return false;
        };
        let Some(info) = darwin::bsd_info(pid) else { return false };
        // Same user, really an mlcd, and serving this data dir.
        if info.uid != unsafe { libc::getuid() } || !(info.comm == "mlcd" || info.comm.ends_with("/mlcd")) {
            return false;
        }
        let Some(args) = darwin::proc_args(pid) else { return false };
        let exe_is_mlcd = args.argv.first().is_some_and(|a| a == "mlcd" || a.ends_with("/mlcd"));
        let serves_home = match args.env_get("MLC_HOME") {
            Some(h) => same_path(h, &self.cfg.data_dir),
            None => self.default_home,
        };
        if !exe_is_mlcd || !serves_home {
            return false;
        }
        if self.live_by_pid().contains_key(&pid) {
            return false; // already supervised (this run), or being replaced
        }
        let Some(key) = self.table.register(
            pid,
            ProcOwner::Daemon("mlcd".into()),
            LifetimeKind::Daemon,
            None,
            Some("mlcd".into()),
        ) else {
            return false;
        };
        // The enforcer signals the group only when mlcd leads it.
        let action = self.enforcer.terminate(key, info.pgid, self.cfg.enforce.term_grace, now);
        debug_assert!(matches!(action, EnforceAction::Term | EnforceAction::Kill));
        self.reaped.insert(key);
        let reason = format!("mlcd pid {pid} was started outside sub-zero; replacing it with the supervised one");
        tracing::warn!(pid, "{reason}");
        self.emit(SzEvent::Enforced { key, owner: ProcOwner::Daemon("mlcd".into()), action: EnforceAction::Reaped, reason });
        self.sync_state(key);
        self.hold_daemons_until = now.saturating_add(self.cfg.enforce.term_grace.as_millis() as u64 + 1_000);
        true
    }

    // ── requests ──

    fn renew_lease(&mut self, owner: &ProcOwner, until: Millis) {
        self.leases.insert(owner.clone(), until);
        let keys: Vec<ProcKey> = self
            .live()
            .filter(|i| &i.owner == owner && i.lifetime == LifetimeKind::Lease)
            .map(|i| i.key)
            .collect();
        for key in keys {
            if let Some(t) = self.table.get_mut(&key) {
                t.lease_until_ms = Some(until);
            }
            if let Some(s) = self.sup.get_mut(&key)
                && s.overdue
            {
                s.overdue = false;
                s.attention_sent = false;
            }
            self.sync_state(key);
        }
    }

    fn release_owner(&mut self, owner: &ProcOwner, now: Millis) {
        self.leases.remove(owner);
        let keys: Vec<(ProcKey, u32)> = self.live().filter(|i| &i.owner == owner).map(|i| (i.key, i.pgid)).collect();
        if !keys.is_empty() {
            tracing::info!(owner = %owner, procs = keys.len(), "owner released: terminating its processes");
        }
        for (key, pgid) in keys {
            self.sup.entry(key).or_default().quiet = true;
            self.enforcer.terminate(key, pgid, self.cfg.enforce.release_grace, now);
            self.sync_state(key);
        }
    }

    fn extend(&mut self, key: ProcKey, by_ms: Option<u64>, now: Millis) -> Result<(), RpcError> {
        if !self.is_live(&key) {
            return Err(RpcError::not_found(format!("live supervised process {}", key.pid)));
        }
        for k in self.subtree(key) {
            let Some(t) = self.table.get_mut(&k) else { continue };
            let s = self.sup.entry(k).or_default();
            match by_ms {
                None => {
                    t.acknowledged = true;
                    s.overdue = false;
                }
                Some(by) => match t.info.lifetime {
                    LifetimeKind::Bounded => {
                        let base = t.info.deadline_ms.unwrap_or(now).max(now);
                        let d = base.saturating_add(by);
                        t.info.deadline_ms = Some(d);
                        t.hinted_deadline_ms = Some(d);
                        s.overdue_at = Some(d);
                        t.acknowledged = false;
                        s.overdue = false;
                        s.attention_sent = false;
                    }
                    LifetimeKind::Lease => {
                        let l = t.lease_until_ms.unwrap_or(now).max(now).saturating_add(by);
                        t.lease_until_ms = Some(l);
                        t.acknowledged = false;
                        s.overdue = false;
                        s.attention_sent = false;
                    }
                    // No deadline to push out: treat as an acknowledgement.
                    LifetimeKind::Unbounded | LifetimeKind::Daemon => {
                        t.acknowledged = true;
                        s.overdue = false;
                    }
                },
            }
            self.sync_state(k);
        }
        Ok(())
    }

    fn kill(&mut self, key: ProcKey, now: Millis) -> Result<(), RpcError> {
        if !self.is_live(&key) {
            return Err(RpcError::not_found(format!("live supervised process {}", key.pid)));
        }
        let owner = self.table.get(&key).map(|t| t.info.owner.clone()).unwrap_or(ProcOwner::SubZero);
        for k in self.subtree(key) {
            let Some(pgid) = self.table.get(&k).map(|t| t.info.pgid) else { continue };
            let action = self.enforcer.terminate(k, pgid, self.cfg.enforce.term_grace, now);
            if k == key {
                self.emit(SzEvent::Enforced { key, owner: owner.clone(), action, reason: "kill requested".into() });
            }
            self.sync_state(k);
        }
        Ok(())
    }

    // ── shutdown ──

    /// TERM every live process not already on its way out (quietly).
    fn terminate_all(&mut self, grace: Duration, now: Millis) -> usize {
        let keys: Vec<(ProcKey, u32)> = self.live().map(|i| (i.key, i.pgid)).collect();
        let n = keys.len();
        for (key, pgid) in keys {
            self.sup.entry(key).or_default().quiet = true;
            if !matches!(self.enforcer.stage(&key), Some(ProcState::Terminating)) {
                self.enforcer.terminate(key, pgid, grace, now);
            }
            self.sync_state(key);
        }
        n
    }

    fn kill_all_now(&mut self) {
        let keys: Vec<(ProcKey, u32)> = self.live().map(|i| (i.key, i.pgid)).collect();
        for (key, pgid) in keys {
            tracing::warn!(pid = key.pid, "still running at shutdown: SIGKILL");
            self.enforcer.effects.kill(key, pgid);
        }
    }

    fn live_count(&self) -> usize { self.live().count() }
}

// ───────────────────────────── scan thread ─────────────────────────────

fn drain_watches(st: &mut State, watcher: &mut ProcWatcher) {
    for pid in st.to_watch.drain(..) {
        if let Err(e) = watcher.watch(pid) {
            tracing::debug!(pid, "kqueue watch failed: {e}");
        }
    }
}

fn scan_loop(shared: Arc<Shared>, mut watcher: ProcWatcher) {
    let interval = shared.cfg.scan_interval.max(Duration::from_millis(10));
    let mut next_scan = Instant::now();
    while !shared.is_shutting() {
        let wait = next_scan.saturating_duration_since(Instant::now()).min(interval);
        let notices = if wait.is_zero() { Vec::new() } else { watcher.poll(wait) };
        let mut st = shared.state.lock();
        if !notices.is_empty() {
            st.on_notices(notices, now_ms());
        }
        if Instant::now() >= next_scan {
            st.tick(now_ms());
            next_scan = Instant::now() + interval;
        }
        drain_watches(&mut st, &mut watcher);
    }
    shutdown_sequence(&shared, &mut watcher);
}

/// UI → daemons → every supervised process (TERM, KILL after grace) → socket.
fn shutdown_sequence(shared: &Arc<Shared>, watcher: &mut ProcWatcher) {
    let cfg = &shared.cfg;
    {
        let mut st = shared.state.lock();
        if let Some(ui) = st.ui.as_mut() {
            ui.stop(UI_STOP_GRACE);
        }
    }
    {
        let mut st = shared.state.lock();
        if let Some(d) = st.daemons.as_mut() {
            d.stop_all(DAEMON_STOP_GRACE);
        }
    }
    let start = Instant::now();
    let hard_deadline = start + cfg.shutdown_grace + Duration::from_secs(2);
    let mut killed = false;
    loop {
        let notices = watcher.poll(Duration::from_millis(50));
        let mut st = shared.state.lock();
        let now = now_ms();
        if !notices.is_empty() {
            st.on_notices(notices, now);
        }
        st.scan(now);
        // Anything new (forks during shutdown) is terminated too.
        st.terminate_all(cfg.shutdown_grace, now);
        for (key, _) in st.enforcer.tick(now) {
            st.sync_state(key);
        }
        drain_watches(&mut st, watcher);
        if st.live_count() == 0 {
            break;
        }
        if !killed && start.elapsed() >= cfg.shutdown_grace {
            st.kill_all_now();
            killed = true;
        }
        if Instant::now() >= hard_deadline {
            let left: Vec<u32> = st.live().map(|i| i.key.pid).collect();
            tracing::error!(?left, "processes still alive after shutdown");
            break;
        }
    }
    // Fired schedules whose processes just ended record their run (bounded).
    shared.schedules.wait_idle(Duration::from_secs(3));
    {
        let st = shared.state.lock();
        if let Err(e) = st.estimator.save() {
            tracing::warn!("saving duration history: {e:#}");
        }
    }
    remove_socket(&cfg.socket, shared.socket_ino.load(Ordering::SeqCst));
    tracing::info!("sub-zero stopped");
    shared.done.send_replace(true);
}

/// Remove the socket file if it is still the one we bound.
pub(crate) fn remove_socket(path: &PathBuf, ino: u64) {
    use std::os::unix::fs::MetadataExt;
    if std::fs::symlink_metadata(path).is_ok_and(|m| ino == 0 || m.ino() == ino) {
        let _ = std::fs::remove_file(path);
    }
}
