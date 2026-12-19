//! Release activation, rollback and listing (docs/specs/updates.md §7). **Owner: work package J
//! (`sz-activate`).**
//!
//! ## What is guaranteed
//! * **Refuse first, change nothing.** `ActivateRelease` checks (in this order) that the release exists, is
//!   `Staged` or `Good` and is not already current, that every file still matches its own `release.json`
//!   ([`Releases::reverify`]), that it would not lower the database schema, and that nobody else holds
//!   `releases/.lock`. A refusal leaves `current`, statuses and mlcd as they were (a quiesced mlcd is resumed).
//! * **The request answers when the switch is committed or refused, at the latest after
//!   [`ReleaseTuning::accept_window`].** Quiescing mlcd can take as long as its busiest agent (the drain, ten
//!   minutes by default) and the caller is mlcd or the CLI: when the drain outlasts the window the request is
//!   answered as *accepted* (the release as it is, not yet active) and the quiesce, the switch and everything
//!   after it run on a background thread, reported through events (`ReleaseChanged`, `UiFellBack`,
//!   `ReleaseRolledBack`) and `releases/last-activation.json`. The control socket is never blocked for the
//!   probation, and an activation survives its client disconnecting (mlcd, the usual caller, is killed by the
//!   very restart it asked for).
//! * **Failure rolls back.** Whatever goes wrong after the switch (mlcd will not restart, answers with another
//!   build, dies, the UI cannot start, two crashes in probation) switches `current` back, marks the release
//!   `Bad`, restores the database backup **only** when `backups/last-migration.json` says a migration ran at or
//!   after this activation started, restarts mlcd and re-applies the UI policy.
//! * **The database is never replaced while mlcd runs, never half-replaced, and the migrated file is never
//!   lost:** mlcd is stopped and kept down, the backup is copied to a temporary file next to the database, the
//!   migrated database is kept as `malachite.db.migrated-<ms>` (its `-wal`/`-shm` beside it, so a stale WAL can
//!   never be applied to the restored file), and the restored file takes its place with one `rename(2)`.
//! * **A later manual rollback never restores a snapshot over newer data.** Only a rollback while the release
//!   is still `Active` (in probation) may restore; after probation a rollback refuses when the previous release
//!   cannot open the current database, and says what to do.
//! * **An activation always has an owner.** `releases/activation.json` (`{id, from, since_ms}`) is written
//!   before mlcd is quiesced and removed when the activation ended (`Good`, rolled back, refused). A sub-zero
//!   that finds it at its start ([`reconcile`]) takes the activation over: the release that is current and not
//!   yet verified goes through the health check, the UI step and the probation again (mlcd was started from it
//!   by this very sub-zero), and rolls back when it fails; an activation that never switched just resumes mlcd.
//!   So a sub-zero restart (crash, launchd, logout, `subzero install`) can never leave an unverified release
//!   current with nobody watching it.
//! * **Outcomes survive the mlcd restart.** `releases/last-activation.json`
//!   (`{id, outcome: applied|rolled_back, reason, ms, to?}`) is written before mlcd is restarted, so the mlcd
//!   that comes up reads it (the daemon's update service reports `last_outcome` from it).
//!
//! ## What is not
//! * mlcd must be supervised (`daemons/enabled/mlcd`) for the restart, the health check and the database
//!   restore. A sub-zero that does not run mlcd (or an mlcd started by hand) only gets the link switched and the
//!   UI policy applied; the unmanaged mlcd keeps its old code and `Resume`s.
//! * `subzero` itself is never replaced (§7.9): [`ReleaseInfo::subzero_differs`] says when its release differs.
//!
//! ## Threads
//! Requests run on the blocking pool; an activation owns the flock `releases/.lock` and one
//! [`ReleaseRuntime`] slot until its health check and UI step are done (a second activation or rollback gets
//! `Conflict`), then drops the flock for the probation and re-takes it to record `Good`.
//! A manual `RollbackRelease` during the probation bumps an epoch: the probation thread notices and ends
//! quietly. Shutdown ends every wait without rolling anything back.

use crate::supervisor::Shared;
use crate::ui::ReleaseFacts;
use mlc_protocol::build::BuildInfo;
use mlc_protocol::subzero::*;
use mlc_protocol::wire;
use mlc_protocol::{now_ms, ClientFrame, ErrorCode, Millis, Request, Response, RpcError, ServerFrame};
use mlc_release::error::ReleaseError;
use mlc_release::layout::{ReleaseLock, Releases};
use mlc_release::manifest::{self, Manifest, ReleaseId};
use mlc_release::verify::Sha256Stream;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use std::{fs, io};

/// The database file in `$MLC_HOME`.
const DB_FILE: &str = "malachite.db";
/// `releases/last-activation.json`.
pub const LAST_ACTIVATION_FILE: &str = "last-activation.json";
/// Longest drain a caller can ask for (30 minutes): `drain_ms` comes over a socket.
const MAX_DRAIN_MS: u64 = 30 * 60 * 1000;
/// `last-migration.json` and `last-activation.json` are tiny; anything bigger is not ours.
const MAX_JSON_BYTES: u64 = 64 * 1024;
/// How often a wait on mlcd looks at shutdown.
const SLICE: Duration = Duration::from_millis(100);
/// Crashes of mlcd or the UI inside the probation that end it.
const PROBATION_CRASHES: u32 = 2;
/// A request that needs `releases/.lock` waits this long for a holder that is about to let go (an activation
/// recording `Good`, a staging commit) before it answers "in progress". A long holder (a health check) still
/// gets the answer.
const LOCK_GRACE: Duration = Duration::from_millis(300);

// ───────────────────────────────── tuning and bookkeeping ─────────────────────────────────

/// The timings of an activation. The defaults are the spec's; tests make them short
/// ([`SubZeroHandle::set_release_tuning`](crate::SubZeroHandle::set_release_tuning)).
#[derive(Clone, Debug)]
pub struct ReleaseTuning {
    /// `ActivateRelease` answers at the latest this long after the request, even if mlcd is still draining its
    /// agents (the activation then goes on in the background).
    pub accept_window: Duration,
    /// mlcd must report the release's build within this long after its restart (spec: 45 s).
    pub health_timeout: Duration,
    /// ... and then stay up (same process, still answering) this long (spec: 10 s).
    pub health_stable: Duration,
    /// With mlcd and the UI alive this long, the release becomes `Good` (spec: 120 s).
    pub probation: Duration,
    /// How often the health check and the probation look.
    pub poll: Duration,
    /// One `Hello` / `Resume` to mlcd gets this long (a connect that fails is "unreachable" at once).
    pub mlcd_io_timeout: Duration,
    /// Slack on top of `drain_ms` when waiting for mlcd's `Quiesced`.
    pub quiesce_margin: Duration,
    /// How long a rollback waits for mlcd to be gone before it touches the database.
    pub stop_timeout: Duration,
    /// How long to wait for `releases/.lock` when the activation must re-take it (rollback, `Good`).
    pub lock_wait: Duration,
    /// Drain of a manual `RollbackRelease`.
    pub rollback_drain_ms: u64,
    /// The `subzero` binary to compare releases with (default: the running executable).
    pub subzero_exe: Option<PathBuf>,
}

impl Default for ReleaseTuning {
    fn default() -> Self {
        Self {
            accept_window: Duration::from_secs(5),
            health_timeout: Duration::from_secs(45),
            health_stable: Duration::from_secs(10),
            probation: Duration::from_secs(120),
            poll: Duration::from_millis(250),
            mlcd_io_timeout: Duration::from_secs(5),
            quiesce_margin: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(20),
            lock_wait: Duration::from_secs(10),
            rollback_drain_ms: 5_000,
            subzero_exe: None,
        }
    }
}

/// What the supervisor shares with this module: the timings, and who is activating what.
#[derive(Default)]
pub(crate) struct ReleaseRuntime {
    tuning: Mutex<ReleaseTuning>,
    book: Mutex<Book>,
    /// Size and SHA-256 of the running `subzero` (computed once, on the first listing).
    running_exe: OnceLock<Option<(u64, String)>>,
}

#[derive(Default)]
struct Book {
    /// Bumped by every committed switch (activation or rollback). A probation thread whose epoch is no longer
    /// current has been superseded and ends quietly.
    epoch: u64,
    /// The activation of this process that has not finished its health check and probation yet.
    running: Option<String>,
}

impl ReleaseRuntime {
    pub(crate) fn with_tuning(t: ReleaseTuning) -> Self { Self { tuning: Mutex::new(t), ..Self::default() } }
    pub(crate) fn tuning(&self) -> ReleaseTuning { self.tuning.lock().clone() }
    pub(crate) fn set_tuning(&self, t: ReleaseTuning) { *self.tuning.lock() = t; }
    fn epoch(&self) -> u64 { self.book.lock().epoch }
    fn bump(&self) -> u64 {
        let mut b = self.book.lock();
        b.epoch = b.epoch.saturating_add(1);
        b.epoch
    }
    /// Claim the slot for the activation of `id`. Refused while a previous activation of this process is still
    /// in its health check or probation (`still_active` says whether that release is still `Active`): once it
    /// is `Good` or `Bad` it is over, even if its thread has not finished tidying up.
    fn begin(&self, id: &str, still_active: impl Fn(&str) -> bool) -> Result<(), RpcError> {
        let mut b = self.book.lock();
        if let Some(running) = &b.running
            && still_active(running)
        {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("release {running} is still being activated (health check or probation); wait for it to finish, or roll it back"),
            ));
        }
        b.running = Some(id.to_string());
        Ok(())
    }
    /// Is the activation of `id` still in flight in this process (health check or probation)?
    fn is_running(&self, id: &str) -> bool { self.book.lock().running.as_deref() == Some(id) }
    /// Free the slot, unless a later activation took it over.
    fn end(&self, id: &str) {
        let mut b = self.book.lock();
        if b.running.as_deref() == Some(id) {
            b.running = None;
        }
    }
}

/// Clears the "an activation is running" slot when dropped (also if the thread panics).
struct RunGuard(Arc<Shared>, String);

impl Drop for RunGuard {
    fn drop(&mut self) { self.0.release.end(&self.1); }
}

