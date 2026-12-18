//! The supervised UI: versioned builds + hot swap + rollback.
//!
//! Layout: `ui/builds/<id>/malachite-ui` (+ `meta.json`), symlinks
//! `ui/builds/current` and `ui/builds/previous`. When no build is staged yet,
//! the UI binary shipped next to `subzero` (`malachite-ui`) is imported as the
//! first build (status Good).
//!
//! * Crash → restart (backoff). A crash within [`PROBATION`] of an apply marks
//!   the build Bad and rolls back to `previous` (`SzEvent::UiRolledBack`).
//! * `apply(id)`: previous ← current, current ← id, restart the UI.
//! * UI state lives in mlcd, so a restart loses nothing; agents never stop.
//!
//! ## Details
//! * Build ids are ULID strings (monotonic within a process, so id order is
//!   staging order). Build dirs are created as `.staging-<id>` and renamed into
//!   place, so a half-copied build is never visible.
//! * `current` / `previous` are *relative* symlinks (`current -> <id>`), swapped
//!   atomically: a temporary symlink is created and `rename(2)`d over the old one.
//! * Probation is tied to the **Candidate** status: the first run of a
//!   candidate starts a [`PROBATION`] window. Surviving it promotes the build to
//!   Good ([`UiSupervisor::tick`]); crashing inside it marks the build Bad and
//!   rolls back (unless `previous` is missing or itself Bad: then it is a plain
//!   crash restart). A Good build that crashes is simply restarted with backoff
//!   (1 s, 2 s, 4 s … 30 s), so a rollback can never loop.
//! * A clean exit (code 0) means the user quit: the UI is not restarted until
//!   the next `LaunchUi`.
//! * A build imported from the shipped binary remembers the shipped file's
//!   mtime. While `current` is such an import and the shipped binary changes
//!   (Malachite was updated or rebuilt), [`UiBuilds::current_binary`] imports
//!   the new one and makes it current. Builds staged by agents are never
//!   overridden this way.
//! * No thread per child: the child is reaped with `try_wait` from
//!   [`UiSupervisor::tick`] / [`UiSupervisor::on_exit`]. The UI runs in its own
//!   process group; [`UiSupervisor::stop`] sends SIGTERM to the group, then SIGKILL.

use anyhow::{Context, bail};
use mlc_protocol::subzero::*;
use mlc_protocol::{Millis, now_ms};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};
use std::{fs, io};

pub const PROBATION: Duration = Duration::from_secs(30);
/// Binary name inside a build dir and next to `subzero`.
pub const UI_BINARY: &str = "malachite-ui";
/// [`UiBuilds::prune`] keeps this many newest builds (plus current/previous).
pub const KEEP_BUILDS: usize = 5;
/// First crash-restart delay; doubles per consecutive crash.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// Upper bound of the crash-restart delay.
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Grace between SIGTERM and SIGKILL when [`UiSupervisor::restart`] replaces a running UI.
pub const RESTART_GRACE: Duration = Duration::from_secs(5);

const META: &str = "meta.json";
const CURRENT: &str = "current";
const PREVIOUS: &str = "previous";
const STAGING_PREFIX: &str = ".staging-";
const LINK_TMP_PREFIX: &str = ".link-";
/// Stale staging dirs / temp links older than this are removed by `prune`.
const STALE_TMP: Duration = Duration::from_secs(600);

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;

static ULID_GEN: parking_lot::Mutex<ulid::Generator> = parking_lot::const_mutex(ulid::Generator::new());

fn new_id() -> String {
    ULID_GEN.lock().generate().unwrap_or_else(|_| ulid::Ulid::new()).to_string()
}

fn valid_id(id: &str) -> bool { id.parse::<ulid::Ulid>().is_ok() }

/// `meta.json` of a build dir.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Meta {
    id: String,
    created_ms: Millis,
    status: UiBuildStatus,
    note: Option<String>,
    /// Set on builds imported from the shipped binary: that file's mtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shipped_mtime_ms: Option<Millis>,
}

