//! # sub-zero — Malachite's init system (contract)
//!
//! `subzero` is started by a launchd LaunchAgent (`dev.malachite.subzero`). It
//! runs the user-enabled **bash daemons** (`$MLC_HOME/daemons/*.bash`, `mlcd`
//! is one of them), owns the UI process (versioned builds, hot swap and
//! rollback) and supervises **every process Malachite spawns** (plus all of
//! their descendants, even after they detach). It never watches or touches
//! processes Malachite did not start.
//!
//! ## Tracking contract (zero coupling)
//! Spawners do not link against sub-zero. They put these variables in the child's
//! environment, and sub-zero reads them back from the process table
//! (`KERN_PROCARGS2`). Descendants inherit them, so a `node` started by a
//! `bash` started by an agent is attributed to that agent and shares its deadline.
//! * [`ENV_TAG`]      `MLC_SZ=<run>/<owner>`: required. `<owner>` = [`ProcOwner::tag`].
//! * [`ENV_LIFETIME`] `bounded | lease | unbounded | daemon`: default `bounded`.
//! * [`ENV_DEADLINE`] absolute deadline, epoch milliseconds (bounded only).
//! * [`ENV_SIG`]      normalized command signature (e.g. `cargo test`) for estimation.
//!
//! [`tag_env`] builds them. Leases are renewed per owner with
//! [`SzRequest::RenewLease`]; an owner whose lease lapses is treated as overdue.
//!
//! ## Wire
//! Same framing as `mlcd` ([`crate::wire`]) on [`crate::paths::subzero_socket`]:
//! client → [`SzClientFrame`], server → [`SzServerFrame`]. `mlcd` also proxies
//! the whole protocol as `Request::Subzero` / `Response::Subzero` /
//! `Event::Subzero`, so the UI needs a single connection.

use crate::ids::AgentId;
use crate::rpc::RpcError;
use crate::schedule::{NewSchedule, Schedule, ScheduleId, ScheduleRun};
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Bumped on any incompatible change of this module's wire types.
pub const SUBZERO_PROTOCOL_VERSION: u32 = 1;

/// `MLC_SZ=<run>/<owner>`: marks a process (and its descendants) as Malachite's.
pub const ENV_TAG: &str = "MLC_SZ";
/// `bounded | lease | unbounded | daemon`.
pub const ENV_LIFETIME: &str = "MLC_SZ_LIFETIME";
/// Absolute deadline in epoch milliseconds.
pub const ENV_DEADLINE: &str = "MLC_SZ_DEADLINE_MS";
/// Normalized command signature, used for duration history.
pub const ENV_SIG: &str = "MLC_SZ_SIG";
/// Set by sub-zero on every process it launches: the current run id.
pub const ENV_RUN: &str = "MLC_SZ_RUN";
/// Escape hatch for tests: when set to `inproc` **and** `MLC_HOME` is set,
/// clients do not require the LaunchAgent (the test runs sub-zero in-process).
pub const ENV_MODE: &str = "MLC_SUBZERO";

/// LaunchAgent label.
pub const LAUNCHD_LABEL: &str = "dev.malachite.subzero";

/// Who a process belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "id")]
pub enum ProcOwner {
    /// sub-zero itself.
    SubZero,
    /// An enabled bash daemon (`daemons/<name>.bash`), e.g. `mlcd`.
    Daemon(String),
    /// The desktop UI process.
    Ui,
    /// An agent (its backend process and everything it spawns).
    Agent(AgentId),
    /// A `mlc` CLI invocation.
    Cli,
    /// Anything else the spawner wants to name (`mcp`, `delegate:<cli>`, …).
    Other(String),
}

impl ProcOwner {
    /// Compact form used inside [`ENV_TAG`]: `subzero`, `daemon:<n>`, `ui`,
    /// `agent:<ulid>`, `cli`, `other:<s>`.
    pub fn tag(&self) -> String {
        match self {
            ProcOwner::SubZero => "subzero".into(),
            ProcOwner::Daemon(n) => format!("daemon:{n}"),
            ProcOwner::Ui => "ui".into(),
            ProcOwner::Agent(a) => format!("agent:{a}"),
            ProcOwner::Cli => "cli".into(),
            ProcOwner::Other(s) => format!("other:{s}"),
        }
    }