/// Keeps mlcd down while it is held; dropping it (an early exit, a panic) starts mlcd again.
struct PauseGuard {
    shared: Arc<Shared>,
    armed: bool,
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.shared.with_daemons(|r| r.resume("mlcd"));
        }
    }
}

// ───────────────────────────────── requests ─────────────────────────────────

/// Serve `ActivateRelease`, `RollbackRelease`, `ListReleases` and `RestartUi` (blocking pool).
pub(crate) fn handle(shared: &Arc<Shared>, req: SzRequest) -> Result<SzResponse, RpcError> {
    match req {
        SzRequest::ListReleases => list(shared),
        SzRequest::ActivateRelease { id, drain_ms } => activate(shared, &id, drain_ms),
        SzRequest::RollbackRelease => rollback_on_request(shared),
        SzRequest::RestartUi => {
            let facts = current_facts(&shared.cfg.data_dir);
            shared.restart_ui_with_policy(facts)?;
            Ok(SzResponse::Ok)
        }
        other => Err(RpcError::internal(format!("not a release request: {other:?}"))),
    }
}

fn conflict(msg: impl Into<String>) -> RpcError { RpcError::new(ErrorCode::Conflict, msg) }

fn lock_error(e: ReleaseError) -> RpcError {
    match e {
        ReleaseError::Locked => conflict("another update or activation is in progress; try again in a moment"),
        other => RpcError::internal(format!("cannot take the releases lock: {other}")),
    }
}

/// `releases/.lock`, waiting up to [`LOCK_GRACE`] for a holder that is about to let go.
fn lock_with_grace(releases: &Releases) -> Result<ReleaseLock, RpcError> {
    let end = Instant::now() + LOCK_GRACE;
    loop {
        match releases.lock() {
            Err(ReleaseError::Locked) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            other => return other.map_err(lock_error),
        }
    }
}

fn list(shared: &Arc<Shared>) -> Result<SzResponse, RpcError> {
    let releases = Releases::new(&shared.cfg.data_dir);
    let mut all = releases.list().map_err(RpcError::internal)?;
    for info in &mut all {
        shared.decorate(&releases, info);
    }
    Ok(SzResponse::Releases(all))
}

impl Shared {
    /// Fill in what only sub-zero knows: whether this release's `subzero` is another file than the running one.
    fn decorate(&self, releases: &Releases, info: &mut ReleaseInfo) {
        info.subzero_differs = self.subzero_differs(releases, &info.id);
    }

    fn subzero_differs(&self, releases: &Releases, id: &str) -> bool {
        let Ok(rid) = ReleaseId::parse(id) else { return false };
        let theirs = releases.bin_dir(&rid).join("subzero");
        let exe = self.release.tuning().subzero_exe.or_else(|| std::env::current_exe().ok());
        let Some(exe) = exe else { return false };
        let running = self.release.running_exe.get_or_init(|| {
            let size = fs::metadata(&exe).ok()?.len();
            Some((size, file_sha256(&exe).ok()?))
        });
        let Some((run_size, run_sha)) = running else { return false };
        // Unreadable release file: unknown, so no nag.
        let Ok(md) = fs::symlink_metadata(&theirs) else { return false };
        if md.len() != *run_size {
            return true;
        }
        file_sha256(&theirs).map(|sha| sha != *run_sha).unwrap_or(false)
    }
}

fn file_sha256(path: &Path) -> io::Result<String> {
    let mut f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let mut h = Sha256Stream::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finish());
        }
        h.update(buf.get(..n).unwrap_or_default());
    }
}

// ───────────────────────────────── activation ─────────────────────────────────

/// Everything the background half of an activation needs.
struct Job {
    shared: Arc<Shared>,
    releases: Releases,
    to: ReleaseId,
    manifest: Manifest,
    signed: bool,
    facts: ReleaseFacts,
    from: Option<ReleaseId>,
    since_ms: Millis,
    /// `0` until the switch is committed (then the epoch of this activation).
    epoch: u64,
    /// How long mlcd may drain its agents.
    drain_ms: u64,
    /// The old mlcd answered `Quiesce`.
    quiesced: bool,
    /// mlcd runs under sub-zero (restart, health check and database restore apply).
    managed: bool,
    /// An activation of an earlier sub-zero that this one took over ([`reconcile`]): the switch is done and mlcd
    /// was started from the release by this sub-zero's runner, so there is no restart.
    resumed: bool,
    /// Answers the request once the switch is committed or refused (`None` after the answer, or when resumed).
    reply: Option<mpsc::Sender<Result<ReleaseInfo, RpcError>>>,
    /// `releases/.lock`, until the UI step is done.
    lock: Option<ReleaseLock>,
    _guard: RunGuard,
}

/// Why the background half stopped.
enum Halt {
    /// Shutdown, or a manual rollback took over: leave everything as it is.
    Abort,
    /// Roll back, for this reason.
    Fail(String),
}

/// `releases/activation.json`: an activation that was accepted and has not ended (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Intent {
    /// The release being activated.
    id: String,
    /// What `current` was before (`None`: dev mode).
    from: Option<String>,
    /// When the activation started (the database is restored only for a migration at or after this).
    since_ms: Millis,
}

const INTENT_FILE: &str = "activation.json";

fn intent_path(home: &Path) -> PathBuf { mlc_release::layout::releases_root(home).join(INTENT_FILE) }

fn read_intent(home: &Path) -> Option<Intent> { read_json_bounded(&intent_path(home)) }

fn write_intent(home: &Path, i: &Intent) -> io::Result<()> { write_json_atomic(&intent_path(home), INTENT_FILE, i) }

/// The activation ended: nobody needs to take it over any more.
fn clear_intent(home: &Path) {
    if let Err(e) = fs::remove_file(intent_path(home))
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {e}", intent_path(home).display());
    }
}

fn activate(shared: &Arc<Shared>, id: &str, drain_ms: u64) -> Result<SzResponse, RpcError> {
    let since_ms = now_ms();
    let tuning = shared.release.tuning();
    let home = shared.cfg.data_dir.clone();
    let to = ReleaseId::parse(id).map_err(|_| RpcError::bad_request(format!("{id:?} is not a release id")))?;
    let releases = Releases::new(&home);
    shared.release.begin(to.as_str(), |running| {
        ReleaseId::parse(running).ok().and_then(|r| releases.get(&r).ok()).is_some_and(|i| i.status == ReleaseStatus::Active)
    })?;
    let guard = RunGuard(shared.clone(), to.to_string());
    let lock = lock_with_grace(&releases)?;

    // 1. Preconditions. Nothing has changed until all of them hold.
    let info = releases.get(&to).map_err(|e| match e {
        ReleaseError::NotFound(_) => RpcError::new(ErrorCode::NotFound, format!("release {to} is not installed (nothing was changed)")),
        other => conflict(format!("release {to} cannot be read: {other} (nothing was changed)")),
    })?;
    if info.active {
        return Err(conflict(format!("release {to} is the current release already")));
    }
    match info.status {
        ReleaseStatus::Staged | ReleaseStatus::Good => {}
        ReleaseStatus::Active => return Err(conflict(format!("release {to} is marked active (in probation) but is not current; it will not be activated again"))),
        ReleaseStatus::Bad => {
            return Err(conflict(format!(
                "release {to} failed an earlier activation and was rolled back; it will not be activated again. Install a newer release"
            )));
        }
    }
    releases
        .reverify(&to)
        .map_err(|e| conflict(format!("release {to} no longer matches its manifest ({e}); it was not activated. Delete it and install it again")))?;
    let manifest = read_manifest(&releases, &to).map_err(|e| conflict(format!("release {to}: {e}")))?;
    let cancel = || shared.is_shutting();
    let socket = mlcd_socket(&home);
    let running = mlcd_hello(&socket, &tuning, &cancel).ok().and_then(|h| h.build);
    // Local builds record store_schema 0 = unknown: the rule only applies when both sides know.
    if let Some(running) = running.as_ref()
        && manifest.store_schema != 0
        && running.store_schema != 0
        && manifest.store_schema < running.store_schema
    {
        let e = ReleaseError::SchemaDowngrade { release: manifest.store_schema, database: running.store_schema };
        return Err(conflict(format!("release {to} was not activated: {e}. Activating it would leave mlcd unable to open the database; install a release with schema {} or newer", running.store_schema)));
    }
    let managed = mlcd_managed(shared);
    let from = releases.current();

    // 2. Accepted: from here on somebody owns this activation, also if this process dies.
    write_intent(&home, &Intent { id: to.to_string(), from: from.as_ref().map(ToString::to_string), since_ms })
        .map_err(|e| RpcError::internal(format!("cannot record the activation of {to}: {e} (nothing was changed)")))?;

    let facts = facts_of(&releases, &to, &manifest);
    let (tx, rx) = mpsc::channel();
    let job = Job {
        shared: shared.clone(),
        releases,
        to: to.clone(),
        manifest,
        signed: info.signed,
        facts,
        from,
        since_ms,
        epoch: 0,
        drain_ms: drain_ms.min(MAX_DRAIN_MS),
        quiesced: false,
        managed,
        resumed: false,
        reply: Some(tx),
        lock: Some(lock),
        _guard: guard,
    };
    spawn_job(job);
    // The quiesce, the switch and the rest run on the job's thread; the answer comes when the switch is
    // committed (or refused), or, when mlcd is still draining its agents, once the window has passed.
    match rx.recv_timeout(tuning.accept_window) {
        Ok(answer) => answer.map(SzResponse::Release),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let releases = Releases::new(&home);
            let mut info = releases.get(&to).map_err(RpcError::internal)?;
            shared.decorate(&releases, &mut info);
            Ok(SzResponse::Release(info))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(RpcError::new(ErrorCode::Unavailable, "sub-zero stopped before the activation was accepted")),
    }
}

/// Run the background half. If the thread cannot be started the activation is refused on the spot (nothing
/// has been switched yet).
fn spawn_job(job: Job) {
    let slot = Arc::new(Mutex::new(Some(job)));
    let theirs = slot.clone();
    let spawned = std::thread::Builder::new().name("subzero-activate".into()).spawn(move || {
        if let Some(job) = theirs.lock().take() {
            job.run();
        }
    });
    if let Err(e) = spawned
        && let Some(mut job) = slot.lock().take()
    {
        job.refuse(RpcError::internal(format!("sub-zero could not start the activation thread: {e} (nothing was changed)")), false);
    }
}