/// Is `path` an executable Mach-O file (thin 64-bit or fat)?
pub fn verify_macho(path: &Path) -> anyhow::Result<()> {
    let md = fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    if !md.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if md.permissions().mode() & 0o111 == 0 {
        bail!("{} is not executable", path.display());
    }
    let mut magic = [0u8; 4];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .with_context(|| format!("cannot read the header of {}", path.display()))?;
    let le = u32::from_le_bytes(magic);
    let be = u32::from_be_bytes(magic);
    if le == MH_MAGIC_64 || be == FAT_MAGIC || be == FAT_MAGIC_64 {
        Ok(())
    } else {
        bail!("{} is not a Mach-O executable (magic {be:#010x})", path.display())
    }
}

fn mtime_ms(path: &Path) -> Option<Millis> {
    let t = fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as Millis)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub struct UiBuilds {
    pub dir: PathBuf,
}

impl UiBuilds {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into() } }

    /// Directory of build `id`.
    pub fn build_dir(&self, id: &str) -> PathBuf { self.dir.join(id) }

    /// Binary of build `id`.
    pub fn binary_path(&self, id: &str) -> PathBuf { self.build_dir(id).join(UI_BINARY) }

    fn read_meta(&self, id: &str) -> anyhow::Result<Meta> {
        if !valid_id(id) {
            bail!("invalid UI build id `{id}`");
        }
        let p = self.build_dir(id).join(META);
        let bytes = fs::read(&p).with_context(|| format!("unknown UI build `{id}`"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("corrupt {}", p.display()))
    }

    fn write_meta(dir: &Path, meta: &Meta) -> anyhow::Result<()> {
        write_atomic(&dir.join(META), &serde_json::to_vec_pretty(meta)?)
            .with_context(|| format!("cannot write {}", dir.join(META).display()))
    }

    /// Build id a link (`current` / `previous`) points at, if it resolves to a build.
    fn link(&self, name: &str) -> Option<String> {
        let target = fs::read_link(self.dir.join(name)).ok()?;
        let id = target.file_name()?.to_str()?.to_string();
        (valid_id(&id) && self.build_dir(&id).join(META).is_file()).then_some(id)
    }

    /// Atomically point link `name` at `id` (or remove it).
    fn set_link(&self, name: &str, id: Option<&str>) -> anyhow::Result<()> {
        let path = self.dir.join(name);
        match id {
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).with_context(|| format!("cannot remove {}", path.display())),
            },
            Some(id) => {
                let tmp = self.dir.join(format!("{LINK_TMP_PREFIX}{name}-{}", new_id()));
                symlink(id, &tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
                fs::rename(&tmp, &path).map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    anyhow::anyhow!("cannot swap {}: {e}", path.display())
                })
            }
        }
    }

    fn to_build(&self, m: Meta, current: Option<&str>, previous: Option<&str>) -> UiBuild {
        UiBuild {
            path: self.binary_path(&m.id),
            current: current == Some(m.id.as_str()),
            previous: previous == Some(m.id.as_str()),
            id: m.id,
            created_ms: m.created_ms,
            status: m.status,
            note: m.note,
            origin: UiOrigin::default(),
            built_against: None,
            release: None,
            behind_release: None,
        }
    }

    /// One build, with current/previous flags.
    pub fn get(&self, id: &str) -> anyhow::Result<UiBuild> {
        let m = self.read_meta(id)?;
        Ok(self.to_build(m, self.current_id().as_deref(), self.previous_id().as_deref()))
    }

    /// Id `current` points at (None if unset or dangling).
    pub fn current_id(&self) -> Option<String> { self.link(CURRENT) }

    /// Id `previous` points at (None if unset or dangling).
    pub fn previous_id(&self) -> Option<String> { self.link(PREVIOUS) }

    /// All builds, newest first.
    pub fn list(&self) -> anyhow::Result<Vec<UiBuild>> {
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot list {}", self.dir.display())),
        };
        let (cur, prev) = (self.current_id(), self.previous_id());
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            if !valid_id(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            match self.read_meta(&name) {
                Ok(m) => out.push(self.to_build(m, cur.as_deref(), prev.as_deref())),
                Err(e) => tracing::warn!("skipping UI build {name}: {e:#}"),
            }
        }
        out.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(out)
    }

    fn import(
        &self,
        binary: &Path,
        note: Option<String>,
        status: UiBuildStatus,
        shipped_mtime_ms: Option<Millis>,
    ) -> anyhow::Result<UiBuild> {
        verify_macho(binary)?;
        fs::create_dir_all(&self.dir).with_context(|| format!("cannot create {}", self.dir.display()))?;
        let id = new_id();
        let staging = self.dir.join(format!("{STAGING_PREFIX}{id}"));
        let result = (|| -> anyhow::Result<()> {
            fs::create_dir(&staging)?;
            let dst = staging.join(UI_BINARY);
            fs::copy(binary, &dst).with_context(|| format!("cannot copy {}", binary.display()))?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
            let meta = Meta { id: id.clone(), created_ms: now_ms(), status, note, shipped_mtime_ms };
            Self::write_meta(&staging, &meta)?;
            fs::rename(&staging, self.build_dir(&id))?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(&staging);
            return Err(e.context(format!("cannot stage UI build from {}", binary.display())));
        }
        self.get(&id)
    }

    /// Copy `binary` into a new build dir (status Candidate). Verifies it is an
    /// executable Mach-O file.
    pub fn stage(&self, binary: &Path, note: Option<String>) -> anyhow::Result<UiBuild> {
        self.import(binary, note, UiBuildStatus::Candidate, None)
    }

    /// previous ← current, current ← `id`. Applying the current build is a no-op.
    pub fn apply(&self, id: &str) -> anyhow::Result<UiBuild> {
        self.read_meta(id)?;
        let cur = self.current_id();
        if cur.as_deref() != Some(id) {
            if let Some(cur) = &cur {
                self.set_link(PREVIOUS, Some(cur))?;
            }
            self.set_link(CURRENT, Some(id))?;
        }
        self.get(id)
    }

    /// current ← previous; returns (from, to).
    pub fn rollback(&self) -> anyhow::Result<(String, String)> {
        let Some(to) = self.previous_id() else { bail!("no previous UI build to roll back to") };
        let from = self.current_id();
        self.set_link(CURRENT, Some(&to))?;
        // Keep the old current as `previous` so the rollback can be undone.
        self.set_link(PREVIOUS, from.as_deref())?;
        Ok((from.unwrap_or_default(), to))
    }

    pub fn mark(&self, id: &str, status: UiBuildStatus) -> anyhow::Result<UiBuild> {
        let mut m = self.read_meta(id)?;
        if m.status != status {
            m.status = status;
            Self::write_meta(&self.build_dir(id), &m)?;
        }
        self.get(id)
    }

    /// Binary to run now (current, else import the shipped one).
    pub fn current_binary(&self, shipped: Option<&Path>) -> anyhow::Result<(String, PathBuf)> {
        let shipped_mtime = shipped.and_then(mtime_ms);
        if let Some(id) = self.current_id() {
            let meta = self.read_meta(&id)?;
            let outdated_import = matches!((meta.shipped_mtime_ms, shipped_mtime), (Some(a), Some(b)) if a != b);
            if !outdated_import {
                return Ok((id.clone(), self.binary_path(&id)));
            }
        }
        let Some(shipped) = shipped else {
            bail!("no UI build is current and no shipped {UI_BINARY} was found");
        };
        let b = self.import(
            shipped,
            Some(format!("shipped: {}", shipped.display())),
            UiBuildStatus::Good,
            shipped_mtime,
        )?;
        self.apply(&b.id)?;
        tracing::info!("imported shipped UI {} as build {}", shipped.display(), b.id);
        Ok((b.id, b.path))
    }

    /// Keep the newest 5 builds plus current/previous; delete the rest.
    pub fn prune(&self) -> anyhow::Result<u32> {
        let builds = self.list()?; // newest first
        let mut removed = 0;
        for (i, b) in builds.iter().enumerate() {
            if i < KEEP_BUILDS || b.current || b.previous {
                continue;
            }
            match fs::remove_dir_all(self.build_dir(&b.id)) {
                Ok(()) => removed += 1,
                Err(e) => tracing::warn!("cannot remove UI build {}: {e}", b.id),
            }
        }
        // Leftovers of interrupted stages / link swaps.
        if let Ok(rd) = fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if !name.starts_with(STAGING_PREFIX) && !name.starts_with(LINK_TMP_PREFIX) {
                    continue;
                }
                let stale = entry
                    .path()
                    .symlink_metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= STALE_TMP);
                if stale {
                    let p = entry.path();
                    let _ = if name.starts_with(STAGING_PREFIX) { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
                }
            }
        }
        Ok(removed)
    }
}

