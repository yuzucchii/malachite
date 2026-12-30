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
//!   overridden this way (dev mode, no active release).
//!
//! ## Release policy (docs/specs/updates.md §10.2)
//! With an active release ([`UiSupervisor::set_release`]) the UI follows the release instead of file mtimes:
//! * `current` is a **shipped import**: the release's `bin/malachite-ui` becomes current when it differs.
//! * `current` is **staged** (a custom build) and compatible with the release
//!   (`built.api >= release.min_peer_api && release.api >= built.min_peer_api`): kept; `UiBuild.behind_release`
//!   tells the GUI when the release is newer than what the build is based on. A build that carries no embedded
//!   identity is compatible only while the release has not changed since it was staged, and says so in its note.
//! * `current` is staged and **incompatible** (or its binary is unreadable): the release's shipped UI becomes
//!   current, the custom build becomes `previous` with status `Stale` and `SzEvent::UiFellBack` is emitted. The
//!   custom build is kept: a person can still apply it or roll back to it, and that explicit choice is respected
//!   until the next release change (`Meta::accepted_release`).
//! * The identity of a build (`built_against`) is read from the file with `mlc_protocol::build::read_embedded`;
//!   a staged binary is never executed to learn what it is.
//!
//! Nothing here deletes a build for being stale and nothing restarts the UI: the caller does that when the
//! returned events say `current` changed.
//! * No thread per child: the child is reaped with `try_wait` from
//!   [`UiSupervisor::tick`] / [`UiSupervisor::on_exit`]. The UI runs in its own
//!   process group; [`UiSupervisor::stop`] sends SIGTERM to the group, then SIGKILL.

use anyhow::{Context, bail};
use mlc_protocol::build::{BuildInfo, read_embedded};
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
    /// Absent in builds from before the release policy: see [`Meta::origin`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<UiOrigin>,
    /// Shipped imports: the release (`<version>+<commit>`) the binary came from. `None` in dev mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release: Option<String>,
    /// Identity read from the file at import time (never by running it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    built_against: Option<BuildInfo>,
    /// Staged builds: the release that was active when the build was staged (`None`: dev mode or older).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged_under: Option<String>,
    /// A person applied (or rolled back to) this build while this release was active: the policy leaves their
    /// choice alone until the release changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_release: Option<String>,
}

impl Meta {
    /// Builds from before `origin` existed: those imported from the shipped binary remembered its mtime.
    fn origin(&self) -> UiOrigin {
        self.origin.unwrap_or(if self.shipped_mtime_ms.is_some() { UiOrigin::Shipped } else { UiOrigin::Staged })
    }
}

/// Appended to the note of a custom build whose binary carries no identity.
const UNVERIFIED_NOTE: &str = "unverified: no embedded build identity";

/// Semver precedence compare (`a < b`), tolerant: `None` when either side does not parse. Build metadata is
/// ignored. Kept here because sub-zero carries no semver dependency.
fn semver_cmp(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    fn parse(v: &str) -> Option<([u64; 3], Vec<String>)> {
        let v = v.trim();
        let v = v.split_once('+').map_or(v, |(core, _)| core);
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, p.split('.').map(str::to_string).collect()),
            None => (v, Vec::new()),
        };
        let mut nums = [0u64; 3];
        let mut parts = core.split('.');
        for slot in nums.iter_mut() {
            *slot = parts.next()?.parse().ok()?;
        }
        if parts.next().is_some() || pre.iter().any(|p| p.is_empty()) {
            return None;
        }
        Some((nums, pre))
    }
    let (an, ap) = parse(a)?;
    let (bn, bp) = parse(b)?;
    match an.cmp(&bn) {
        Ordering::Equal => {}
        o => return Some(o),
    }
    match (ap.is_empty(), bp.is_empty()) {
        (true, true) => return Some(Ordering::Equal),
        (true, false) => return Some(Ordering::Greater),
        (false, true) => return Some(Ordering::Less),
        _ => {}
    }
    for (x, y) in ap.iter().zip(&bp) {
        let o = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return Some(o);
        }
    }
    Some(ap.len().cmp(&bp.len()))
}

/// Do two files have identical bytes? (A missing or unreadable file never equals anything.)
fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else { return false };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else { return false };
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = match fa.read(&mut x) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
            return false;
        }
    }
}

/// What this system calls a program.
const PROGRAM_FORMAT: &str = if cfg!(target_os = "macos") { "a Mach-O executable" } else { "an ELF executable" };