impl Job {
    fn run(mut self) {
        if !self.resumed && !self.switch() {
            return;
        }
        match self.drive() {
            Ok(()) | Err(Halt::Abort) => {}
            Err(Halt::Fail(reason)) => self.roll_back(reason),
        }
    }

    /// Hand `answer` to the request, if it still waits. `false`: nobody does (the answer window passed, or the
    /// request is gone).
    fn answer(&mut self, answer: Result<ReleaseInfo, RpcError>) -> bool { self.reply.take().is_some_and(|tx| tx.send(answer).is_ok()) }

    /// The activation ends before anything was switched. `resume`: mlcd was quiesced and must work again.
    /// The caller hears about it in the answer; one that did not wait for it hears through the outcome file and
    /// `ReleaseRolledBack` (mlcd's update service shows it, a client that waits for events sees it).
    fn refuse(&mut self, why: RpcError, resume: bool) {
        let home = self.shared.cfg.data_dir.clone();
        if resume {
            resume_if(self.quiesced, &mlcd_socket(&home), &self.shared.release.tuning());
        }
        clear_intent(&home);
        let message = why.message.clone();
        if !self.answer(Err(why)) {
            tracing::warn!("activation of release {} failed after it was accepted: {message}", self.to);
            let to_name = self.releases.current().map_or_else(|| "dev".to_string(), |c| c.to_string());
            write_last_activation(
                &home,
                &LastActivation {
                    id: self.to.to_string(),
                    outcome: ActivationOutcome::RolledBack,
                    reason: message.clone(),
                    ms: now_ms(),
                    to: self.releases.current().map(|c| c.to_string()),
                },
            );
            let _ = self.shared.events.send(SzEvent::ReleaseRolledBack { from: self.to.to_string(), to: to_name, reason: message });
        }
    }

    /// Steps 2 and 3 of the spec: quiesce mlcd, switch `current`, record it. `false`: the activation ended here
    /// (refused, or sub-zero is shutting down).
    fn switch(&mut self) -> bool {
        let shared = self.shared.clone();
        let t = shared.release.tuning();
        let home = shared.cfg.data_dir.clone();
        let cancel = || shared.is_shutting();
        let socket = mlcd_socket(&home);

        // 2. Quiesce. An mlcd that is down, too old, or refuses is not a reason to stop.
        self.quiesced = quiesce(&socket, &t, self.drain_ms, &cancel);
        if shared.is_shutting() {
            // The intent stays: the next sub-zero resumes mlcd and forgets it.
            self.answer(Err(RpcError::new(ErrorCode::Unavailable, "sub-zero is shutting down")));
            return false;
        }

        // 3. Switch, and record it before mlcd is restarted (the new mlcd reads the outcome at its start).
        let (before_current, before_previous) = (self.releases.current(), self.releases.previous());
        let from = match self.releases.switch_current(&self.to) {
            Ok(old) => old,
            Err(e) => {
                let why = RpcError::internal(format!("cannot switch to {}: {e} (nothing was changed)", self.to));
                self.refuse(why, true);
                return false;
            }
        };
        if let Err(e) = self.releases.set_status(&self.to, ReleaseStatus::Active) {
            // Undo the links exactly: the failed activation must not leave `current` on a release nobody
            // activated, nor `previous` on one that never ran.
            if let Err(undo) = self.releases.restore_links(before_current.as_ref(), before_previous.as_ref()) {
                tracing::error!("cannot undo the switch to {}: {undo}", self.to);
            }
            let why = RpcError::internal(format!("cannot record release {} as active: {e} (nothing was changed)", self.to));
            self.refuse(why, true);
            return false;
        }
        self.from = from;
        self.epoch = shared.release.bump();
        write_last_activation(
            &home,
            &LastActivation { id: self.to.to_string(), outcome: ActivationOutcome::Applied, reason: format!("activated {}", self.to), ms: now_ms(), to: None },
        );
        emit_changed(&shared, &self.releases, self.from.iter().chain(std::iter::once(&self.to)));
        let answer = self.releases.get(&self.to).map_err(RpcError::internal).map(|mut i| {
            shared.decorate(&self.releases, &mut i);
            i
        });
        self.answer(answer);
        true
    }

    fn check_alive(&self) -> Result<(), Halt> {
        if self.shared.is_shutting() || self.shared.release.epoch() != self.epoch {
            return Err(Halt::Abort);
        }
        Ok(())
    }

    /// Steps 4 to 7 of the spec: restart mlcd, health check, UI, probation.
    fn drive(&mut self) -> Result<(), Halt> {
        let shared = self.shared.clone();
        let t = shared.release.tuning();
        // Subscribed before anything restarts, so no crash during the UI step is missed.
        let mut events = shared.events.subscribe();

        let mut old_key = None;
        if self.resumed {
            // Taken over from an earlier sub-zero: mlcd was started from this release by this one (or is not
            // supervised, and then there is nothing to restart). Whatever runs now is the one to check.
        } else if self.managed {
            old_key = mlcd_state(&shared).and_then(|s| s.running);
            match shared.with_daemons(|r| r.restart("mlcd")) {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(Halt::Fail(format!("sub-zero could not restart mlcd: {e:#}"))),
                None => return Err(Halt::Fail("sub-zero is not supervising daemons".into())),
            }
        } else {
            tracing::warn!("mlcd is not supervised by sub-zero: release {} is active, but mlcd keeps running its old code", self.to);
            resume_if(self.quiesced, &mlcd_socket(&shared.cfg.data_dir), &t);
        }
        if self.managed {
            self.health_check(&t, old_key)?;
        }
        self.check_alive()?;

        shared
            .apply_release_to_ui(Some(self.facts.clone()), false)
            .map_err(|e| Halt::Fail(format!("the UI could not be switched to release {}: {e:#}", self.to)))?;
        // The flock covers the switch and the UI; the probation does not need it.
        self.lock = None;

        self.probation(&t, &mut events)?;
        self.finish(&t);
        Ok(())
    }

    /// Step 5: the new mlcd reports the release's build and stays up.
    fn health_check(&self, t: &ReleaseTuning, old_key: Option<ProcKey>) -> Result<(), Halt> {
        let shared = &self.shared;
        let socket = mlcd_socket(&shared.cfg.data_dir);
        let cancel = || shared.is_shutting();
        let start = Instant::now();
        let mut matched: Option<(ProcKey, Instant)> = None;
        let mut problem = String::from("mlcd did not start");
        loop {
            self.check_alive()?;
            let state = mlcd_state(shared);
            if let Some(s) = &state
                && s.gave_up
            {
                return Err(Halt::Fail(format!("mlcd keeps crashing on release {} ({})", self.to, describe_exit(s.last_exit.as_ref()))));
            }
            let running = state.as_ref().and_then(|s| s.running);
            match matched {
                None => {
                    // Only a process that started after the restart request counts: the old one may still answer
                    // while it shuts down, and for a local build it reports the very same version.
                    match running {
                        Some(key) if Some(key) != old_key => match mlcd_hello(&socket, t, &cancel) {
                            Ok(h) => match health_mismatch(&self.manifest, self.signed, h.build.as_ref()) {
                                None => matched = Some((key, Instant::now())),
                                Some(why) => problem = why,
                            },
                            Err(MlcdError::Shutdown) => return Err(Halt::Abort),
                            Err(e) => problem = format!("mlcd does not answer ({e})"),
                        },
                        Some(_) => problem = "the old mlcd is still shutting down".into(),
                        None => problem = "mlcd has not started yet".into(),
                    }
                }
                Some((key, since)) => {
                    if running != Some(key) {
                        return Err(Halt::Fail(format!("mlcd stopped or restarted right after it came up on release {}", self.to)));
                    }
                    match mlcd_hello(&socket, t, &cancel) {
                        Ok(h) => {
                            if let Some(why) = health_mismatch(&self.manifest, self.signed, h.build.as_ref()) {
                                return Err(Halt::Fail(format!("mlcd changed its answer during the health check: {why}")));
                            }
                        }
                        Err(MlcdError::Shutdown) => return Err(Halt::Abort),
                        Err(e) => return Err(Halt::Fail(format!("mlcd stopped answering during the health check ({e})"))),
                    }
                    if since.elapsed() >= t.health_stable {
                        return Ok(());
                    }
                }
            }
            if matched.is_none() && start.elapsed() >= t.health_timeout {
                return Err(Halt::Fail(format!(
                    "mlcd did not come up healthy on release {} within {} s: {problem}",
                    self.to,
                    t.health_timeout.as_secs_f32().round()
                )));
            }
            std::thread::sleep(t.poll.max(Duration::from_millis(1)));
        }
    }

    /// Step 7: mlcd and the UI stay up. Two crashes (that sub-zero's own restart logic did not cure) end it.
    fn probation(&self, t: &ReleaseTuning, events: &mut tokio::sync::broadcast::Receiver<SzEvent>) -> Result<(), Halt> {
        use tokio::sync::broadcast::error::TryRecvError;
        let shared = &self.shared;
        // The leaders (pid) whose exits count: descendants share the owner and may fail for their own reasons.
        let mut leaders: std::collections::HashSet<u32> = std::collections::HashSet::new();
        if let Some(k) = mlcd_state(shared).and_then(|s| s.running) {
            leaders.insert(k.pid);
        }
        // A UI that was not restarted by this activation is still one whose crash counts.
        if let Some(pid) = shared.ui_pid() {
            leaders.insert(pid);
        }
        let until = Instant::now() + t.probation;
        let mut crashes = 0u32;
        loop {
            self.check_alive()?;
            loop {
                match events.try_recv() {
                    Ok(SzEvent::ProcStarted(p)) if p.tracked_via == TrackedVia::Launched && is_release_owner(&p.owner) => {
                        leaders.insert(p.key.pid);
                    }
                    Ok(SzEvent::ProcExited { key, owner, state }) if is_release_owner(&owner) && leaders.contains(&key.pid) && is_crash(&state) => {
                        crashes = crashes.saturating_add(1);
                        tracing::warn!(pid = key.pid, owner = %owner, "{} exited during the probation of {}: crash {crashes}", describe_exit(Some(&state)), self.to);
                    }
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                }
            }
            if crashes >= PROBATION_CRASHES {
                return Err(Halt::Fail(format!("mlcd or the UI crashed {crashes} times within the probation of release {}", self.to)));
            }
            if self.managed
                && let Some(s) = mlcd_state(shared)
                && s.gave_up
            {
                return Err(Halt::Fail(format!("mlcd keeps crashing on release {} ({})", self.to, describe_exit(s.last_exit.as_ref()))));
            }
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(t.poll.max(Duration::from_millis(1)));
        }
        if self.managed && mlcd_state(shared).is_none_or(|s| s.running.is_none()) {
            return Err(Halt::Fail(format!("mlcd is not running at the end of the probation of release {}", self.to)));
        }
        Ok(())
    }

