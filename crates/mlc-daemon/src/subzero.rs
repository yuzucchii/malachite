//! sub-zero integration: proxy `Request::Subzero`, forward `SzEvent`s to the bus,
//! post enforcement notices into agent rooms, renew agent leases, release owners.
//!
//! * The link connects to sub-zero's socket in the background (exponential
//!   backoff, 250 ms → 30 s) and never blocks the daemon: running without
//!   sub-zero (tests, first start) is normal. On every (re)connection it
//!   subscribes and renews the leases of the agents that are working.
//! * Every [`SzEvent`] is republished as [`Event::Subzero`]. `Enforced` and
//!   `NeedsAttention` events about an agent's processes also become a System
//!   message in that agent's room, at most once per process per state.
//! * Leases: every live agent (idle included: its `claude -p` stays up until
//!   the actor's idle stop) gets `RenewLease { lease_ms }` right away and then
//!   every `lease_interval`. A lease lapses only when mlcd stops renewing it,
//!   i.e. when mlcd itself is gone or wedged.
//! * Spawn reports: macOS hides the env tag of platform binaries, so spawners
//!   call [`report_spawn`] and this link forwards it as `SzRequest::Register`.
//! * Stopping/removing an agent (and `Finished`) sends `ReleaseOwner`.
//! * Schedules (`crate::schedules`): `ScheduleAdd` through the proxy has its
//!   English read and its target checked first, and a one-time schedule is sent only to a sub-zero whose `Hello`
//!   advertises `schedule.once.v1`; fired runs are posted to their room and
//!   acknowledged, and after every (re)connection the undelivered ones are
//!   posted before any new event is handled.
//!
//! `Core` (owned elsewhere) has no slot for the link, so links are kept in a
//! small registry keyed by the `Core` allocation; [`start`] / [`stop`] bracket
//! a daemon's lifetime.

use crate::agents::text_message;
use crate::core::{Core, RpcResult};
use mlc_client::ClientError;
use mlc_client::subzero::SzClient;
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

/// Client name sent in `SzRequest::Hello`.
const CLIENT_NAME: &str = "mlcd";
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Deadline of a proxied request.
const PROXY_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline of lease / release requests (never hold up the caller for long).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound on the notice rate-limit memory (cleared wholesale beyond it).
const MAX_NOTICE_KEYS: usize = 4096;

#[derive(Default)]
struct Link {
    client: RwLock<Option<SzClient>>,
    /// (process, state) pairs already announced in a room.
    notices: Mutex<HashMap<ProcKey, HashSet<String>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Highest schedule run posted on the current connection.
    schedule_seen: AtomicU64,
}

impl Link {
    fn client(&self) -> Option<SzClient> { self.client.read().clone().filter(|c| c.is_connected()) }

    /// True the first time `(key, state)` is seen.
    fn first_notice(&self, key: ProcKey, state: String) -> bool {
        let mut n = self.notices.lock();
        if n.len() >= MAX_NOTICE_KEYS && !n.contains_key(&key) {
            n.clear();
        }
        n.entry(key).or_default().insert(state)
    }
}

static LINKS: LazyLock<Mutex<HashMap<usize, Arc<Link>>>> = LazyLock::new(Default::default);

fn key(core: &Arc<Core>) -> usize { Arc::as_ptr(core) as usize }

fn link(core: &Arc<Core>) -> Option<Arc<Link>> { LINKS.lock().get(&key(core)).cloned() }

/// Start the link of this daemon (no-op when `cfg.subzero` is false).
pub(crate) fn start(core: &Arc<Core>) {
    if !core.cfg.subzero {
        return;
    }
    let l = Arc::new(Link::default());
    if let Some(old) = LINKS.lock().insert(key(core), l.clone()) {
        abort_tasks(&old);
    }
    install_reporter(core, &l);
    let socket = core.cfg.resolved_subzero_socket();
    let connect = tokio::spawn(connect_loop(Arc::downgrade(core), l.clone(), socket));
    let leases = tokio::spawn(lease_loop(Arc::downgrade(core), l.clone(), core.signals.subscribe()));
    l.tasks.lock().extend([connect, leases]);
}