/// The active release as the UI policy needs it (docs/specs/updates.md §10.2). Built by release activation
/// (work package J) from `releases/current`'s manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseFacts {
    /// `<version>+<commit>`.
    pub id: String,
    pub version: String,
    pub api: u32,
    pub min_peer_api: u32,
    /// `releases/<id>/bin`: the shipped UI is `<bin_dir>/malachite-ui`.
    pub bin_dir: PathBuf,
}

/// What the UI supervisor reports after a tick.
#[derive(Clone, Debug, Default)]
pub struct UiDelta {
    /// pid of a UI process just started (adopt it in the proc table).
    pub started: Option<u32>,
    pub events: Vec<SzEvent>,
}

impl UiDelta {
    fn merge(&mut self, other: UiDelta) {
        if other.started.is_some() {
            self.started = other.started;
        }
        self.events.extend(other.events);
    }
}

struct Running {
    child: Child,
    build: String,
    started_ms: Millis,
}

/// Owns the UI process. Driven by the supervisor's tick.
pub struct UiSupervisor {
    builds: UiBuilds,
    shipped: Option<PathBuf>,
    run: String,
    args: Vec<String>,
    running: Option<Running>,
    /// The user wants the UI up (launched and not quit / stopped).
    wanted: bool,
    /// Crash restart scheduled for this time.
    restart_at: Option<Millis>,
    /// Consecutive crashes (backoff exponent).
    crashes: u32,
    /// Candidate build on probation and when its first run started.
    probation: Option<(String, Millis)>,
}