    /// The probation passed: `Good`.
    fn finish(&self, t: &ReleaseTuning) {
        let lock = lock_or_proceed(&self.releases, t.lock_wait);
        if self.shared.is_shutting() || self.shared.release.epoch() != self.epoch {
            return;
        }
        let still = self.releases.get(&self.to).is_ok_and(|i| i.active && i.status == ReleaseStatus::Active);
        if !still {
            return;
        }
        let marked = self.releases.set_status(&self.to, ReleaseStatus::Good);
        if marked.is_ok() {
            clear_intent(&self.shared.cfg.data_dir);
        }
        // A release that stood its probation is the moment to forget the old ones (the newest few, `current` and
        // `previous` stay) and what a killed download left behind. Only with the flock: pruning needs it.
        if marked.is_ok() && lock.is_some() {
            match self.releases.prune(mlc_release::layout::KEEP_RELEASES) {
                Ok(0) => {}
                Ok(n) => tracing::info!("removed {n} old release director{}", if n == 1 { "y" } else { "ies" }),
                Err(e) => tracing::warn!("old releases could not be cleaned up: {e}"),
            }
        }
        // Let go of the flock first: whoever sees `Good` may ask for it at once.
        drop(lock);
        match marked {
            Ok(()) => {
                tracing::info!("release {} passed its probation", self.to);
                emit_changed(&self.shared, &self.releases, std::iter::once(&self.to));
            }
            Err(e) => tracing::warn!("cannot mark release {} good: {e}", self.to),
        }
    }

    /// Step 8.
    fn roll_back(mut self, reason: String) {
        let t = self.shared.release.tuning();
        let lock = self.lock.take().or_else(|| lock_or_proceed(&self.releases, t.lock_wait));
        if self.shared.is_shutting() || self.shared.release.epoch() != self.epoch {
            return; // superseded: somebody rolled back already
        }
        tracing::warn!("rolling back release {}: {reason}", self.to);
        let args = Rollback { from: self.to.clone(), to: self.from.clone(), restore_since: Some(self.since_ms), then: ReleaseStatus::Bad, reason };
        if let Err(e) = rollback_flow(&self.shared, &self.releases, args) {
            tracing::error!("rollback of release {} failed: {e}", self.to);
        }
        drop(lock);
    }
}

fn is_release_owner(owner: &ProcOwner) -> bool { matches!(owner, ProcOwner::Ui) || matches!(owner, ProcOwner::Daemon(n) if n == "mlcd") }

/// An exit that is not a clean quit and not our own SIGTERM.
fn is_crash(state: &ProcState) -> bool {
    match state {
        ProcState::Exited { code: Some(0), signal: None } => false,
        ProcState::Exited { signal: Some(s), .. } => *s != libc::SIGTERM,
        ProcState::Exited { .. } => true,
        _ => false,
    }
}

fn describe_exit(state: Option<&ProcState>) -> String {
    match state {
        Some(ProcState::Exited { code: Some(c), .. }) => format!("exit code {c}"),
        Some(ProcState::Exited { signal: Some(s), .. }) => format!("signal {s}"),
        Some(other) => format!("{other:?}"),
        None => "no exit recorded".into(),
    }
}

/// Does the build mlcd reports fit the release? `None`: yes. A signed release must match `version` and
/// `commit`. A local release (unsigned) is built from a dev checkout: the daemon reports `dev` or an embedded
/// commit while the manifest's commit is the embedded one or the digest, so only `version` and `api` count
/// (and that it is mlcd).
fn health_mismatch(m: &Manifest, signed: bool, build: Option<&BuildInfo>) -> Option<String> {
    let Some(b) = build else {
        return Some("mlcd does not report its build (it predates the handshake)".into());
    };
    if b.component != "mlcd" {
        return Some(format!("the process that answers is {:?}, not mlcd", b.component));
    }
    if b.version != m.version {
        return Some(format!("mlcd reports version {} instead of {}", b.version, m.version));
    }
    if signed {
        if !commits_match(&b.commit, &m.commit) {
            return Some(format!("mlcd reports commit {} instead of {}", b.commit, m.commit));
        }
    } else if b.api != m.api {
        return Some(format!("mlcd reports api {} instead of {}", b.api, m.api));
    }
    None
}

/// Equal, or one is an abbreviation (at least 7 hex digits) of the other: a manifest may carry the full hash
/// while the daemon embeds twelve digits.
fn commits_match(a: &str, b: &str) -> bool {
    let hex = |s: &str| s.len() >= 7 && s.bytes().all(|c| c.is_ascii_hexdigit());
    !a.is_empty() && (a == b || (hex(a) && hex(b) && (a.starts_with(b) || b.starts_with(a))))
}

// ───────────────────────────────── rollback ─────────────────────────────────

struct Rollback {
    /// The release being left.
    from: ReleaseId,
    /// Where to go; `None`: there was no release before (dev mode): `current` is removed.
    to: Option<ReleaseId>,
    /// Restore the database backup iff a migration ran at or after this time. `None`: never.
    restore_since: Option<Millis>,
    /// What the release being left becomes: `Bad` after a failure (it will not be activated again by itself), but
    /// not after a rollback the user asked for: a release that is fine is not banned for going back for a day.
    then: ReleaseStatus,
    reason: String,
}

/// Switch back, restore the database when that is warranted, restart mlcd and the UI, tell everybody. The
/// caller holds the flock (or, after a lock timeout, proceeds without it). Returns the final reason.
fn rollback_flow(shared: &Arc<Shared>, releases: &Releases, rb: Rollback) -> Result<String, String> {
    let home = &shared.cfg.data_dir;
    let t = shared.release.tuning();
    let managed = mlcd_managed(shared);
    let mut notes: Vec<String> = Vec::new();
    let mut paused: Option<PauseGuard> = None;

    // a. The database, only when the migration belongs to the activation being undone.
    let plan = match rb.restore_since {
        None => None,
        Some(since) => match plan_restore(home, since) {
            Ok(p) => p,
            Err(why) => {
                notes.push(format!("the database was not restored: {why}"));
                None
            }
        },
    };
    if let Some(plan) = &plan {
        if stop_mlcd_for_restore(shared, managed, &t, &mut paused) {
            match restore_database(home, plan) {
                Ok(kept) => {
                    // The marker described a migration that is undone now: a later one must not resume its
                    // snapshot (it predates whatever the restored database receives from here on).
                    let _ = fs::remove_file(home.join("backups").join("last-migration.json"));
                    notes.push(format!(
                    "the database was restored from its backup (schema {} again, was {}); the migrated database is kept as {}",
                    plan.from_schema,
                    plan.to_schema,
                    kept.map_or_else(|| "(there was none)".into(), |k| k.display().to_string())
                    ));
                }
                Err(e) => notes.push(format!("the database could NOT be restored from {}: {e}", plan.backup.display())),
            }
        } else {
            notes.push("the database was not restored because mlcd did not stop (it is running)".into());
        }
    }

    // b. Links and statuses.
    match &rb.to {
        Some(to) => {
            releases.switch_current(to).map_err(|e| format!("cannot switch back to {to}: {e}"))?;
        }
        None => remove_current_link(releases),
    }
    if let Err(e) = releases.set_status(&rb.from, rb.then) {
        tracing::warn!("cannot mark release {} {:?}: {e}", rb.from, rb.then);
    }
    let reason = if notes.is_empty() { rb.reason.clone() } else { format!("{}; {}", rb.reason, notes.join("; ")) };

    // c. The outcome is on disk before mlcd restarts: the mlcd that comes up reads it.
    write_last_activation(
        home,
        &LastActivation {
            id: rb.from.to_string(),
            outcome: ActivationOutcome::RolledBack,
            reason: reason.clone(),
            ms: now_ms(),
            to: rb.to.as_ref().map(ToString::to_string),
        },
    );
    // The activation is over (undone); nobody needs to take it over any more.
    clear_intent(home);

    // d. mlcd (restart also ends a pause) and the UI.
    if managed {
        match shared.with_daemons(|r| r.restart("mlcd")) {
            Some(Ok(())) => {
                if let Some(p) = paused.as_mut() {
                    p.armed = false;
                }
            }
            // mlcd cannot be restarted by sub-zero: at least let an old one that was quiesced work again.
            Some(Err(e)) => {
                tracing::error!("cannot restart mlcd after the rollback: {e:#}");
                resume_if(true, &mlcd_socket(home), &t);
            }
            None => resume_if(true, &mlcd_socket(home), &t),
        }
    } else {
        resume_if(true, &mlcd_socket(home), &t);
    }
    drop(paused);
    let facts = rb.to.as_ref().and_then(|to| read_manifest(releases, to).ok().map(|m| facts_of(releases, to, &m)));
    if let Err(e) = shared.apply_release_to_ui(facts, false) {
        tracing::warn!("UI after the rollback: {e:#}");
    }

    // e. Tell everybody.
    shared.release.bump();
    emit_changed(shared, releases, rb.to.iter().chain(std::iter::once(&rb.from)));
    let to_name = rb.to.as_ref().map_or_else(|| "dev".to_string(), ToString::to_string);
    let _ = shared.events.send(SzEvent::ReleaseRolledBack { from: rb.from.to_string(), to: to_name, reason: reason.clone() });
    Ok(reason)
}