    /// Inverse of [`tag`](Self::tag).
    pub fn parse_tag(s: &str) -> Option<ProcOwner> {
        Some(match s {
            "subzero" => ProcOwner::SubZero,
            "ui" => ProcOwner::Ui,
            "cli" => ProcOwner::Cli,
            _ => {
                let (k, v) = s.split_once(':')?;
                match k {
                    "daemon" => ProcOwner::Daemon(v.to_string()),
                    "agent" => ProcOwner::Agent(v.parse().ok()?),
                    "other" => ProcOwner::Other(v.to_string()),
                    _ => return None,
                }
            }
        })
    }
}

impl std::fmt::Display for ProcOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.tag()) }
}

/// Owner of a fired schedule's process: `other:schedule:<id>` (additive).
pub fn schedule_owner(id: ScheduleId) -> ProcOwner { ProcOwner::Other(format!("schedule:{id}")) }

/// Parse an [`ENV_TAG`] value `<run>/<owner>`.
pub fn parse_tag_value(v: &str) -> Option<(String, ProcOwner)> {
    let (run, owner) = v.split_once('/')?;
    Some((run.to_string(), ProcOwner::parse_tag(owner)?))
}

/// How a process is expected to end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LifetimeKind {
    /// Has a deadline (given or estimated).
    #[default]
    Bounded,
    /// Lives while its owner renews a lease (agent backend processes).
    Lease,
    /// Cannot be estimated (`tail -f`, dev servers): shown in the GUI, never auto-closed.
    Unbounded,
    /// An enabled bash daemon: may run forever.
    Daemon,
}

impl LifetimeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LifetimeKind::Bounded => "bounded",
            LifetimeKind::Lease => "lease",
            LifetimeKind::Unbounded => "unbounded",
            LifetimeKind::Daemon => "daemon",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "bounded" => LifetimeKind::Bounded,
            "lease" => LifetimeKind::Lease,
            "unbounded" => LifetimeKind::Unbounded,
            "daemon" => LifetimeKind::Daemon,
            _ => return None,
        })
    }
}

/// Environment variables a spawner adds to a child so sub-zero can attribute it.
/// `run` = the value of [`ENV_RUN`] in the spawner's own environment (empty if unknown).
pub fn tag_env(
    run: &str,
    owner: &ProcOwner,
    lifetime: LifetimeKind,
    deadline_ms: Option<Millis>,
    signature: Option<&str>,
) -> Vec<(String, String)> {
    let mut v = vec![
        (ENV_TAG.to_string(), format!("{run}/{}", owner.tag())),
        (ENV_LIFETIME.to_string(), lifetime.as_str().to_string()),
    ];
    if let Some(d) = deadline_ms {
        v.push((ENV_DEADLINE.to_string(), d.to_string()));
    }
    if let Some(s) = signature {
        v.push((ENV_SIG.to_string(), s.to_string()));
    }
    v
}

/// [`tag_env`] using the current process's [`ENV_RUN`].
pub fn tag_env_here(
    owner: &ProcOwner,
    lifetime: LifetimeKind,
    deadline_ms: Option<Millis>,
    signature: Option<&str>,
) -> Vec<(String, String)> {
    let run = std::env::var(ENV_RUN).unwrap_or_default();
    tag_env(&run, owner, lifetime, deadline_ms, signature)
}

/// A process a spawner just started, reported through [`report_spawn`].
#[derive(Clone, Debug, PartialEq)]
pub struct Spawned {
    pub pid: u32,
    pub owner: ProcOwner,
    pub lifetime: LifetimeKind,
    pub deadline_ms: Option<Millis>,
    pub signature: Option<String>,
}

type Reporter = std::sync::Arc<dyn Fn(Spawned) + Send + Sync>;
static REPORTER: std::sync::RwLock<Option<Reporter>> = std::sync::RwLock::new(None);

/// Install (or clear) the process-wide spawn reporter. mlcd installs one that
/// forwards to sub-zero as [`SzRequest::Register`]. macOS hides the environment of
/// platform binaries (`/bin/bash`, `sandbox-exec`, …) from other processes, so the
/// env tag alone cannot attribute them: spawners report what they start.
pub fn set_spawn_reporter(f: Option<Reporter>) {
    *REPORTER.write().unwrap_or_else(|e| e.into_inner()) = f;
}