/// Stop the link (daemon teardown, after agents were stopped and released).
pub(crate) fn stop(core: &Arc<Core>) {
    if let Some(l) = LINKS.lock().remove(&key(core)) {
        if REPORTER_OWNER.compare_exchange(key(core), 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            set_spawn_reporter(None);
        }
        abort_tasks(&l);
        l.client.write().take();
        l.notices.lock().clear();
    }
}

/// The `Core` whose link currently receives [`report_spawn`]s (0 = none).
static REPORTER_OWNER: AtomicUsize = AtomicUsize::new(0);

fn install_reporter(core: &Arc<Core>, l: &Arc<Link>) {
    let weak = Arc::downgrade(l);
    REPORTER_OWNER.store(key(core), Ordering::Release);
    set_spawn_reporter(Some(Arc::new(move |s: Spawned| {
        let Some(client) = weak.upgrade().and_then(|l| l.client()) else { return };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let req = SzRequest::Register {
            pid: s.pid,
            owner: s.owner,
            lifetime: s.lifetime,
            deadline_ms: s.deadline_ms,
            signature: s.signature,
        };
        rt.spawn(async move {
            if let Ok(Err(e)) = tokio::time::timeout(CONTROL_TIMEOUT, client.call(req)).await {
                tracing::debug!("sub-zero register of pid {}: {e}", s.pid);
            }
        });
    })));
}

fn abort_tasks(l: &Link) {
    for t in l.tasks.lock().drain(..) {
        t.abort();
    }
}

fn not_connected() -> RpcError { RpcError::new(ErrorCode::Unavailable, "sub-zero is not connected") }

fn client_err(e: ClientError) -> RpcError {
    match e {
        ClientError::Rpc(e) => e,
        other => RpcError::new(ErrorCode::Unavailable, format!("sub-zero: {other}")),
    }
}

/// `Request::Subzero { request }`: forward verbatim, answer `Response::Subzero`.
pub(crate) async fn proxy(core: &Arc<Core>, request: SzRequest) -> RpcResult<Response> {
    let client = link(core).and_then(|l| l.client()).ok_or_else(not_connected)?;
    let request = crate::schedules::check_add(core, request)?;
    if crate::schedules::is_once(&request) {
        let hello = SzRequest::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, client: CLIENT_NAME.into() };
        let build = match tokio::time::timeout(CONTROL_TIMEOUT, client.call(hello)).await {
            Ok(Ok(SzResponse::Hello { build, .. })) => build,
            _ => None,
        };
        crate::schedules::check_once(build.as_ref())?;
    }
    match tokio::time::timeout(PROXY_TIMEOUT, client.call(request)).await {
        Ok(Ok(r)) => Ok(Response::Subzero(r)),
        Ok(Err(e)) => Err(client_err(e)),
        Err(_) => Err(RpcError::new(ErrorCode::Unavailable, format!("sub-zero did not answer within {PROXY_TIMEOUT:?}"))),
    }
}

/// One request to sub-zero for mlcd's own services (the update service): the existing link and the proxy's
/// deadline. `Unavailable` when sub-zero is not connected or does not answer; sub-zero's own refusals keep their
/// code and message.
pub(crate) async fn request(core: &Arc<Core>, req: SzRequest) -> Result<SzResponse, RpcError> {
    request_within(core, req, PROXY_TIMEOUT).await
}

/// [`request`] with its own deadline: a request sub-zero answers only after it has drained busy agents
/// (`ActivateRelease`) must not be given up on after the proxy's 30 s.
pub(crate) async fn request_within(core: &Arc<Core>, req: SzRequest, deadline: Duration) -> Result<SzResponse, RpcError> {
    let client = link(core).and_then(|l| l.client()).ok_or_else(not_connected)?;
    match tokio::time::timeout(deadline, client.call(req)).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(client_err(e)),
        Err(_) => Err(RpcError::new(ErrorCode::Unavailable, format!("sub-zero did not answer within {deadline:?}"))),
    }
}

/// After `quiesce::resume`: post the schedule runs that were held back while mlcd refused new work (an aborted
/// activation), at once instead of at the next reconnection. Runs in the background; no sub-zero is no work.
pub(crate) fn drain_schedules(core: &Arc<Core>) {
    let Some(l) = link(core) else { return };
    let Some(client) = l.client() else { return };
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    let core = core.clone();
    rt.spawn(async move {
        crate::schedules::drain(&core, &client, &l.schedule_seen).await;
    });
}