fn rollback_on_request(shared: &Arc<Shared>) -> Result<SzResponse, RpcError> {
    let tuning = shared.release.tuning();
    let home = shared.cfg.data_dir.clone();
    let releases = Releases::new(&home);
    let lock = lock_with_grace(&releases)?;

    let Some(from) = releases.current() else {
        return Err(conflict("no release is active (sub-zero runs the binaries next to itself), so there is nothing to roll back"));
    };
    let Some(to) = releases.previous() else {
        return Err(conflict("there is no previous release to go back to"));
    };
    if from == to {
        return Err(conflict("the previous release is the current one; there is nothing to go back to"));
    }
    let to_info = releases.get(&to).map_err(|e| conflict(format!("the previous release {to} cannot be read: {e}")))?;
    if to_info.status == ReleaseStatus::Bad {
        return Err(conflict(format!(
            "the previous release {to} is marked bad (it failed an earlier activation), so sub-zero will not go back to it. Install another release instead"
        )));
    }
    releases
        .reverify(&to)
        .map_err(|e| conflict(format!("the previous release {to} no longer matches its manifest ({e}); it was not activated. Delete it and install it again")))?;
    let from_info = releases.get(&from).map_err(|e| conflict(format!("the current release {from} cannot be read: {e}")))?;
    let to_manifest = read_manifest(&releases, &to).map_err(|e| conflict(format!("release {to}: {e}")))?;

    // A snapshot is only ever restored while the release being left is still in its probation **and this
    // process is the one running that probation**: after that the database holds newer data than any backup. A
    // release that stayed `Active` without an owner (an older sub-zero, a lost intent) is not "in probation" any
    // more, however old its migration marker is.
    let in_probation = from_info.status == ReleaseStatus::Active && shared.release.is_running(from.as_str());
    let restore_since = in_probation.then_some(from_info.activated_ms).flatten();
    let plan = restore_since.and_then(|since| plan_restore(&home, since).ok().flatten());

    // Can the previous release open the database it will find? The database's own schema counts, not what a
    // manifest promises: a release that never ran has migrated nothing.
    let cancel = || shared.is_shutting();
    let socket = mlcd_socket(&home);
    let running_schema = mlcd_hello(&socket, &tuning, &cancel).ok().and_then(|h| h.build).map_or(0, |b| b.store_schema);
    let db_schema = match &plan {
        Some(p) => p.from_schema,
        None => running_schema.max(database_schema(&home)),
    };
    let to_schema = release_schema(&releases, &to, &to_manifest);
    if to_schema != 0 && db_schema != 0 && to_schema < db_schema {
        return Err(conflict(format!(
            "cannot go back to release {to}: the database is at schema {db_schema} and that release only understands schema {to_schema}, and no database backup from this activation can be restored (a backup is never restored over data written after the probation). Install a release with schema {db_schema} or newer instead"
        )));
    }
    // A release that does not say which schema it understands (a local build of an older tool) cannot be shown
    // to open a database that the release being left migrated: going back could leave no mlcd that runs.
    if to_schema == 0
        && plan.is_none()
        && let Some(m) = read_json_bounded::<LastMigration>(&home.join("backups").join("last-migration.json"))
        && m.to > m.from
        && from_info.activated_ms.is_some_and(|at| m.ms >= at)
    {
        return Err(conflict(format!(
            "cannot go back to release {to}: it does not say which database schema it understands, and the release being left migrated the database (schema {} to {}) after it was activated. A backup is never restored over data written after the probation. Install a signed release instead",
            m.from, m.to
        )));
    }

    let quiesced = quiesce(&socket, &tuning, tuning.rollback_drain_ms.min(MAX_DRAIN_MS), &cancel);
    if shared.is_shutting() {
        return Err(RpcError::new(ErrorCode::Unavailable, "sub-zero is shutting down"));
    }
    // Ends the probation thread of the activation being undone.
    shared.release.bump();
    // The user's choice does not condemn the release: one that stood its probation stays `Good`; one that was
    // still being tried goes back to `Staged` (it never proved itself, and it never failed either).
    let then = if from_info.status == ReleaseStatus::Good { ReleaseStatus::Good } else { ReleaseStatus::Staged };
    let args = Rollback { from: from.clone(), to: Some(to.clone()), restore_since, then, reason: format!("rolled back to {to} on request") };
    match rollback_flow(shared, &releases, args) {
        Ok(_) => {}
        Err(e) => {
            resume_if(quiesced, &socket, &tuning);
            return Err(RpcError::internal(e));
        }
    }
    drop(lock);
    let mut info = releases.get(&to).map_err(RpcError::internal)?;
    shared.decorate(&releases, &mut info);
    Ok(SzResponse::Release(info))
}

/// The database schema as the file says it: `user_version` in the SQLite header (offset 60), read without
/// opening the database (so nothing is written, no WAL is touched). `0`: unknown (no file, not a SQLite
/// database, unreadable). A running mlcd may hold a newer value in its WAL; callers take the maximum with
/// what mlcd reports.
fn database_schema(home: &Path) -> u32 {
    let Ok(mut f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(home.join(DB_FILE)) else { return 0 };
    let mut header = [0u8; 100];
    if f.read_exact(&mut header).is_err() || !header.starts_with(b"SQLite format 3\0") {
        return 0;
    }
    let be16 = |at: usize| header.get(at..at + 2).and_then(|b| <[u8; 2]>::try_from(b).ok()).map(u16::from_be_bytes);
    // A real header has a page size that is a power of two (1 stands for 65536); anything else is not one.
    let page = u32::from(be16(16).unwrap_or(0));
    if !(page == 1 || ((512..=32768).contains(&page) && page.is_power_of_two())) {
        return 0;
    }
    header.get(60..64).and_then(|b| <[u8; 4]>::try_from(b).ok()).map_or(0, u32::from_be_bytes)
}

/// The schema `id` understands: its manifest says (`0` = unknown for a local build), else the identity
/// embedded in its `mlcd` (read from the file, never by running it).
fn release_schema(releases: &Releases, id: &ReleaseId, manifest: &Manifest) -> u32 {
    if manifest.store_schema != 0 {
        return manifest.store_schema;
    }
    mlc_protocol::build::read_embedded(&releases.bin_dir(id).join("mlcd")).map_or(0, |b| b.store_schema)
}

fn remove_current_link(releases: &Releases) {
    let link = releases.root().join("current");
    if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_file(&link);
    }
}

/// Take `releases/.lock`, retrying for `wait`. After that, proceed without it (and say so): leaving the machine
/// on a failing release is worse than racing another writer of a symlink and a small file.
fn lock_or_proceed(releases: &Releases, wait: Duration) -> Option<ReleaseLock> {
    let end = Instant::now() + wait;
    loop {
        match releases.lock() {
            Ok(l) => return Some(l),
            Err(ReleaseError::Locked) if Instant::now() < end => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                tracing::warn!("proceeding without the releases lock: {e}");
                return None;
            }
        }
    }
}

fn emit_changed<'a>(shared: &Shared, releases: &Releases, ids: impl Iterator<Item = &'a ReleaseId>) {
    for id in ids {
        if let Ok(mut info) = releases.get(id) {
            shared.decorate(releases, &mut info);
            let _ = shared.events.send(SzEvent::ReleaseChanged(info));
        }
    }
}

// ───────────────────────────────── the database ─────────────────────────────────

/// `backups/last-migration.json` (written by `mlc-store`; read here with plain std + serde).
#[derive(Clone, Debug, Deserialize)]
struct LastMigration {
    from: u32,
    to: u32,
    backup: String,
    ms: u64,
}

/// A database restore that is warranted and possible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestorePlan {
    pub from_schema: u32,
    pub to_schema: u32,
    /// The snapshot, canonical, a regular file inside `$MLC_HOME/backups`.
    pub backup: PathBuf,
    /// When the migration finished (names the kept file).
    pub marker_ms: Millis,
}

/// Should the database be restored for an activation that started at `since_ms`? `Ok(None)`: no (no marker, a
/// migration before this activation, or none that raised the schema). `Err`: yes, but the backup is unusable
/// (the reason is for the person reading the rollback reason).
pub(crate) fn plan_restore(home: &Path, since_ms: Millis) -> Result<Option<RestorePlan>, String> {
    let marker = home.join("backups").join("last-migration.json");
    let Some(m) = read_json_bounded::<LastMigration>(&marker) else { return Ok(None) };
    if m.ms < since_ms || m.to <= m.from {
        return Ok(None);
    }
    let backups = fs::canonicalize(home.join("backups")).map_err(|e| format!("the backups directory is unreadable ({e})"))?;
    let backup = fs::canonicalize(&m.backup).map_err(|e| format!("the backup {} is missing ({e})", m.backup))?;
    if backup.parent() != Some(backups.as_path()) {
        return Err(format!("{} is not inside {}", backup.display(), backups.display()));
    }
    let md = fs::symlink_metadata(&backup).map_err(|e| format!("cannot stat the backup ({e})"))?;
    if !md.is_file() || md.len() == 0 {
        return Err(format!("{} is not a usable backup file", backup.display()));
    }
    Ok(Some(RestorePlan { from_schema: m.from, to_schema: m.to, backup, marker_ms: m.ms }))
}