/// Report a freshly spawned child (no-op when no reporter is installed). Never blocks.
pub fn report_spawn(s: Spawned) {
    let f = REPORTER.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(f) = f {
        f(s);
    }
}

/// Process identity that survives pid reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProcKey {
    pub pid: u32,
    /// Process start time, microseconds since the epoch.
    pub start_us: u64,
}

/// How sub-zero learned about a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackedVia {
    /// sub-zero launched it (daemon script, UI).
    Launched,
    /// The spawner registered it explicitly.
    Registered,
    /// Found by its [`ENV_TAG`].
    Tag,
    /// Seen as a descendant of a tracked process (kept after reparenting).
    Ancestry,
}

/// Where a deadline came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum EstimateSource {
    /// The spawner set [`ENV_DEADLINE`] / a timeout hint.
    Hint,
    /// Matched a rule in `subzero/rules.toml`.
    Rule { pattern: String },
    /// Learned: p95 of past durations for the signature, ×2.
    History { p95_ms: u64, samples: u32 },
    /// No estimate possible.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ProcState {
    Running,
    /// Moved to background QoS (efficiency cores, throttled I/O).
    Deprioritized,
    /// Past its estimate × grace: waiting for the human in the GUI.
    Overdue,
    /// SIGTERM sent, SIGKILL pending.
    Terminating,
    Exited { code: Option<i32>, signal: Option<i32> },
}

/// One supervised process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcInfo {
    pub key: ProcKey,
    pub ppid: u32,
    pub pgid: u32,
    pub owner: ProcOwner,
    pub argv: Vec<String>,
    /// Normalized signature (`argv0 [subcommand]` when the spawner gave none).
    pub signature: String,
    pub started_ms: Millis,
    pub lifetime: LifetimeKind,
    pub estimate: EstimateSource,
    /// When the process is expected to have ended (None for unbounded/daemon/lease).
    pub deadline_ms: Option<Millis>,
    /// Physical footprint (includes GPU/IOSurface memory on Apple silicon).
    pub mem_bytes: u64,
    /// CPU usage over the last sample, in cores (1.0 = one core fully busy).
    pub cpu_cores: f32,
    pub state: ProcState,
    pub tracked_via: TrackedVia,
}

/// Resource budget (whole tree or one owner's share).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub cpu_cores: f32,
    pub mem_bytes: u64,
    /// Unified memory on Apple silicon: GPU allocations count in `mem_bytes` too.
    pub gpu_mem_bytes: u64,
    /// Disk for per-task build dirs and caches (None = unlimited).
    pub disk_bytes: Option<u64>,
}

/// Hardware the budget was derived from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hardware {
    pub cpu_model: String,
    pub cores: u32,
    pub perf_cores: u32,
    pub efficiency_cores: u32,
    pub mem_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnerUsage {
    pub owner: ProcOwner,
    pub share: Budget,
    pub cpu_cores: f32,
    pub mem_bytes: u64,
    pub procs: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetUsage {
    pub hardware: Hardware,
    pub budget: Budget,
    pub cpu_cores: f32,
    pub mem_bytes: u64,
    pub per_owner: Vec<OwnerUsage>,
}

/// Budget overrides (`subzero/config.toml`); `None` keeps the hardware default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BudgetOverrides {
    pub cpu_cores: Option<f32>,
    pub mem_bytes: Option<u64>,
    /// RAM left for the rest of the machine (default 4 GiB).
    pub headroom_bytes: Option<u64>,
    pub gpu_mem_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    Always,
    #[default]
    OnFailure,
    Never,
}