/// Do these first bytes start a program of this system? On macOS Mach-O, thin 64-bit or fat; elsewhere ELF.
fn is_program(magic: [u8; 4]) -> bool {
    if cfg!(target_os = "macos") {
        const MH_MAGIC_64: u32 = 0xfeed_facf;
        const FAT_MAGIC: u32 = 0xcafe_babe;
        const FAT_MAGIC_64: u32 = 0xcafe_babf;
        u32::from_le_bytes(magic) == MH_MAGIC_64 || matches!(u32::from_be_bytes(magic), FAT_MAGIC | FAT_MAGIC_64)
    } else {
        magic == *b"\x7fELF"
    }
}

/// Is `path` an executable program of this system?
pub fn verify_program(path: &Path) -> anyhow::Result<()> {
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
    if !is_program(magic) {
        bail!("{} is not {PROGRAM_FORMAT} (magic {:#010x})", path.display(), u32::from_be_bytes(magic));
    }
    Ok(())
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
    /// The active release (`None`: dev mode). Set by [`UiSupervisor::set_release`]; it tags new imports and
    /// lets [`UiBuild::behind_release`] be computed.
    release: parking_lot::Mutex<Option<ReleaseFacts>>,
}

impl UiBuilds {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into(), release: parking_lot::Mutex::new(None) } }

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
        let origin = m.origin();
        let behind_release = match (&*self.release.lock(), &m.built_against, origin) {
            (Some(f), Some(b), UiOrigin::Staged) if semver_cmp(&b.version, &f.version) == Some(std::cmp::Ordering::Less) => {
                Some(f.version.clone())
            }
            _ => None,
        };
        UiBuild {
            path: self.binary_path(&m.id),
            current: current == Some(m.id.as_str()),
            previous: previous == Some(m.id.as_str()),
            release: if origin == UiOrigin::Shipped { m.release } else { None },
            id: m.id,
            created_ms: m.created_ms,
            status: m.status,
            note: m.note,
            origin,
            built_against: m.built_against,
            behind_release,
        }
    }

    fn update_meta(&self, id: &str, f: impl FnOnce(&mut Meta)) -> anyhow::Result<()> {
        let mut m = self.read_meta(id)?;
        f(&mut m);
        Self::write_meta(&self.build_dir(id), &m)
    }

    fn set_facts(&self, facts: Option<ReleaseFacts>) { *self.release.lock() = facts; }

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
        origin: UiOrigin,
        release: Option<String>,
    ) -> anyhow::Result<UiBuild> {
        verify_program(binary)?;
        fs::create_dir_all(&self.dir).with_context(|| format!("cannot create {}", self.dir.display()))?;
        let id = new_id();
        let staging = self.dir.join(format!("{STAGING_PREFIX}{id}"));
        let result = (|| -> anyhow::Result<()> {
            fs::create_dir(&staging)?;
            let dst = staging.join(UI_BINARY);
            fs::copy(binary, &dst).with_context(|| format!("cannot copy {}", binary.display()))?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
            let staged_under = match origin {
                UiOrigin::Staged => self.release.lock().as_ref().map(|f| f.id.clone()),
                UiOrigin::Shipped => None,
            };
            let meta = Meta {
                id: id.clone(),
                created_ms: now_ms(),
                status,
                note,
                shipped_mtime_ms,
                origin: Some(origin),
                release,
                // Read from the copy that will run, from the file, never by executing it.
                built_against: read_embedded(&dst),
                staged_under,
                accepted_release: None,
            };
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
    /// executable program of this system.
    pub fn stage(&self, binary: &Path, note: Option<String>) -> anyhow::Result<UiBuild> {
        self.import(binary, note, UiBuildStatus::Candidate, None, UiOrigin::Staged, None)
    }

    /// previous ← current, current ← `id`. Applying the current build is a no-op. A person applying a build
    /// (even a `Stale` one) is respected by the release policy until the release changes.
    pub fn apply(&self, id: &str) -> anyhow::Result<UiBuild> {
        let b = self.switch_to(id)?;
        self.accept(id);
        self.get(&b.id)
    }

    /// Remember that a person chose build `id` under the active release.
    fn accept(&self, id: &str) {
        let Some(rid) = self.release.lock().as_ref().map(|f| f.id.clone()) else { return };
        if let Err(e) = self.update_meta(id, |m| m.accepted_release = Some(rid)) {
            tracing::warn!("cannot record the choice of UI build {id}: {e:#}");
        }
    }

    /// The link swap behind [`UiBuilds::apply`], without recording a person's choice (policy and imports).
    fn switch_to(&self, id: &str) -> anyhow::Result<UiBuild> {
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
        self.accept(&to);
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
            // Back in dev mode (no release is active any more, e.g. after a rollback of a first activation): a
            // build that was imported for a release belongs to that release, not to `target/release`. Take the
            // shipped binary again, so the dev workflow (rebuild, restart) works as before.
            let left_release = shipped.is_some()
                && self.release.lock().is_none()
                && meta.origin() == UiOrigin::Shipped
                && meta.release.is_some();
            let outdated_import = outdated_import || left_release;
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
            UiOrigin::Shipped,
            None,
        )?;
        self.switch_to(&b.id)?;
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

/// What the §10.2 policy decided about a custom build.
enum Verdict {
    Keep { unverified: bool },
    Fallback { reason: String },
}

impl UiBuilds {
    /// Judge the staged build `m` against the release (spec §10.2, rules 2 to 4).
    fn judge(&self, m: &mut Meta, facts: &ReleaseFacts) -> Verdict {
        let bin = self.binary_path(&m.id);
        if let Err(e) = verify_program(&bin) {
            return Verdict::Fallback { reason: format!("custom UI build {} cannot be used: {e:#}", m.id) };
        }
        // Builds staged before identities were read: look once, from the file.
        if m.built_against.is_none() {
            m.built_against = read_embedded(&bin);
        }
        if m.accepted_release.as_deref() == Some(facts.id.as_str()) {
            return Verdict::Keep { unverified: m.built_against.is_none() };
        }
        match &m.built_against {
            Some(b) => {
                if b.api < facts.min_peer_api {
                    Verdict::Fallback {
                        reason: format!(
                            "custom UI build {} (api {}) is older than release {} accepts (min peer api {})",
                            m.id, b.api, facts.id, facts.min_peer_api
                        ),
                    }
                } else if facts.api < b.min_peer_api {
                    Verdict::Fallback {
                        reason: format!(
                            "release {} (api {}) is older than custom UI build {} accepts (min peer api {})",
                            facts.id, facts.api, m.id, b.min_peer_api
                        ),
                    }
                } else {
                    Verdict::Keep { unverified: false }
                }
            }
            // Nothing is known about the build: trust it only while nothing changed under it. A build staged
            // before any release was known (dev mode, older Malachite) counts as staged under another release.
            None if m.staged_under.as_deref() == Some(facts.id.as_str()) => Verdict::Keep { unverified: true },
            None => Verdict::Fallback {
                reason: format!(
                    "custom UI build {} carries no build identity and release {} was activated after it was staged",
                    m.id, facts.id
                ),
            },
        }
    }

    /// The shipped UI of `facts` as a build: reuse a usable import of this very release, else import
    /// `<bin_dir>/malachite-ui`.
    fn shipped_for(&self, facts: &ReleaseFacts) -> anyhow::Result<UiBuild> {
        let reusable = self.list()?.into_iter().find(|b| {
            b.origin == UiOrigin::Shipped
                && b.release.as_deref() == Some(facts.id.as_str())
                && b.status != UiBuildStatus::Bad
                && verify_program(&b.path).is_ok()
        });
        if let Some(b) = reusable {
            return Ok(b);
        }
        let shipped = facts.bin_dir.join(UI_BINARY);
        let b = self
            .import(
                &shipped,
                Some(format!("shipped: {}", shipped.display())),
                UiBuildStatus::Good,
                None,
                UiOrigin::Shipped,
                Some(facts.id.clone()),
            )
            .with_context(|| format!("release {} has no usable {UI_BINARY}", facts.id))?;
        tracing::info!("imported the UI of release {} as build {}", facts.id, b.id);
        Ok(b)
    }

    /// Apply the release policy (docs/specs/updates.md §10.2). `announce`: the release changed since the last
    /// call, so a kept custom build is re-announced (its `behind_release` may have changed). Idempotent: a
    /// second call with the same facts changes nothing and returns no events. Never restarts anything.
    fn enforce_policy(&self, facts: &ReleaseFacts, announce: bool) -> anyhow::Result<Vec<SzEvent>> {
        let mut events = Vec::new();
        let cur = self.current_id();
        let meta = cur.as_deref().and_then(|id| match self.read_meta(id) {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::warn!("current UI build {id} is unreadable: {e:#}");
                None
            }
        });
        let Some(mut meta) = meta else {
            // Nothing usable is current: take the release's UI.
            let b = self.shipped_for(facts)?;
            self.switch_to(&b.id)?;
            events.push(SzEvent::UiBuildChanged(self.get(&b.id)?));
            return Ok(events);
        };
        let cur_id = meta.id.clone();

        if meta.origin() == UiOrigin::Shipped {
            // Rule 1: follow the release.
            if meta.release.as_deref() == Some(facts.id.as_str()) {
                return Ok(events);
            }
            let shipped = facts.bin_dir.join(UI_BINARY);
            if same_content(&self.binary_path(&cur_id), &shipped) {
                // Same bytes under a new release id (an unchanged UI): adopt the tag, import nothing.
                self.update_meta(&cur_id, |m| {
                    m.release = Some(facts.id.clone());
                    // The release owns this import now, not the dev-mode mtime refresh.
                    m.shipped_mtime_ms = None;
                })?;
                events.push(SzEvent::UiBuildChanged(self.get(&cur_id)?));
                return Ok(events);
            }
            let b = self.shipped_for(facts)?;
            self.switch_to(&b.id)?;
            events.push(SzEvent::UiBuildChanged(self.get(&b.id)?));
            events.push(SzEvent::UiBuildChanged(self.get(&cur_id)?));
            return Ok(events);
        }

        match self.judge(&mut meta, facts) {
            Verdict::Keep { unverified } => {
                let mut changed = announce;
                let backfilled = self.read_meta(&cur_id).is_ok_and(|on_disk| on_disk.built_against.is_none())
                    && meta.built_against.is_some();
                let flag = unverified && !meta.note.as_deref().is_some_and(|n| n.contains(UNVERIFIED_NOTE));
                if flag || backfilled {
                    let built_against = meta.built_against.clone();
                    self.update_meta(&cur_id, |m| {
                        if m.built_against.is_none() {
                            m.built_against = built_against;
                        }
                        if flag {
                            m.note = Some(match m.note.take() {
                                Some(n) if !n.is_empty() => format!("{n} ({UNVERIFIED_NOTE})"),
                                _ => UNVERIFIED_NOTE.to_string(),
                            });
                        }
                    })?;
                    changed = true;
                }
                if changed {
                    events.push(SzEvent::UiBuildChanged(self.get(&cur_id)?));
                }
            }
            Verdict::Fallback { reason } => {
                // Prepare the way back first so a failure leaves the custom build current and untouched.
                let b = self.shipped_for(facts)?;
                self.switch_to(&b.id)?;
                // A build that crashed on probation stays Bad (both are "never auto-selected").
                if meta.status != UiBuildStatus::Bad {
                    self.mark(&cur_id, UiBuildStatus::Stale)?;
                }
                tracing::warn!("{reason}: fell back to the default UI {}", b.id);
                events.push(SzEvent::UiFellBack { from: cur_id.clone(), to: b.id.clone(), reason });
                events.push(SzEvent::UiBuildChanged(self.get(&cur_id)?));
                events.push(SzEvent::UiBuildChanged(self.get(&b.id)?));
            }
        }
        Ok(events)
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
    /// The active release (`None`: dev mode, the mtime-based shipped import applies).
    release: Option<ReleaseFacts>,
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
    /// **not** restart the UI; the returned events (`UiFellBack`, `UiBuildChanged`) are for the caller to publish,
    /// and `current` has changed iff one of them says so. Idempotent for the same release. Evaluated again at
    /// every spawn (launch, crash restart), so a build staged or applied meanwhile is judged too.
    pub fn set_release(&mut self, release: Option<ReleaseFacts>) -> anyhow::Result<UiDelta> {
        let release_changed = self.release.as_ref().map(|f| &f.id) != release.as_ref().map(|f| &f.id);
        self.release = release.clone();
        self.builds.set_facts(release.clone());
        let Some(facts) = release else { return Ok(UiDelta::default()) };
        let events = self.builds.enforce_policy(&facts, release_changed)?;
        Ok(UiDelta { started: None, events })
    }

    pub fn new(builds: UiBuilds, shipped: Option<PathBuf>, run: String) -> Self {
        Self {
            builds,
            shipped,
            release: None,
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
        let mut policy_events = Vec::new();
        if let Some(facts) = self.release.clone() {
            match self.builds.enforce_policy(&facts, false) {
                Ok(ev) => policy_events = ev,
                Err(e) => tracing::warn!("UI policy for release {} failed: {e:#}", facts.id),
            }
        }
        // With a release the policy owns "which build", so the mtime-based dev-mode refresh stays out of it.
        let shipped = match &self.release {
            Some(f) => Some(f.bin_dir.join(UI_BINARY)),
            None => self.shipped.clone(),
        };
        let (id, bin) = self.builds.current_binary(shipped.as_deref())?;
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
        Ok(UiDelta { started: Some(pid), events: policy_events })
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