fn read_json_bounded<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > MAX_JSON_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    f.take(MAX_JSON_BYTES + 1).read_to_end(&mut buf).ok()?;
    if u64::try_from(buf.len()).map_or(true, |n| n > MAX_JSON_BYTES) {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

/// Make sure no mlcd holds the database. Managed: pause it and wait until it is gone. Unmanaged: only when
/// nothing answers on its socket.
fn stop_mlcd_for_restore(shared: &Arc<Shared>, managed: bool, t: &ReleaseTuning, paused: &mut Option<PauseGuard>) -> bool {
    if managed {
        let _ = shared.with_daemons(|r| r.pause("mlcd"));
        *paused = Some(PauseGuard { shared: shared.clone(), armed: true });
        let end = Instant::now() + t.stop_timeout;
        loop {
            if shared.with_daemons(|r| r.is_down("mlcd")).unwrap_or(true) {
                return true;
            }
            if Instant::now() >= end || shared.is_shutting() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let cancel = || shared.is_shutting();
    matches!(mlcd_hello(&mlcd_socket(&shared.cfg.data_dir), t, &cancel), Err(MlcdError::Unreachable(_)))
}

/// Replace `malachite.db` by the backup. Order matters: the restored copy is complete on disk before anything
/// moves; the migrated database and its WAL are kept aside **before** the final `rename(2)` (a stale WAL
/// beside the restored file would be applied to it); the rename is the only moment the database changes.
/// Returns the file the migrated database was kept as.
fn restore_database(home: &Path, plan: &RestorePlan) -> Result<Option<PathBuf>, String> {
    let db = home.join(DB_FILE);
    let tmp = home.join(format!("{DB_FILE}.restore-{}.tmp", plan.marker_ms));
    let _ = fs::remove_file(&tmp);
    let fail = |what: &str, e: io::Error| {
        let _ = fs::remove_file(&tmp);
        format!("{what}: {e}")
    };
    fs::copy(&plan.backup, &tmp).map_err(|e| fail("copying the backup", e))?;
    fs::OpenOptions::new().write(true).open(&tmp).and_then(|f| f.sync_all()).map_err(|e| fail("flushing the copy", e))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| fail("setting permissions", e))?;

    let mut kept = None;
    if fs::symlink_metadata(&db).is_ok() {
        let target = (0..100u32)
            .map(|n| if n == 0 { format!("{DB_FILE}.migrated-{}", plan.marker_ms) } else { format!("{DB_FILE}.migrated-{}-{n}", plan.marker_ms) })
            .map(|name| home.join(name))
            .find(|p| fs::symlink_metadata(p).is_err())
            .ok_or_else(|| fail("choosing a name for the migrated database", io::Error::other("too many kept copies")))?;
        // A hard link keeps the migrated bytes without a second copy; the final rename then only drops a name.
        if fs::hard_link(&db, &target).is_err() {
            fs::copy(&db, &target).map_err(|e| fail("keeping the migrated database", e))?;
        }
        for suffix in ["-wal", "-shm"] {
            let src = home.join(format!("{DB_FILE}{suffix}"));
            if fs::symlink_metadata(&src).is_ok() {
                let mut name = target.as_os_str().to_owned();
                name.push(suffix);
                fs::rename(&src, PathBuf::from(name)).map_err(|e| fail("moving the write-ahead log aside", e))?;
            }
        }
        kept = Some(target);
    } else {
        for suffix in ["-wal", "-shm"] {
            let _ = fs::remove_file(home.join(format!("{DB_FILE}{suffix}")));
        }
    }
    fs::rename(&tmp, &db).map_err(|e| fail("putting the restored database in place", e))?;
    if let Ok(d) = fs::File::open(home) {
        let _ = d.sync_all();
    }
    Ok(kept)
}

// ───────────────────────────────── last-activation.json ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationOutcome {
    Applied,
    RolledBack,
}

/// `releases/last-activation.json`: how the last activation ended, for the mlcd that comes up afterwards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastActivation {
    /// The release that was activated (`applied`) or left (`rolled_back`).
    pub id: String,
    pub outcome: ActivationOutcome,
    pub reason: String,
    pub ms: Millis,
    /// `rolled_back`: where it went back to (`None`: dev mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

pub fn last_activation_path(home: &Path) -> PathBuf { mlc_release::layout::releases_root(home).join(LAST_ACTIVATION_FILE) }

/// Read `releases/last-activation.json` (`None` when missing or unreadable).
pub fn read_last_activation(home: &Path) -> Option<LastActivation> { read_json_bounded(&last_activation_path(home)) }

fn write_last_activation(home: &Path, a: &LastActivation) {
    let path = last_activation_path(home);
    if let Err(e) = write_json_atomic(&path, LAST_ACTIVATION_FILE, a) {
        tracing::warn!("cannot write {}: {e}", path.display());
    }
}

/// Write `value` as pretty JSON to `path`: temporary file beside it, fsync, `rename(2)`.
fn write_json_atomic<T: Serialize>(path: &Path, name: &str, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    fs::write(&tmp, &bytes)?;
    fs::File::open(&tmp).and_then(|f| f.sync_all())?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    if let Some(dir) = path.parent().and_then(|d| fs::File::open(d).ok()) {
        let _ = dir.sync_all();
    }
    Ok(())
}

// ───────────────────────────────── taking over an activation ─────────────────────────────────

/// At sub-zero's start: finish what an earlier sub-zero left unfinished (module docs, "An activation always has
/// an owner"). Quick when there is nothing to do; the work itself runs on its own thread.
pub(crate) fn reconcile(shared: &Arc<Shared>) {
    let home = shared.cfg.data_dir.clone();
    if read_intent(&home).is_none() {
        return;
    }
    let shared = shared.clone();
    let spawned = std::thread::Builder::new().name("subzero-reconcile".into()).spawn(move || take_over(&shared));
    if let Err(e) = spawned {
        tracing::error!("cannot start the thread that takes over an unfinished activation: {e}");
    }
}

fn take_over(shared: &Arc<Shared>) {
    let home = shared.cfg.data_dir.clone();
    let t = shared.release.tuning();
    let releases = Releases::new(&home);
    let Some(intent) = read_intent(&home) else { return };
    let lock = lock_or_proceed(&releases, t.lock_wait);
    let Ok(to) = ReleaseId::parse(&intent.id) else {
        tracing::warn!("ignoring an unreadable activation record ({:?})", intent.id);
        clear_intent(&home);
        return;
    };
    // Never switched (sub-zero stopped while mlcd drained its agents, or the switch failed): nothing is
    // unverified. A mlcd that is still quiesced is let go.
    if releases.current().as_ref() != Some(&to) {
        tracing::info!("the activation of {to} that an earlier sub-zero started never switched; dropping it");
        resume_if(true, &mlcd_socket(&home), &t);
        clear_intent(&home);
        return;
    }
    let info = match releases.get(&to) {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!("cannot take over the activation of {to}: {e}");
            return;
        }
    };
    match info.status {
        ReleaseStatus::Good | ReleaseStatus::Bad => {
            clear_intent(&home);
            return;
        }
        ReleaseStatus::Staged => {
            // The switch was made, the status not: this is the same activation.
            if let Err(e) = releases.set_status(&to, ReleaseStatus::Active) {
                tracing::warn!("cannot mark release {to} active: {e}");
                return;
            }
        }
        ReleaseStatus::Active => {}
    }
    let manifest = match read_manifest(&releases, &to) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("cannot take over the activation of {to}: {e}");
            return;
        }
    };
    let from = intent.from.as_deref().and_then(|f| ReleaseId::parse(f).ok()).filter(|f| releases.get(f).is_ok()).or_else(|| releases.previous());
    let slot = shared.release.begin(to.as_str(), |_| false);
    if slot.is_err() {
        return;
    }
    tracing::warn!("sub-zero restarted during the activation of {to}; verifying it again");
    let epoch = shared.release.bump();
    let facts = facts_of(&releases, &to, &manifest);
    let job = Job {
        shared: shared.clone(),
        releases,
        to: to.clone(),
        manifest,
        signed: info.signed,
        facts,
        from,
        since_ms: intent.since_ms,
        epoch,
        drain_ms: 0,
        quiesced: false,
        managed: mlcd_managed(shared),
        resumed: true,
        reply: None,
        lock,
        _guard: RunGuard(shared.clone(), to.to_string()),
    };
    spawn_job(job);
}

// ───────────────────────────────── manifests and facts ─────────────────────────────────

/// `releases/<id>/release.json`, parsed and validated (opened without following symlinks, size-bounded).
fn read_manifest(releases: &Releases, id: &ReleaseId) -> Result<Manifest, String> {
    let path = releases.dir(id).join("release.json");
    let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path).map_err(|e| format!("cannot open its manifest: {e}"))?;
    let md = f.metadata().map_err(|e| format!("cannot stat its manifest: {e}"))?;
    let limit = manifest::MAX_MANIFEST_BYTES as u64;
    if !md.is_file() || md.len() > limit {
        return Err("its manifest is not a regular file of a sane size".into());
    }
    let mut bytes = Vec::new();
    f.take(limit + 1).read_to_end(&mut bytes).map_err(|e| format!("cannot read its manifest: {e}"))?;
    Manifest::parse(&bytes).map_err(|e| format!("its manifest is not valid: {e}"))
}

fn facts_of(releases: &Releases, id: &ReleaseId, m: &Manifest) -> ReleaseFacts {
    ReleaseFacts { id: id.to_string(), version: m.version.clone(), api: m.api, min_peer_api: m.min_peer_api, bin_dir: releases.bin_dir(id) }
}

/// The active release as the UI policy needs it; `None` in dev mode or when its manifest cannot be read.
pub(crate) fn current_facts(home: &Path) -> Option<ReleaseFacts> {
    let releases = Releases::new(home);
    let id = releases.current()?;
    let m = read_manifest(&releases, &id).inspect_err(|e| tracing::warn!("active release {id}: {e}")).ok()?;
    Some(facts_of(&releases, &id, &m))
}

/// The binary the LaunchAgent should run for a `subzero install` that was started from `exe` (canonical).
///
/// Installed mode (`releases/current` is valid): when `exe` lives inside a release directory
/// (`releases/<id>/bin/…`), the agent must point at `releases/current/bin/subzero`, the stable name, never at
/// a versioned directory that `prune` may delete later. Any other `exe` (a dev build run by hand) and dev mode
/// keep today's behaviour: `exe` itself.
pub fn launch_agent_binary(home: &Path, exe: &Path) -> PathBuf {
    let releases = Releases::new(home);
    if releases.current().is_none() {
        return exe.to_path_buf();
    }
    let root = fs::canonicalize(releases.root()).unwrap_or_else(|_| releases.root().to_path_buf());
    let inside = exe.strip_prefix(&root).ok().and_then(|rest| rest.components().nth(1)).is_some_and(|c| c.as_os_str() == "bin");
    let stable = releases.root().join("current").join("bin").join("subzero");
    if inside && fs::metadata(&stable).is_ok() { stable } else { exe.to_path_buf() }
}