/// `# mlc: key=value …` header of a daemon script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct DaemonHeader {
    pub description: Option<String>,
    pub mem_bytes: Option<u64>,
    pub cpu_cores: Option<f32>,
    pub restart: RestartPolicy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub name: String,
    pub path: PathBuf,
    pub enabled: bool,
    pub header: DaemonHeader,
    pub running: Option<ProcKey>,
    pub restarts: u32,
    pub last_exit: Option<ProcState>,
    /// The running process was started from a binary that has since been replaced on disk (or that differs from
    /// `releases/current`): it needs a restart to run the current code (docs/specs/updates.md §9).
    #[serde(default)]
    pub stale: bool,
    /// The executable the daemon runs (resolved through `MLC_BIN_DIR`), when known.
    #[serde(default)]
    pub binary: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiBuildStatus {
    /// Staged, never run.
    Candidate,
    /// Ran past the probation window without crashing.
    Good,
    /// Crashed during probation; never auto-selected again.
    Bad,
    /// A custom build that no longer fits the active release (docs/specs/updates.md §10.2): kept, not selected.
    Stale,
}

/// Where a UI build came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiOrigin {
    /// Imported from the binary shipped with a release (or next to `subzero` in dev mode).
    #[default]
    Shipped,
    /// Staged by an agent (a custom UI).
    Staged,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiBuild {
    pub id: String,
    pub path: PathBuf,
    pub created_ms: Millis,
    pub status: UiBuildStatus,
    pub current: bool,
    pub previous: bool,
    /// Who staged it and why (agent id / message).
    pub note: Option<String>,
    #[serde(default)]
    pub origin: UiOrigin,
    /// Identity read from the file (never by running it); `None` for a build that predates embedding.
    #[serde(default)]
    pub built_against: Option<crate::build::BuildInfo>,
    /// The release a shipped import came from.
    #[serde(default)]
    pub release: Option<String>,
    /// For a custom build: the active release's version when it is newer than the one this build is based on.
    #[serde(default)]
    pub behind_release: Option<String>,
}

/// Where a release is in its life (docs/specs/updates.md §4.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStatus {
    /// Verified and installed, never activated.
    #[default]
    Staged,
    /// Current; still in probation.
    Active,
    /// Survived probation.
    Good,
    /// Failed a health check or probation and was rolled back from.
    Bad,
}

/// An installed release as sub-zero reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// `<version>+<commit>`.
    pub id: String,
    pub version: String,
    pub commit: String,
    pub channel: String,
    pub status: ReleaseStatus,
    /// `releases/current` points here.
    pub active: bool,
    /// `releases/previous` points here.
    pub previous: bool,
    pub installed_ms: Millis,
    #[serde(default)]
    pub activated_ms: Option<Millis>,
    #[serde(default)]
    pub api: u32,
    #[serde(default)]
    pub store_schema: u32,
    /// Signed by a trusted key (false: a local dev release).
    #[serde(default)]
    pub signed: bool,
    /// Ids (16 hex chars) of the trusted keys that verified the manifest; empty for a local dev release.
    #[serde(default)]
    pub signed_by: Vec<String>,
    /// `subzero` in this release differs from the running one (restart sub-zero to finish updating, §7.9).
    #[serde(default)]
    pub subzero_differs: bool,
}