/// The agent is done (stopped, removed, finished): sub-zero terminates
/// whatever it still owns. Bounded; a missing sub-zero is not an error.
pub(crate) async fn release_owner(core: &Arc<Core>, agent: AgentId) {
    let Some(client) = link(core).and_then(|l| l.client()) else { return };
    let req = SzRequest::ReleaseOwner { owner: ProcOwner::Agent(agent) };
    match tokio::time::timeout(CONTROL_TIMEOUT, client.call(req)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!("sub-zero release of agent {agent}: {e}"),
        Err(_) => tracing::debug!("sub-zero release of agent {agent}: timed out"),
    }
}

// ───────────────────────────── connection ─────────────────────────────

async fn connect_loop(core: Weak<Core>, l: Arc<Link>, socket: std::path::PathBuf) {
    let mut backoff = BACKOFF_MIN;
    loop {
        match SzClient::connect(&socket, CLIENT_NAME).await {
            Ok(client) => {
                backoff = BACKOFF_MIN;
                // Receiver first: no event between Subscribe and here is lost.
                let events = client.events();
                match tokio::time::timeout(CONTROL_TIMEOUT, client.call(SzRequest::Subscribe)).await {
                    Ok(Ok(_)) => {
                        tracing::info!("connected to sub-zero at {}", socket.display());
                        *l.client.write() = Some(client.clone());
                        l.schedule_seen.store(0, Ordering::SeqCst);
                        if let Some(core) = core.upgrade() {
                            renew_active(&core, &l);
                            crate::schedules::drain(&core, &client, &l.schedule_seen).await;
                        }
                        pump_events(&core, &l, &client, events).await;
                        l.client.write().take();
                        tracing::info!("sub-zero disconnected; reconnecting in the background");
                    }
                    Ok(Err(e)) => tracing::warn!("sub-zero refused the subscription: {e}"),
                    Err(_) => tracing::warn!("sub-zero did not answer the subscription"),
                }
            }
            Err(e) => tracing::trace!("sub-zero not reachable at {}: {e}", socket.display()),
        }
        if core.strong_count() == 0 {
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

async fn pump_events(core: &Weak<Core>, l: &Arc<Link>, client: &SzClient, mut events: broadcast::Receiver<SzEvent>) {
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(ev) => {
                    let Some(core) = core.upgrade() else { return };
                    if let SzEvent::ScheduleFired(run) = &ev {
                        crate::schedules::on_fired(&core, client, &l.schedule_seen, run.clone()).await;
                    }
                    on_event(&core, l, ev);
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("mlcd lagged behind sub-zero: {n} events dropped");
                    // Fired runs among them are still in sub-zero's outbox.
                    if let Some(core) = core.upgrade() {
                        crate::schedules::drain(&core, client, &l.schedule_seen).await;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = client.closed() => return,
        }
    }
}

fn on_event(core: &Arc<Core>, l: &Link, ev: SzEvent) {
    let notice = match &ev {
        SzEvent::Enforced { key, owner: ProcOwner::Agent(agent), action, reason } => {
            l.first_notice(*key, format!("enforced:{}", action_name(action))).then(|| (*agent, enforced_text(*key, action, reason)))
        }
        SzEvent::NeedsAttention(p) => match &p.owner {
            ProcOwner::Agent(agent) => l.first_notice(p.key, format!("attention:{}", state_name(&p.state))).then(|| (*agent, attention_text(p))),
            _ => None,
        },
        SzEvent::ProcExited { key, .. } => {
            l.notices.lock().remove(key);
            None
        }
        _ => None,
    };
    core.publish(Event::Subzero(ev));
    if let Some((agent, text)) = notice {
        post_notice(core, agent, &text);
    }
}

fn action_name(a: &EnforceAction) -> &'static str {
    match a {
        EnforceAction::Deprioritize => "deprioritize",
        EnforceAction::Term => "term",
        EnforceAction::Kill => "kill",
        EnforceAction::Reaped => "reaped",
    }
}

fn state_name(s: &ProcState) -> &'static str {
    match s {
        ProcState::Running => "running",
        ProcState::Deprioritized => "deprioritized",
        ProcState::Overdue => "overdue",
        ProcState::Terminating => "terminating",
        ProcState::Exited { .. } => "exited",
    }
}

fn enforced_text(key: ProcKey, action: &EnforceAction, reason: &str) -> String {
    let pid = key.pid;
    let what = match action {
        EnforceAction::Deprioritize => format!("moved process {pid} to background priority (efficiency cores, throttled I/O)"),
        EnforceAction::Term => format!("sent SIGTERM to the process group of {pid}"),
        EnforceAction::Kill => format!("killed process {pid} (SIGKILL)"),
        EnforceAction::Reaped => format!("reaped orphaned process {pid}"),
    };
    let reason = reason.trim();
    if reason.is_empty() { format!("sub-zero {what}.") } else { format!("sub-zero {what}: {reason}") }
}

fn attention_text(p: &ProcInfo) -> String {
    let mut cmd = if p.signature.trim().is_empty() { p.argv.join(" ") } else { p.signature.clone() };
    if cmd.chars().count() > 80 {
        cmd = cmd.chars().take(79).collect::<String>() + "…";
    }
    let why = match (&p.state, p.lifetime) {
        (ProcState::Overdue, _) => "it is running well past its expected duration",
        (_, LifetimeKind::Unbounded) => "it has no expected end",
        (_, LifetimeKind::Lease) => "its lease has lapsed",
        _ => "it needs a decision",
    };
    format!("sub-zero: `{cmd}` (process {}) needs attention: {why}. Extend it, kill it or make it a daemon from the Processes panel.", p.key.pid)
}

fn post_notice(core: &Arc<Core>, agent: AgentId, text: &str) {
    match core.agent_info(agent) {
        Ok(info) => core.publish(Event::MessageCreated(text_message(info.category, info.room, Author::System, text))),
        Err(e) => tracing::debug!("sub-zero notice for unknown agent {agent}: {e:?}"),
    }
}

// ───────────────────────────── leases ─────────────────────────────

/// Agents whose processes hold a lease: every live state (an idle agent keeps
/// its backend process until the actor's idle stop).
fn is_active(state: &AgentState) -> bool {
    matches!(
        state,
        AgentState::Idle | AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. }
    )
}