fn exit_state(st: ExitStatus) -> ProcState { ProcState::Exited { code: st.code(), signal: st.signal() } }

fn is_clean(state: &ProcState) -> bool { matches!(state, ProcState::Exited { code: Some(0), signal: None }) }

fn describe(state: &ProcState) -> String {
    match state {
        ProcState::Exited { code: Some(c), .. } => format!("exit code {c}"),
        ProcState::Exited { signal: Some(s), .. } => format!("signal {s}"),
        other => format!("{other:?}"),
    }
}

/// SIGTERM the group, wait up to `grace` for the leader, then SIGKILL the group
/// (stragglers included) and reap the leader.
fn terminate(child: &mut Child, grace: Duration) {
    let pgid = child.id() as libc::pid_t;
    if pgid <= 1 {
        return;
    }
    // SAFETY: plain syscalls on our own child's process group (`process_group(0)`
    // at spawn makes pgid == pid; the pgid can't be reused while any member lives).
    unsafe { libc::killpg(pgid, libc::SIGTERM) };
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let _ = child.wait();
}

impl UiSupervisor {
    /// Tell the supervisor which release is active (`None`: dev mode) and apply the §10.2 policy: follow the
    /// shipped UI of the release, keep a compatible custom build, or fall back from an incompatible one. Does
    /// **not** restart the UI; the returned events (`UiFellBack`, `UiBuildChanged`) are for the caller to publish.
    /// **Phase-0 stub; owner: work package E (`sz-ui`).**
    pub fn set_release(&mut self, _release: Option<ReleaseFacts>) -> anyhow::Result<UiDelta> {
        Ok(UiDelta::default())
    }

    pub fn new(builds: UiBuilds, shipped: Option<PathBuf>, run: String) -> Self {
        Self {
            builds,
            shipped,
            run,
            args: Vec::new(),
            running: None,
            wanted: false,
            restart_at: None,
            crashes: 0,
            probation: None,
        }
    }

    /// Spawn the current build. Does not touch `wanted` / backoff state.
    fn spawn(&mut self) -> anyhow::Result<UiDelta> {
        let (id, bin) = self.builds.current_binary(self.shipped.as_deref())?;
        let mut cmd = Command::new(&bin);
        cmd.args(&self.args)
            .env_remove(ENV_DEADLINE)
            .env_remove(ENV_SIG)
            .env(ENV_RUN, &self.run)
            .envs(tag_env(&self.run, &ProcOwner::Ui, LifetimeKind::Daemon, None, None))
            .stdin(Stdio::null())
            .process_group(0);
        let child = cmd.spawn().with_context(|| format!("cannot start {}", bin.display()))?;
        let pid = child.id();
        let now = now_ms();
        let status = self.builds.read_meta(&id).map(|m| m.status).unwrap_or(UiBuildStatus::Good);
        if status == UiBuildStatus::Candidate {
            if self.probation.as_ref().is_none_or(|(p, _)| *p != id) {
                self.probation = Some((id.clone(), now));
            }
        } else {
            self.probation = None;
        }
        tracing::info!("UI build {id} started (pid {pid})");
        self.running = Some(Running { child, build: id, started_ms: now });
        self.restart_at = None;
        Ok(UiDelta { started: Some(pid), events: Vec::new() })
    }