/// One graduated enforcement step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum EnforceAction {
    Deprioritize,
    Term,
    Kill,
    /// An orphan from a previous run (or of a dead owner) was reaped.
    Reaped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SzStatus {
    pub version: String,
    pub run: String,
    pub pid: u32,
    pub started_ms: Millis,
    /// True when started by launchd (false in tests / in-process).
    pub launchd: bool,
    pub procs: u32,
    pub overdue: u32,
    pub unbounded: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum SzRequest {
    /// Must be first on a direct connection.
    Hello { protocol_version: u32, client: String },
    /// Receive [`SzEvent`]s on this connection.
    Subscribe,
    Status,
    ListProcs { owner: Option<ProcOwner> },
    /// Explicit registration (optional: the env tag is enough). Gives an
    /// immediate attribution instead of waiting for the next scan.
    Register {
        pid: u32,
        owner: ProcOwner,
        lifetime: LifetimeKind,
        deadline_ms: Option<Millis>,
        signature: Option<String>,
    },
    /// Renew the lease of every `Lease` process of `owner` for `lease_ms`.
    RenewLease { owner: ProcOwner, lease_ms: u64 },
    /// The owner is finished: terminate everything it owns (graduated, short grace).
    ReleaseOwner { owner: ProcOwner },
    /// Push a deadline out by `by_ms`, or (`None`) acknowledge an overdue /
    /// unbounded process so it stops being flagged.
    Extend { key: ProcKey, by_ms: Option<u64> },
    /// Graduated TERM → KILL of one process group.
    Kill { key: ProcKey },
    /// Write `daemons/<name>.bash` that runs this process's argv (NOT enabled).
    PromoteToDaemon { key: ProcKey, name: String },
    Budget,
    SetBudget { overrides: BudgetOverrides },
    ListDaemons,
    EnableDaemon { name: String },
    DisableDaemon { name: String },
    RestartDaemon { name: String },
    ListUiBuilds,
    /// Copy `binary` into `ui/builds/<id>` as a candidate.
    StageUiBuild { binary: PathBuf, note: Option<String> },
    /// Make `id` current (previous ← old current), restart the UI, probation 30s.
    ApplyUiBuild { id: String },
    /// Switch back to `previous` and restart the UI.
    RollbackUi,
    /// Start (or focus, if running) the supervised UI. Used by the launcher.
    LaunchUi { args: Vec<String> },
    /// Stop everything and exit (tests / uninstall).
    Shutdown,

    // ── releases (docs/specs/updates.md §7; additive) ──
    /// Switch to the staged release `id`: re-verify, quiesce mlcd (up to `drain_ms`), switch `current`, restart
    /// mlcd, health-check, apply the UI policy, probation; roll back on failure. Answers
    /// [`SzResponse::Release`] once the switch is committed or refused.
    ActivateRelease { id: String, drain_ms: u64 },
    /// Switch back to `previous` (restoring the database backup when the last activation migrated it).
    /// Answers [`SzResponse::Release`].
    RollbackRelease,
    /// Restart the UI and re-run the custom-vs-default policy (docs/specs/updates.md §10.2) without recording an
    /// explicit acceptance of a build (unlike `ApplyUiBuild`). What the compatibility banner's "Relaunch" uses.
    RestartUi,
    /// Installed releases, newest first. Answers [`SzResponse::Releases`].
    ListReleases,

    // ── schedules (docs/specs/agentic-ui.md Part 4, `crate::schedule`; additive) ──
    /// Validate ([`NewSchedule::validate`]) and store, enabled. A duplicate
    /// (same cron, command and target) is refused with `Conflict`. Answers [`SzResponse::Schedule`].
    ScheduleAdd { schedule: NewSchedule },
    /// Every schedule, by id. Answers [`SzResponse::Schedules`].
    ScheduleList,
    /// Answers `Ok`. A run in progress finishes and is still delivered.
    ScheduleRemove { id: ScheduleId },
    /// Stop firing (kept). Answers [`SzResponse::Schedule`].
    SchedulePause { id: ScheduleId },
    /// Fire again from the next matching minute (no catch-up for the pause). Answers [`SzResponse::Schedule`].
    ScheduleResume { id: ScheduleId },
    /// Fired runs mlcd has not acknowledged yet, oldest first. Answers [`SzResponse::ScheduleRuns`].
    ScheduleUndelivered,
    /// mlcd posted every run with `seq <= upto`: drop them from the outbox. Answers `Ok`.
    ScheduleDelivered { upto: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "data")]
pub enum SzResponse {
    Ok,
    Hello {
        protocol_version: u32,
        version: String,
        #[serde(default)]
        build: Option<crate::build::BuildInfo>,
    },
    Status(SzStatus),
    Procs(Vec<ProcInfo>),
    Proc(ProcInfo),
    Budget(BudgetUsage),
    Daemons(Vec<DaemonInfo>),
    Daemon(DaemonInfo),
    UiBuilds(Vec<UiBuild>),
    UiBuild(UiBuild),
    // ── releases ──
    Release(ReleaseInfo),
    Releases(Vec<ReleaseInfo>),
    // ── schedules ──
    Schedule(Schedule),
    Schedules(Vec<Schedule>),
    ScheduleRuns(Vec<ScheduleRun>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event", content = "data")]
pub enum SzEvent {
    ProcStarted(ProcInfo),
    /// State/usage changed noticeably (state transition, ±10% mem, new deadline).
    ProcUpdated(ProcInfo),
    ProcExited { key: ProcKey, owner: ProcOwner, state: ProcState },
    Enforced { key: ProcKey, owner: ProcOwner, action: EnforceAction, reason: String },
    /// A process passed estimate × grace, or is unbounded: the human decides.
    NeedsAttention(ProcInfo),
    BudgetUpdated(BudgetUsage),
    DaemonChanged(DaemonInfo),
    UiBuildChanged(UiBuild),
    UiRolledBack { from: String, to: String, reason: String },
    /// A custom UI no longer fits the active release; the shipped UI took over (docs/specs/updates.md §10.2).
    UiFellBack { from: String, to: String, reason: String },
    // ── releases ──
    ReleaseChanged(ReleaseInfo),
    ReleaseRolledBack { from: String, to: String, reason: String },
    /// A daemon runs from a binary that was replaced on disk.
    DaemonStale { name: String, running_since_ms: Millis, binary_mtime_ms: Millis },
    // ── schedules ──
    /// Added, paused, resumed, or its last run recorded.
    ScheduleChanged(Schedule),
    ScheduleRemoved { id: ScheduleId },
    /// A run ended: mlcd posts it to its target, then sends `ScheduleDelivered`.
    ScheduleFired(ScheduleRun),
}

impl SzEvent {
    /// Owner the event concerns, if any (mlcd posts enforcement notices to agent rooms).
    pub fn owner(&self) -> Option<&ProcOwner> {
        match self {
            SzEvent::ProcStarted(p) | SzEvent::ProcUpdated(p) | SzEvent::NeedsAttention(p) => Some(&p.owner),
            SzEvent::ProcExited { owner, .. } | SzEvent::Enforced { owner, .. } => Some(owner),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SzClientFrame {
    pub id: u64,
    pub request: SzRequest,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SzServerFrame {
    Response { id: u64, result: Result<SzResponse, RpcError> },
    Event { event: SzEvent },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_tag_roundtrip() {
        for o in [
            ProcOwner::SubZero,
            ProcOwner::Daemon("mlcd".into()),
            ProcOwner::Ui,
            ProcOwner::Agent(AgentId::new()),
            ProcOwner::Cli,
            ProcOwner::Other("delegate:claude".into()),
        ] {
            assert_eq!(ProcOwner::parse_tag(&o.tag()), Some(o.clone()));
        }
        let env = tag_env("r1", &ProcOwner::Ui, LifetimeKind::Bounded, Some(5), Some("cargo test"));
        assert_eq!(parse_tag_value(&env[0].1), Some(("r1".into(), ProcOwner::Ui)));
        assert!(env.iter().any(|(k, v)| k == ENV_DEADLINE && v == "5"));
    }

    #[test]
    fn schedule_frames_roundtrip() {
        use crate::schedule::*;
        assert_eq!(ProcOwner::parse_tag(&schedule_owner(ScheduleId(3)).tag()), Some(schedule_owner(ScheduleId(3))));
        let add = SzRequest::ScheduleAdd {
            schedule: NewSchedule { cron: "*/5 * * * *".into(), command: "date".into(), target: ScheduleTarget::None, label: "d".into(), ..Default::default() },
        };
        for request in [add, SzRequest::ScheduleList, SzRequest::SchedulePause { id: ScheduleId(1) }, SzRequest::ScheduleUndelivered] {
            let f = SzClientFrame { id: 2, request };
            let j = serde_json::to_string(&f).unwrap();
            assert_eq!(serde_json::from_str::<SzClientFrame>(&j).unwrap(), f);
        }
        let run = ScheduleRun {
            seq: 7,
            schedule: ScheduleId(1),
            label: "d".into(),
            command: "date".into(),
            target: ScheduleTarget::None,
            started_ms: 1,
            status: RunStatus { exit_code: Some(1), signal: None, duration_ms: 5, ok: false, error: None },
            stdout: String::new(),
            stderr: "no".into(),
            stdout_truncated: false,
            stderr_truncated: false,
            catch_up: true,
            once: false,
        };
        let e = SzServerFrame::Event { event: SzEvent::ScheduleFired(run) };
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<SzServerFrame>(&j).unwrap(), e);
    }

    #[test]
    fn frames_roundtrip() {
        let f = SzClientFrame { id: 1, request: SzRequest::RenewLease { owner: ProcOwner::Ui, lease_ms: 10 } };
        let j = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<SzClientFrame>(&j).unwrap(), f);
    }
}