/// Renew (in the background) the lease of every live, working agent.
fn renew_active(core: &Arc<Core>, l: &Arc<Link>) {
    let active: Vec<AgentId> =
        core.agents.read().values().map(|rt| rt.handle.info()).filter(|i| is_active(&i.state)).map(|i| i.id).collect();
    for id in active {
        renew(core, l, id);
    }
}

fn renew(core: &Arc<Core>, l: &Arc<Link>, agent: AgentId) {
    let Some(client) = l.client() else { return };
    let req = SzRequest::RenewLease { owner: ProcOwner::Agent(agent), lease_ms: core.cfg.lease_ms };
    tokio::spawn(async move {
        match tokio::time::timeout(CONTROL_TIMEOUT, client.call(req)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!("sub-zero lease renewal of agent {agent}: {e}"),
            Err(_) => tracing::debug!("sub-zero lease renewal of agent {agent}: timed out"),
        }
    });
}

/// Periodic renewals, an immediate one when an agent starts working, and a
/// release when an agent finishes its task.
async fn lease_loop(core: Weak<Core>, l: Arc<Link>, mut bus: broadcast::Receiver<Event>) {
    let interval = match core.upgrade() {
        Some(c) => c.cfg.lease_interval.max(Duration::from_millis(10)),
        None => return,
    };
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut active: HashSet<AgentId> = HashSet::new();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let Some(core) = core.upgrade() else { return };
                renew_active(&core, &l);
            }
            ev = bus.recv() => match ev {
                Ok(Event::AgentUpserted(info)) => {
                    let Some(core) = core.upgrade() else { return };
                    if is_active(&info.state) {
                        if active.insert(info.id) {
                            renew(&core, &l, info.id);
                        }
                    } else {
                        active.remove(&info.id);
                        if matches!(info.state, AgentState::Finished { .. }) && l.client().is_some() {
                            let id = info.id;
                            tokio::spawn(async move { release_owner(&core, id).await });
                        }
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Resync from the live agents.
                    let Some(core) = core.upgrade() else { return };
                    active = core.agents.read().values().map(|rt| rt.handle.info()).filter(|i| is_active(&i.state)).map(|i| i.id).collect();
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}