    fn backoff(&self) -> Duration {
        let exp = self.crashes.saturating_sub(1).min(16);
        (BACKOFF_MIN * (1u32 << exp)).min(BACKOFF_MAX)
    }

    /// Start the UI if not running (with `args`), else ask it to come to front
    /// (re-exec with `--activate` is not needed: just report Ok).
    pub fn launch(&mut self, args: Vec<String>) -> anyhow::Result<UiDelta> {
        let mut delta = self.reap(now_ms());
        if self.running.is_some() {
            return Ok(delta);
        }
        self.args = args;
        self.wanted = true;
        self.crashes = 0;
        match self.spawn() {
            Ok(d) => delta.merge(d),
            Err(e) => {
                self.wanted = false;
                return Err(e);
            }
        }
        Ok(delta)
    }

    /// Reap our child if it has exited.
    fn reap(&mut self, now: Millis) -> UiDelta {
        let Some(r) = self.running.as_mut() else { return UiDelta::default() };
        match r.child.try_wait() {
            Ok(None) => UiDelta::default(),
            Ok(Some(st)) => {
                let pid = r.child.id();
                self.handle_exit(pid, exit_state(st), now)
            }
            Err(e) => {
                // Someone else reaped it; the supervisor's on_exit will carry the state.
                tracing::debug!("try_wait on the UI failed: {e}");
                UiDelta::default()
            }
        }
    }

    fn handle_exit(&mut self, pid: u32, state: ProcState, now: Millis) -> UiDelta {
        let Some(r) = self.running.take() else { return UiDelta::default() };
        let mut delta = UiDelta::default();
        let ran_ms = now.saturating_sub(r.started_ms);
        if is_clean(&state) {
            tracing::info!("UI (pid {pid}) quit");
            self.wanted = false;
            self.restart_at = None;
            self.crashes = 0;
            // A candidate the user closed early gets a fresh probation next launch.
            if self.probation.as_ref().is_some_and(|(id, _)| *id == r.build) {
                self.probation = None;
            }
            return delta;
        }
        if !self.wanted {
            return delta;
        }
        if ran_ms >= PROBATION.as_millis() as u64 {
            self.crashes = 0;
        }
        tracing::warn!("UI build {} (pid {pid}) crashed after {ran_ms} ms: {}", r.build, describe(&state));

        let on_probation = self
            .probation
            .as_ref()
            .is_some_and(|(id, since)| *id == r.build && now.saturating_sub(*since) < PROBATION.as_millis() as u64);
        if on_probation {
            let since = self.probation.take().map_or(0, |(_, since)| now.saturating_sub(since));
            match self.rollback_bad(&r.build, &state, since) {
                Ok(events) => {
                    delta.events.extend(events);
                    if delta.events.iter().any(|e| matches!(e, SzEvent::UiRolledBack { .. })) {
                        self.crashes = 0;
                        match self.spawn() {
                            Ok(d) => delta.merge(d),
                            Err(e) => {
                                tracing::error!("cannot start the rolled-back UI: {e:#}");
                                self.crashes = 1;
                                self.restart_at = Some(now + self.backoff().as_millis() as u64);
                            }
                        }
                        return delta;
                    }
                }
                Err(e) => tracing::error!("UI rollback failed: {e:#}"),
            }
        }
        self.crashes += 1;
        self.restart_at = Some(now + self.backoff().as_millis() as u64);
        delta
    }