// ───────────────────────────────── talking to mlcd ─────────────────────────────────

fn mlcd_socket(home: &Path) -> PathBuf { home.join("mlcd.sock") }

#[derive(Debug)]
enum MlcdError {
    /// Could not connect: mlcd is not running (or not listening here).
    Unreachable(String),
    Timeout,
    Closed,
    /// mlcd answered with an error (an old mlcd does not know the request).
    Refused(RpcError),
    Protocol(String),
    /// Sub-zero is shutting down.
    Shutdown,
}

impl std::fmt::Display for MlcdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MlcdError::Unreachable(e) => write!(f, "not reachable: {e}"),
            MlcdError::Timeout => f.write_str("no answer in time"),
            MlcdError::Closed => f.write_str("the connection closed"),
            MlcdError::Refused(e) => write!(f, "refused: {e}"),
            MlcdError::Protocol(e) => write!(f, "protocol error: {e}"),
            MlcdError::Shutdown => f.write_str("sub-zero is shutting down"),
        }
    }
}

/// One blocking connection to mlcd's socket. Waits are sliced with `poll(2)` so that shutdown ends them, and a
/// frame is only read once its first bytes are there.
struct MlcdConn {
    stream: UnixStream,
    next_id: u64,
}

impl MlcdConn {
    fn connect(socket: &Path, io_timeout: Duration) -> Result<Self, MlcdError> {
        let stream = UnixStream::connect(socket).map_err(|e| MlcdError::Unreachable(e.to_string()))?;
        let io = Some(io_timeout.max(Duration::from_millis(1)));
        stream.set_write_timeout(io).map_err(|e| MlcdError::Protocol(e.to_string()))?;
        // Backstop for a frame that starts and never ends; the real wait is the `poll` below.
        stream.set_read_timeout(io).map_err(|e| MlcdError::Protocol(e.to_string()))?;
        Ok(Self { stream, next_id: 1 })
    }

    fn readable(&self, slice: Duration) -> io::Result<bool> {
        let mut pfd = libc::pollfd { fd: self.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = i32::try_from(slice.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one valid pollfd for an open descriptor owned by `self.stream`.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
        }
        Ok(rc > 0)
    }

    fn call(&mut self, request: Request, wait: Duration, cancel: &dyn Fn() -> bool) -> Result<Response, MlcdError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        wire::write_frame_blocking(&mut self.stream, &ClientFrame { id, request }).map_err(|e| MlcdError::Protocol(e.to_string()))?;
        let deadline = Instant::now() + wait;
        loop {
            if cancel() {
                return Err(MlcdError::Shutdown);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(MlcdError::Timeout);
            }
            if !self.readable(left.min(SLICE)).map_err(|e| MlcdError::Protocol(e.to_string()))? {
                continue;
            }
            match wire::read_frame_blocking::<_, ServerFrame>(&mut self.stream) {
                Ok(Some(ServerFrame::Response { id: rid, result })) if rid == id => return result.map_err(MlcdError::Refused),
                Ok(Some(_)) => {}
                Ok(None) => return Err(MlcdError::Closed),
                Err(e) => return Err(MlcdError::Protocol(e.to_string())),
            }
        }
    }
}

struct Hello {
    build: Option<BuildInfo>,
}

fn mlcd_hello(socket: &Path, t: &ReleaseTuning, cancel: &dyn Fn() -> bool) -> Result<Hello, MlcdError> {
    let mut c = MlcdConn::connect(socket, t.mlcd_io_timeout)?;
    let hello = Request::Hello { protocol_version: mlc_protocol::PROTOCOL_VERSION, client: "subzero".into(), build: Some(mlc_protocol::build::current("subzero")) };
    match c.call(hello, t.mlcd_io_timeout, cancel)? {
        Response::Hello { build, .. } => Ok(Hello { build }),
        other => Err(MlcdError::Protocol(format!("unexpected answer to Hello: {other:?}"))),
    }
}

/// Ask mlcd to stop taking new work and wait (up to `drain_ms`) for the running turns. `true` when it answered.
/// Unreachable, too old or refusing: `false`, and the activation goes on (§7 step 2).
fn quiesce(socket: &Path, t: &ReleaseTuning, drain_ms: u64, cancel: &dyn Fn() -> bool) -> bool {
    let wait = Duration::from_millis(drain_ms).saturating_add(t.quiesce_margin);
    let result = MlcdConn::connect(socket, t.mlcd_io_timeout).and_then(|mut c| c.call(Request::Quiesce { deadline_ms: drain_ms }, wait, cancel));
    match result {
        Ok(Response::Quiesced { busy_agents, waited_ms }) => {
            tracing::info!(busy_agents, waited_ms, "mlcd is quiesced");
            true
        }
        Ok(other) => {
            tracing::warn!("mlcd answered Quiesce with {other:?}; continuing");
            false
        }
        Err(e) => {
            tracing::info!("mlcd was not quiesced ({e}); continuing");
            false
        }
    }
}

/// Undo a `Quiesce` (best effort).
fn resume_if(quiesced: bool, socket: &Path, t: &ReleaseTuning) {
    if !quiesced {
        return;
    }
    let result = MlcdConn::connect(socket, t.mlcd_io_timeout).and_then(|mut c| c.call(Request::Resume, t.mlcd_io_timeout, &|| false));
    if let Err(e) = result {
        tracing::warn!("could not resume mlcd: {e}");
    }
}

struct MlcdState {
    running: Option<ProcKey>,
    gave_up: bool,
    last_exit: Option<ProcState>,
}

/// What the daemon runner knows about mlcd; `None` without a runner or a script.
fn mlcd_state(shared: &Shared) -> Option<MlcdState> {
    shared
        .with_daemons(|r| {
            let info = r.info().into_iter().find(|d| d.name == "mlcd")?;
            Some(MlcdState { running: info.running, gave_up: r.gave_up("mlcd"), last_exit: info.last_exit })
        })
        .flatten()
}

/// mlcd runs under sub-zero: the daemon exists and is enabled.
fn mlcd_managed(shared: &Shared) -> bool { shared.with_daemons(|r| r.set().is_enabled("mlcd")).unwrap_or(false) }