    /// Mark `bad` Bad and roll back if `previous` is usable. Returns the events.
    fn rollback_bad(&mut self, bad: &str, state: &ProcState, after_ms: u64) -> anyhow::Result<Vec<SzEvent>> {
        let mut events = Vec::new();
        self.builds.mark(bad, UiBuildStatus::Bad)?;
        let prev_ok = self
            .builds
            .previous_id()
            .and_then(|p| self.builds.read_meta(&p).ok())
            .is_some_and(|m| m.status != UiBuildStatus::Bad && m.id != bad);
        let is_current = self.builds.current_id().as_deref() == Some(bad);
        if prev_ok && is_current {
            let (from, to) = self.builds.rollback()?;
            let reason = format!(
                "UI build {bad} crashed {:.1}s after apply, within the {}s probation ({})",
                after_ms as f64 / 1000.0,
                PROBATION.as_secs(),
                describe(state)
            );
            tracing::warn!("{reason}: rolled back to {to}");
            events.push(SzEvent::UiRolledBack { from, to: to.clone(), reason });
            events.push(SzEvent::UiBuildChanged(self.builds.get(bad)?));
            events.push(SzEvent::UiBuildChanged(self.builds.get(&to)?));
        } else {
            tracing::warn!("UI build {bad} crashed during probation; no usable previous build to roll back to");
            events.push(SzEvent::UiBuildChanged(self.builds.get(bad)?));
        }
        Ok(events)
    }

    /// The UI process exited.
    pub fn on_exit(&mut self, pid: u32, state: &ProcState, now: Millis) -> UiDelta {
        let Some(r) = self.running.as_mut() else { return UiDelta::default() };
        if r.child.id() != pid {
            return UiDelta::default();
        }
        // Prefer the real wait status (also reaps the zombie); fall back to the
        // reported state only when someone else already reaped the child.
        let deadline = Instant::now() + Duration::from_millis(200);
        let state = loop {
            match r.child.try_wait() {
                Ok(Some(st)) => break exit_state(st),
                Err(_) => break state.clone(),
                // Our unreaped child can't have been replaced by another pid:
                // it is still running (or about to become a zombie).
                Ok(None) if Instant::now() >= deadline || !matches!(state, ProcState::Exited { .. }) => {
                    return UiDelta::default();
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        self.handle_exit(pid, state, now)
    }

    /// Restart with the current build after `apply`/`rollback`. When the UI is
    /// not wanted (never launched / the user quit), nothing is started: the next
    /// launch uses the new current build.
    pub fn restart(&mut self) -> anyhow::Result<UiDelta> {
        if let Some(mut r) = self.running.take() {
            terminate(&mut r.child, RESTART_GRACE);
        }
        if !self.wanted {
            return Ok(UiDelta::default());
        }
        self.crashes = 0;
        self.restart_at = None;
        self.spawn()
    }

    /// Promote a candidate to Good after probation.
    pub fn tick(&mut self, now: Millis) -> UiDelta {
        let mut delta = self.reap(now);
        if let Some(r) = &self.running {
            let ran = now.saturating_sub(r.started_ms);
            if ran >= PROBATION.as_millis() as u64 {
                self.crashes = 0;
            }
            let promote = self
                .probation
                .as_ref()
                .is_some_and(|(id, since)| *id == r.build && now.saturating_sub(*since) >= PROBATION.as_millis() as u64);
            if promote {
                let id = r.build.clone();
                self.probation = None;
                match self.builds.mark(&id, UiBuildStatus::Good) {
                    Ok(b) => {
                        tracing::info!("UI build {id} passed probation");
                        delta.events.push(SzEvent::UiBuildChanged(b));
                    }
                    Err(e) => tracing::warn!("cannot promote UI build {id}: {e:#}"),
                }
            }
        } else if self.wanted && self.restart_at.is_some_and(|t| now >= t) {
            match self.spawn() {
                Ok(d) => delta.merge(d),
                Err(e) => {
                    tracing::error!("cannot restart the UI: {e:#}");
                    self.crashes += 1;
                    self.restart_at = Some(now + self.backoff().as_millis() as u64);
                }
            }
        }
        delta
    }

    pub fn builds(&self) -> &UiBuilds { &self.builds }

    pub fn pid(&self) -> Option<u32> { self.running.as_ref().map(|r| r.child.id()) }

    /// Build id of the running UI.
    pub fn running_build(&self) -> Option<&str> { self.running.as_ref().map(|r| r.build.as_str()) }

    /// When a crash restart is scheduled (epoch ms).
    pub fn restart_at(&self) -> Option<Millis> { self.restart_at }

    pub fn stop(&mut self, grace: Duration) {
        self.wanted = false;
        self.restart_at = None;
        if let Some(mut r) = self.running.take() {
            terminate(&mut r.child, grace);
        }
    }
}

impl Drop for UiSupervisor {
    fn drop(&mut self) {
        if self.running.is_some() {
            self.stop(Duration::from_secs(1));
        }
    }
}