// ───────────────────────────────── unit tests ─────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str, commit: &str, api: u32) -> Manifest {
        let art = |n: &str| manifest::Artifact {
            name: n.into(),
            kind: manifest::ArtifactKind::Binary,
            path: format!("bin/{n}"),
            size: 1,
            sha256: "0".repeat(64),
            mode: 0o755,
            url: None,
        };
        Manifest {
            format: 1,
            product: "malachite".into(),
            channel: "stable".into(),
            platform: "macos-aarch64".into(),
            version: version.into(),
            commit: commit.into(),
            published_ms: 0,
            expires_ms: 1,
            api,
            min_peer_api: 1,
            store_schema: 0,
            min_updater: None,
            notes: String::new(),
            artifacts: manifest::BINARIES.iter().map(|n| art(n)).collect(),
        }
    }

    fn build(component: &str, version: &str, commit: &str, api: u32) -> BuildInfo {
        BuildInfo { product: "malachite".into(), component: component.into(), version: version.into(), commit: commit.into(), api, ..Default::default() }
    }

    #[test]
    fn a_signed_release_needs_version_and_commit() {
        let m = manifest("1.2.3", "abcdef012345", 1);
        assert_eq!(health_mismatch(&m, true, Some(&build("mlcd", "1.2.3", "abcdef012345", 1))), None);
        assert!(health_mismatch(&m, true, Some(&build("mlcd", "1.2.3", "dev", 1))).unwrap().contains("commit"));
        assert!(health_mismatch(&m, true, Some(&build("mlcd", "1.2.2", "abcdef012345", 1))).unwrap().contains("version"));
        assert!(health_mismatch(&m, true, Some(&build("mlc", "1.2.3", "abcdef012345", 1))).unwrap().contains("not mlcd"));
        assert!(health_mismatch(&m, true, None).unwrap().contains("predates"));
    }

    #[test]
    fn a_local_release_compares_version_and_api_only() {
        // The daemon of a dev build says `dev`; the manifest carries the embedded commit or the digest.
        let m = manifest("0.1.0", "0123456789ab", 2);
        assert_eq!(health_mismatch(&m, false, Some(&build("mlcd", "0.1.0", "dev", 2))), None);
        assert!(health_mismatch(&m, false, Some(&build("mlcd", "0.1.0", "dev", 1))).unwrap().contains("api"));
        assert!(health_mismatch(&m, false, Some(&build("mlcd", "0.2.0", "dev", 2))).unwrap().contains("version"));
    }

    #[test]
    fn commits_match_abbreviations_but_not_strangers() {
        assert!(commits_match("abcdef012345", "abcdef012345"));
        assert!(commits_match("abcdef012345", "abcdef0123456789abcdef0123456789abcdef01"));
        assert!(commits_match("abcdef0123456789abcdef0123456789abcdef01", "abcdef012345"));
        assert!(!commits_match("abcdef012345", "abcdef012346"));
        assert!(!commits_match("dev", "abcdef012345"));
        assert!(!commits_match("", ""));
        assert!(!commits_match("abc", "abcdef012345"), "too short to be an abbreviation");
    }

    #[test]
    fn crash_classification() {
        assert!(!is_crash(&ProcState::Exited { code: Some(0), signal: None }));
        assert!(!is_crash(&ProcState::Exited { code: None, signal: Some(libc::SIGTERM) }));
        assert!(is_crash(&ProcState::Exited { code: None, signal: Some(libc::SIGKILL) }));
        assert!(is_crash(&ProcState::Exited { code: None, signal: Some(libc::SIGSEGV) }));
        assert!(is_crash(&ProcState::Exited { code: Some(1), signal: None }));
        assert!(!is_crash(&ProcState::Running));
    }

    fn write_marker(home: &Path, json: &str) {
        fs::create_dir_all(home.join("backups")).unwrap();
        fs::write(home.join("backups/last-migration.json"), json).unwrap();
    }

    fn snapshot(home: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        fs::create_dir_all(home.join("backups")).unwrap();
        let p = home.join("backups").join(name);
        fs::write(&p, bytes).unwrap();
        fs::canonicalize(p).unwrap()
    }

    fn marker(from: u32, to: u32, backup: &Path, ms: u64) -> String {
        serde_json::json!({"from": from, "to": to, "backup": backup, "ms": ms}).to_string()
    }

    #[test]
    fn restore_is_planned_only_for_a_migration_of_this_activation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        // No marker: nothing to restore.
        assert_eq!(plan_restore(&home, 0), Ok(None));
        let b = snapshot(&home, "malachite-v3-1000.db", b"old");
        write_marker(&home, &marker(3, 4, &b, 5_000));
        // Before this activation started: no.
        assert_eq!(plan_restore(&home, 5_001), Ok(None));
        // At the very start (>=): yes.
        let plan = plan_restore(&home, 5_000).unwrap().unwrap();
        assert_eq!((plan.from_schema, plan.to_schema, plan.marker_ms), (3, 4, 5_000));
        assert_eq!(plan.backup, b);
        assert!(plan_restore(&home, 1).unwrap().is_some());
        // `to` must be higher than `from`.
        write_marker(&home, &marker(4, 4, &b, 5_000));
        assert_eq!(plan_restore(&home, 0), Ok(None));
        write_marker(&home, &marker(5, 4, &b, 5_000));
        assert_eq!(plan_restore(&home, 0), Ok(None));
    }

    #[test]
    fn a_broken_marker_or_backup_never_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let b = snapshot(&home, "malachite-v3-1000.db", b"old");
        // Garbage, wrong types, a huge file: no marker as far as we are concerned.
        for bad in ["", "not json", "{}", "[1,2]", r#"{"from":"3","to":4,"backup":"x","ms":1}"#, r#"{"from":3,"to":4,"backup":"x","ms":-1}"#] {
            write_marker(&home, bad);
            assert_eq!(plan_restore(&home, 0), Ok(None), "{bad:?}");
        }
        fs::write(home.join("backups/last-migration.json"), vec![b' '; (MAX_JSON_BYTES + 1) as usize]).unwrap();
        assert_eq!(plan_restore(&home, 0), Ok(None));
        // A marker that applies but whose backup is gone, empty, a directory, or outside backups/: refused with a reason.
        write_marker(&home, &marker(3, 4, &home.join("backups/missing.db"), 9));
        assert!(plan_restore(&home, 0).unwrap_err().contains("missing"));
        let empty = snapshot(&home, "empty.db", b"");
        write_marker(&home, &marker(3, 4, &empty, 9));
        assert!(plan_restore(&home, 0).unwrap_err().contains("not a usable backup"));
        let outside = home.join("elsewhere.db");
        fs::write(&outside, b"x").unwrap();
        write_marker(&home, &marker(3, 4, &outside, 9));
        assert!(plan_restore(&home, 0).unwrap_err().contains("not inside"));
        // `..` out of backups/ resolves to the outside file and is refused the same way.
        write_marker(&home, &marker(3, 4, &home.join("backups/../elsewhere.db"), 9));
        assert!(plan_restore(&home, 0).unwrap_err().contains("not inside"));
        let _ = b;
    }

    #[test]
    fn restore_replaces_the_database_and_keeps_the_migrated_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let backup = snapshot(&home, "malachite-v3-1000.db", b"schema three");
        fs::write(home.join(DB_FILE), b"schema four").unwrap();
        fs::write(home.join("malachite.db-wal"), b"wal of four").unwrap();
        fs::write(home.join("malachite.db-shm"), b"shm of four").unwrap();
        let plan = RestorePlan { from_schema: 3, to_schema: 4, backup: backup.clone(), marker_ms: 4242 };
        let kept = restore_database(&home, &plan).unwrap().expect("the migrated file is kept");
        assert_eq!(kept, home.join("malachite.db.migrated-4242"));
        assert_eq!(fs::read(home.join(DB_FILE)).unwrap(), b"schema three");
        assert_eq!(fs::read(&kept).unwrap(), b"schema four");
        assert!(!home.join("malachite.db-wal").exists() && !home.join("malachite.db-shm").exists());
        assert_eq!(fs::read(home.join("malachite.db.migrated-4242-wal")).unwrap(), b"wal of four");
        assert_eq!(fs::read(home.join("malachite.db.migrated-4242-shm")).unwrap(), b"shm of four");
        assert_eq!(fs::read(&backup).unwrap(), b"schema three", "the snapshot itself stays");
        assert!(!home.join("malachite.db.restore-4242.tmp").exists());

        // Restoring twice for the same marker never overwrites the kept file.
        fs::write(home.join(DB_FILE), b"schema four again").unwrap();
        let kept2 = restore_database(&home, &plan).unwrap().unwrap();
        assert_eq!(kept2, home.join("malachite.db.migrated-4242-1"));
        assert_eq!(fs::read(&kept).unwrap(), b"schema four");
        assert_eq!(fs::read(&kept2).unwrap(), b"schema four again");
    }

    #[test]
    fn restore_without_a_database_just_places_the_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let backup = snapshot(&home, "malachite-v3-1.db", b"three");
        fs::write(home.join("malachite.db-wal"), b"orphan wal").unwrap();
        let plan = RestorePlan { from_schema: 3, to_schema: 4, backup, marker_ms: 1 };
        assert_eq!(restore_database(&home, &plan).unwrap(), None);
        assert_eq!(fs::read(home.join(DB_FILE)).unwrap(), b"three");
        assert!(!home.join("malachite.db-wal").exists(), "an orphan WAL must never meet the restored file");
    }

    #[test]
    fn last_activation_round_trips_and_is_replaced_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join("releases")).unwrap();
        assert_eq!(read_last_activation(home), None);
        let a = LastActivation { id: "1.0.0+aaaaaaaaaaaa".into(), outcome: ActivationOutcome::Applied, reason: "ok".into(), ms: 7, to: None };
        write_last_activation(home, &a);
        assert_eq!(read_last_activation(home), Some(a.clone()));
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(last_activation_path(home)).unwrap()).unwrap();
        assert_eq!(raw["outcome"], "applied");
        assert!(raw.get("to").is_none(), "absent, not null");
        let b = LastActivation { id: "2.0.0+bbbbbbbbbbbb".into(), outcome: ActivationOutcome::RolledBack, reason: "mlcd died".into(), ms: 9, to: Some("1.0.0+aaaaaaaaaaaa".into()) };
        write_last_activation(home, &b);
        assert_eq!(read_last_activation(home), Some(b));
        let leftovers: Vec<_> = fs::read_dir(home.join("releases")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(leftovers, vec![LAST_ACTIVATION_FILE.to_string()], "no temp file is left behind");
    }

    fn sqlite_header(page: u16, user_version: u32) -> Vec<u8> {
        let mut h = vec![0u8; 4096];
        h[..16].copy_from_slice(b"SQLite format 3\0");
        h[16..18].copy_from_slice(&page.to_be_bytes());
        h[60..64].copy_from_slice(&user_version.to_be_bytes());
        h
    }

    #[test]
    fn the_database_schema_is_read_from_a_real_header_only() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert_eq!(database_schema(home), 0, "no file");
        fs::write(home.join(DB_FILE), sqlite_header(4096, 4)).unwrap();
        assert_eq!(database_schema(home), 4);
        fs::write(home.join(DB_FILE), sqlite_header(1, 7)).unwrap();
        assert_eq!(database_schema(home), 7, "page size 1 stands for 65536");
        // Not a database, a bad page size, a short file, an empty file, a directory: unknown, never a panic.
        fs::write(home.join(DB_FILE), sqlite_header(3000, 4)).unwrap();
        assert_eq!(database_schema(home), 0);
        fs::write(home.join(DB_FILE), b"SQLite format 3\0 but short").unwrap();
        assert_eq!(database_schema(home), 0);
        fs::write(home.join(DB_FILE), b"").unwrap();
        assert_eq!(database_schema(home), 0);
        fs::write(home.join(DB_FILE), vec![0xffu8; 4096]).unwrap();
        assert_eq!(database_schema(home), 0);
        fs::remove_file(home.join(DB_FILE)).unwrap();
        fs::create_dir(home.join(DB_FILE)).unwrap();
        assert_eq!(database_schema(home), 0);
    }

    #[test]
    fn the_activation_record_round_trips_and_a_garbled_one_reads_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        fs::create_dir_all(home.join("releases")).unwrap();
        assert_eq!(read_intent(home), None);
        let i = Intent { id: "2.0.0+bbbbbbbbbbbb".into(), from: Some("1.0.0+aaaaaaaaaaaa".into()), since_ms: 5 };
        write_intent(home, &i).unwrap();
        assert_eq!(read_intent(home), Some(i));
        clear_intent(home);
        assert_eq!(read_intent(home), None);
        clear_intent(home); // already gone: fine
        fs::write(intent_path(home), b"\xff\xfe not json").unwrap();
        assert_eq!(read_intent(home), None);
        let leftovers: Vec<_> = fs::read_dir(home.join("releases")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(leftovers.len(), 1, "no temporary file is left behind");
    }

    #[test]
    fn the_agent_points_at_the_stable_name_in_installed_mode_only() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dev_exe = PathBuf::from("/somewhere/target/release/subzero");
        // Dev mode: nothing changes, whatever the path.
        assert_eq!(launch_agent_binary(&home, &dev_exe), dev_exe);
        let id = "1.0.0+aaaaaaaaaaaa";
        let bin = home.join("releases").join(id).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("subzero"), b"x").unwrap();
        // A releases dir without a `current` link is still dev mode.
        assert_eq!(launch_agent_binary(&home, &bin.join("subzero")), bin.join("subzero"));
        std::os::unix::fs::symlink(id, home.join("releases/current")).unwrap();
        let stable = home.join("releases/current/bin/subzero");
        // Started from inside a release directory: the stable path, never the versioned one.
        assert_eq!(launch_agent_binary(&home, &bin.join("subzero")), stable);
        // A dev build run by hand keeps its own path.
        assert_eq!(launch_agent_binary(&home, &dev_exe), dev_exe);
        // A file merely named like the releases dir is not inside it.
        let other = home.join("releases-old/x/bin/subzero");
        assert_eq!(launch_agent_binary(&home, &other), other);
    }
}
