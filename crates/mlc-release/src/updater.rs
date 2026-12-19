//! check → download → verify → stage (docs/specs/updates.md §6). **Owner: work package H (`rel-feed`).**
//! Feature `fetch`.
//!
//! What is guaranteed:
//!
//! * **Verify, then trust.** [`Updater::check`] believes nothing the feed says until the signature over the exact
//!   manifest bytes verifies against the *effective* key set (embedded, or the stored rotation if its serial is
//!   higher). A key-rotation statement is processed before the manifest, applies only if it is newer
//!   (`serial` greater than the effective one) and verifies against the *current* set, and is stored before the
//!   new keys are used.
//! * **The anti-rollback memory moves only forward and only after verification.** `highest_seen` is recorded
//!   after every refusal of §5.6 steps 1-8 has been passed, never before; `state.json` is never reset by the
//!   updater. A rotation file that is missing or older than what this installation already accepted is an
//!   error (`BadKeys`), not a silent fall back to the embedded set: that would re-trust a revoked key.
//! * **`stage` trusts nothing it is handed.** The [`Available`] struct is checked again from the raw bytes (signature,
//!   freshness, rollback floor) before the first byte is downloaded, so a stale or doctored value cannot be
//!   staged.
//! * **All or nothing.** Every artifact is verified (size, SHA-256, embedded identity) right after it arrives,
//!   and again by `Staging::commit`. Any failure drops the staging directory: nothing is installed, nothing is
//!   half-written. `current` and `previous` are never touched, and `state.staged` / `state.notified` belong to the
//!   daemon (the one that announces releases to people).
//! * **One staging at a time.** `Releases::lock` is held from before the first download to after the commit, so a
//!   second `stage` (or an activation) gets [`ReleaseError::Locked`].
//! * **Nothing is downloaded twice.** An artifact identical (`path`, `sha256`, `size`, `kind`, `mode`) to one in an
//!   installed release is hard-linked from it, or copied when linking is not possible; the copy is verified like a
//!   download, and a file that no longer matches (the installed copy was damaged) is downloaded instead.
//!
//! Heavy file work (hashing, copying, the final commit) runs on the blocking pool, never on the async threads.

use crate::error::{ReleaseError, Result};
use crate::feed::{Feed, ProgressFn, RawManifest};
use crate::keys::{MAX_KEYS_BYTES, TrustedKeys};
use crate::layout::{KEEP_RELEASES, Releases, Source};
use crate::manifest::{Artifact, ArtifactKind, MAX_MANIFEST_BYTES, Manifest, ReleaseId, check_artifact_path, is_json_object, len64};
use crate::state::{UpdateState, updates_dir};
use crate::verify::{VerifyContext, verify_artifact_file, verify_key_statement, verify_manifest, verify_signature};
use mlc_protocol::subzero::ReleaseInfo;
use mlc_protocol::{BuildInfo, ReleaseSummary};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The notes shown with an available release are cut here (the manifest itself may be 1 MiB; every status
/// message and event carries the summary).
const MAX_NOTES_BYTES: usize = 64 << 10;
/// `last_error` in `state.json` is cut here.
const MAX_ERROR_CHARS: usize = 2000;
/// File name of the stored rotated key set under `updates/`.
const STORED_KEYS_FILE: &str = "trusted-keys.json";
const KEYS_LOCK_FILE: &str = ".keys.lock";
const KEYS_LOCK_WAIT: Duration = Duration::from_secs(5);

/// A newer, verified release the feed offers.
#[derive(Clone, Debug)]
pub struct Available {
    pub manifest: Manifest,
    pub raw: RawManifest,
    pub summary: ReleaseSummary,
}

#[derive(Clone, Debug)]
pub enum CheckOutcome {
    /// Nothing newer than the installed release (the feed's version is shown).
    UpToDate { feed_version: String },
    Available(Box<Available>),
}

pub struct Updater {
    pub home: PathBuf,
    pub feed: Box<dyn Feed>,
    pub installed: BuildInfo,
    pub channel: String,
    pub platform: String,
    /// Milliseconds since the epoch; injectable for tests.
    pub now_ms: fn() -> u64,
}

impl Updater {
    /// `home` = the data dir; `installed` = the running release's identity (`mlc_protocol::build::current`).
    pub fn new(home: &Path, feed: Box<dyn Feed>, installed: BuildInfo, channel: &str) -> Self {
        Self {
            home: home.to_path_buf(),
            feed,
            installed,
            channel: channel.to_owned(),
            platform: crate::manifest::current_platform(),
            now_ms: || mlc_protocol::now_ms(),
        }
    }

    /// Fetch and verify the manifest (and a pending key rotation), compare with the installed release, record the
    /// seen version, persist `last_check_ms`. Errors are the typed refusals of §5.6.
    ///
    /// Whatever the outcome, `last_check_ms` and `last_error` are written to `updates/state.json` (a failed
    /// check records why). A damaged `state.json` ([`ReleaseError::BadState`]) is the one failure that writes
    /// nothing: it is never overwritten.
    pub async fn check(&self) -> Result<CheckOutcome> {
        let mut state = UpdateState::load(&self.home)?;
        let now = self.now(&state);
        let outcome = self.check_inner(&mut state, now).await;
        self.record_check(&state, now, outcome)
    }

    /// Download what differs from the installed releases (identical artifacts are hard-linked/copied from
    /// disk), verify each, commit into `releases/<id>` as `Staged`. Returns the new release.
    ///
    /// If `releases/<id>` already exists with the same artifacts it is verified and returned without any
    /// download. `progress` is called for every artifact: at the start, about every 256 KiB, and at the end
    /// (an artifact taken from an installed release reports `size/size` once).
    pub async fn stage(&self, found: &Available, progress: ProgressFn<'_>) -> Result<ReleaseInfo> {
        let installed_version = self.installed_version()?;
        let state = UpdateState::load(&self.home)?;
        let now = self.now(&state);
        let keys = effective_keys(&self.home, &state)?;
        if keys.keys.is_empty() {
            return Err(ReleaseError::NoTrustedKeys);
        }
        // Everything is judged again from the bytes that were signed; the `Available` value is only a carrier.
        let (manifest, keyids) = self.verify(&keys, &found.raw, &state, now)?;
        if manifest != found.manifest {
            return Err(ReleaseError::Other("the release offered does not match its own signed manifest; check again".into()));
        }
        let offered = manifest.version()?;
        if offered.cmp_precedence(&installed_version) != Ordering::Greater {
            return Err(ReleaseError::NotNewer { offered: offered.to_string(), installed: installed_version.to_string() });
        }
        let id = manifest.id()?;

        let releases = Releases::new(&self.home);
        let lock = releases.lock()?;

        // A dead process's half download (the staging name carries the pid, so nobody reuses it) would otherwise
        // stay forever; this is done before the disk is asked for the next download.
        if let Err(e) = releases.prune_staging() {
            tracing::warn!(error = %e, "stale staging directories could not be cleaned up");
        }

        // Already installed? Same bytes: verify what is on disk and hand it back. Different bytes under the same
        // id is a maintainer mistake that `commit` would refuse after a long download; refuse it now. An installed
        // copy that no longer matches its own manifest (bit rot, tampering) is not handed back: it can never be
        // activated, so it is removed and installed again from the feed, which is the repair.
        let dir = releases.dir(&id);
        if std::fs::symlink_metadata(&dir).is_ok() {
            let check = releases.clone();
            let check_id = id.clone();
            let intact = tokio::task::spawn_blocking(move || check.reverify(&check_id)).await.map_err(join_error)?;
            match intact {
                Ok(()) => {
                    let existing = read_release_manifest(&dir)?;
                    if existing.artifacts != manifest.artifacts || existing.version != manifest.version || existing.commit != manifest.commit {
                        return Err(ReleaseError::Other(format!("release {id} is already installed with different content; refusing to replace it")));
                    }
                    return releases.get(&id);
                }
                Err(damage) => {
                    if releases.in_use(&id) {
                        // Never pull the running (or the fallback) release out from under its processes.
                        return Err(damage);
                    }
                    tracing::warn!(release = %id, error = %damage, "the installed copy does not match its manifest; installing it again");
                    releases.remove(&id)?;
                }
            }
        }

        let installed = {
            let releases = releases.clone();
            tokio::task::spawn_blocking(move || Installed::scan(&releases)).await.map_err(join_error)?
        };
        let staging = releases.begin_staging(&id)?;
        let manifest = Arc::new(manifest);
        for art in &manifest.artifacts {
            let dest = prepare_dest(staging.dir(), &art.path)?;
            if let Some((release, source)) = installed.candidate(art) {
                let (src_dir, src_path) = (release.dir.clone(), source.path.clone());
                let (dest_c, art_c, manifest_c) = (dest.clone(), art.clone(), Arc::clone(&manifest));
                let placed = tokio::task::spawn_blocking(move || reuse_into(&src_dir, &src_path, &dest_c, &art_c, &manifest_c)).await.map_err(join_error)?;
                if placed {
                    progress(&art.name, art.size, art.size);
                    continue;
                }
            }
            self.feed.download(&manifest, art, &dest, progress).await?;
            let (dest_c, art_c, manifest_c) = (dest, art.clone(), Arc::clone(&manifest));
            tokio::task::spawn_blocking(move || verify_artifact_file(&dest_c, &art_c, &manifest_c)).await.map_err(join_error)??;
        }

        let (manifest_bytes, signature) = (found.raw.manifest.clone(), found.raw.signature.clone());
        let commit_into = releases.clone();
        let source = Source::Signed { keyids };
        // Dropping `staging` (an error, or this future being cancelled) removes the staging directory. The lock moves
        // into the blocking task: a commit that is already running cannot be stopped, and must not outlive the lock.
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let info = staging.commit(&commit_into, &manifest, &manifest_bytes, &signature, source)?;
            // Old releases (and anything a killed process left behind) are cleaned up while the lock is held.
            if let Err(e) = commit_into.prune(KEEP_RELEASES) {
                tracing::warn!(error = %e, "old releases could not be cleaned up");
            }
            Ok(info)
        })
        .await
        .map_err(join_error)?
    }

    /// The time freshness is judged against: the clock, but never earlier than the last check this installation
    /// recorded. Whoever can move the clock back (an on-path NTP attacker) must not be able to turn a manifest that
    /// was already seen expired into a fresh one.
    fn now(&self, state: &UpdateState) -> u64 {
        (self.now_ms)().max(state.last_check_ms.unwrap_or(0))
    }

    fn installed_version(&self) -> Result<semver::Version> {
        semver::Version::parse(&self.installed.version)
            .map_err(|e| ReleaseError::Other(format!("the installed version {:?} is not a version number ({e}), so it cannot be compared with a release", self.installed.version)))
    }

    /// §5.6 for a manifest of this updater's channel and platform. Returns the manifest and the ids of the keys
    /// that signed it. `installed` is deliberately not given to `verify_manifest`: "not newer" is an answer
    /// (`UpToDate`) for `check`, not an error.
    fn verify(&self, keys: &TrustedKeys, raw: &RawManifest, state: &UpdateState, now: u64) -> Result<(Manifest, Vec<String>)> {
        let keyids = verify_signature(keys, &raw.manifest, &raw.signature, now)?;
        // The updater is the running release: `min_updater` is compared with its version.
        let mut ctx = VerifyContext::new(now, &self.platform, &self.channel, self.installed_version()?);
        ctx.highest_seen = state.highest_seen(&self.channel);
        let manifest = verify_manifest(keys, &raw.manifest, &raw.signature, &ctx)?;
        Ok((manifest, keyids))
    }

    async fn check_inner(&self, state: &mut UpdateState, now: u64) -> Result<CheckOutcome> {
        let installed_version = self.installed_version()?;
        let mut keys = effective_keys(&self.home, state)?;
        // No key, no point in a request: nothing could ever be verified.
        if keys.keys.is_empty() {
            return Err(ReleaseError::NoTrustedKeys);
        }
        if let Some(statement) = self.feed.key_statement().await? {
            keys = self.apply_key_statement(&statement, keys, state, now)?;
        }
        let raw = self.feed.manifest(&self.channel, &self.platform).await?;
        let (manifest, keyids) = self.verify(&keys, &raw, state, now)?;
        let offered = manifest.version()?;
        // An earlier publication of the version already seen (a validly signed replay) is a rollback too.
        if state.published_floor(&self.channel, &offered).is_some_and(|seen| manifest.published_ms < seen) {
            return Err(ReleaseError::Rollback {
                seen: format!("the publication of {offered} already seen (an earlier one is not a fresh offer)"),
                offered: format!("an older publication of {offered} (commit {})", manifest.commit),
            });
        }
        // Authentic, well formed, fresh and not a rollback: only now does the floor move up.
        state.record_seen(&self.channel, &offered);
        state.record_published(&self.channel, &offered, manifest.published_ms);
        if offered.cmp_precedence(&installed_version) != Ordering::Greater {
            return Ok(CheckOutcome::UpToDate { feed_version: manifest.version });
        }
        let releases = Releases::new(&self.home);
        let installed = tokio::task::spawn_blocking(move || Installed::scan(&releases)).await.map_err(join_error)?;
        let summary = summarize(&manifest, keyids, &installed);
        Ok(CheckOutcome::Available(Box::new(Available { manifest, raw, summary })))
    }

    /// §5.5. A statement that is not newer than the effective set is ignored without being looked at (it stays on
    /// the feed forever, and may be signed by a key a later rotation removed). A newer one must verify against
    /// the effective set: otherwise the check fails and nothing changes. Returns the effective set afterwards.
    fn apply_key_statement(&self, raw: &RawManifest, effective: TrustedKeys, state: &mut UpdateState, now: u64) -> Result<TrustedKeys> {
        if peek_serial(&raw.manifest).is_some_and(|serial| serial <= effective.serial) {
            return Ok(effective);
        }
        let statement = verify_key_statement(&effective, &raw.manifest, &raw.signature, now)?;
        if statement.serial <= effective.serial {
            return Ok(effective);
        }
        let new = statement.into_trusted();
        // The file first, then the memory of its serial: a crash in between leaves a newer file than the
        // memory, which is harmless; the other order would leave a memory nobody can satisfy.
        store_keys(&self.home, &new)?;
        tracing::info!(serial = new.serial, keys = new.keys.len(), "a signed key rotation was applied");
        state.keys_serial = state.keys_serial.max(new.serial);
        effective_keys(&self.home, state)
    }

    /// Write `last_check_ms` / `last_error` (and what the check learned) to `state.json` and decide what the
    /// caller sees. A failure to save after a successful check is reported: the floor was not recorded, so the
    /// result is not offered (fail closed).
    fn record_check(&self, mine: &UpdateState, now: u64, outcome: Result<CheckOutcome>) -> Result<CheckOutcome> {
        let saved = (|| {
            // Start from what is on disk *now*: mlcd may have changed `staged`/`notified` while this check was on the network.
            let mut fresh = UpdateState::load(&self.home)?;
            fresh.merge_floor(mine);
            fresh.last_check_ms = Some(now);
            fresh.last_error = outcome.as_ref().err().map(|e| e.to_string().chars().take(MAX_ERROR_CHARS).collect());
            fresh.save(&self.home)
        })();
        match (outcome, saved) {
            (Ok(found), Ok(())) => Ok(found),
            (Ok(_), Err(save)) => Err(save),
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(save)) => {
                tracing::warn!(error = %save, "the result of the update check could not be saved");
                Err(e)
            }
        }
    }
}

fn join_error(e: tokio::task::JoinError) -> ReleaseError {
    ReleaseError::Other(format!("a background task failed: {e}"))
}

// ───────────────────────────────────── trusted keys on disk ─────────────────────────────────────

/// `<home>/updates/trusted-keys.json`: the key set accepted through a rotation statement (§5.5).
pub fn stored_keys_path(home: &Path) -> PathBuf {
    updates_dir(home).join(STORED_KEYS_FILE)
}

/// The set that decides what is trusted: the embedded one or the stored rotation, whichever has the higher serial.
///
/// Refused with `BadKeys` when the stored file exists but cannot be used (never replaced by the embedded set: a
/// damaged file must not turn a revoked key trusted again), and when the winning set is older than a rotation
/// this installation already accepted (`state.keys_serial`): the stored file was deleted or replaced by an older copy.
pub fn effective_keys(home: &Path, state: &UpdateState) -> Result<TrustedKeys> {
    let stored = load_stored_keys(home)?;
    let keys = TrustedKeys::effective(TrustedKeys::embedded(), stored.as_ref());
    if keys.serial < state.keys_serial {
        return Err(ReleaseError::BadKeys(format!(
            "the key set in use has serial {}, but this installation already accepted serial {}: {} was removed or replaced by an older copy. Restore it; deleting it would trust revoked keys again",
            keys.serial,
            state.keys_serial,
            stored_keys_path(home).display()
        )));
    }
    Ok(keys)
}

fn load_stored_keys(home: &Path) -> Result<Option<TrustedKeys>> {
    let path = stored_keys_path(home);
    let bad = |why: String| ReleaseError::BadKeys(format!("{}: {why}", path.display()));
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(bad("it is a symbolic link".into())),
        Err(e) => return Err(bad(format!("cannot be opened: {e}"))),
    };
    let meta = file.metadata().map_err(|e| bad(format!("cannot be inspected: {e}")))?;
    if !meta.is_file() {
        return Err(bad("it is not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(len64(MAX_KEYS_BYTES).saturating_add(1)).read_to_end(&mut bytes).map_err(|e| bad(format!("cannot be read: {e}")))?;
    TrustedKeys::parse(&bytes).map(Some).map_err(|e| bad(e.to_string()))
}

/// `serial` of a statement that has not been verified yet: only used to decide that an old one can be skipped.
fn peek_serial(bytes: &[u8]) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct Serial {
        serial: u64,
    }
    if bytes.len() > MAX_KEYS_BYTES || !is_json_object(bytes) {
        return None;
    }
    serde_json::from_slice::<Serial>(bytes).ok().map(|s| s.serial)
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(ReleaseError::Other(format!("{} is not a directory", dir.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Store `keys` as the rotated set: under a lock (mlcd and the CLI may both be checking), only if it is newer
/// than what is stored, atomically (new file, `fsync`, `rename`), mode 0600.
fn store_keys(home: &Path, keys: &TrustedKeys) -> Result<()> {
    let dir = updates_dir(home);
    ensure_private_dir(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(dir.join(KEYS_LOCK_FILE))?;
    let deadline = Instant::now() + KEYS_LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(std::fs::TryLockError::WouldBlock) => return Err(ReleaseError::Locked),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    // Somebody may have stored this or a newer set while the statement was being verified.
    if load_stored_keys(home)?.is_some_and(|on_disk| on_disk.serial >= keys.serial) {
        return Ok(());
    }
    let mut bytes = serde_json::to_vec_pretty(keys)?;
    bytes.push(b'\n');
    let tmp = dir.join(format!(".{STORED_KEYS_FILE}.tmp-{}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, stored_keys_path(home))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Ok(d) = std::fs::File::open(&dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

// ───────────────────────────────────── installed releases ─────────────────────────────────────

/// `releases/<id>/release.json`, read without following a symlink and parsed with every §5.2 rule.
fn read_release_manifest(dir: &Path) -> Result<Manifest> {
    let path = dir.join("release.json");
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(ReleaseError::Other(format!("{} is not a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    file.take(len64(MAX_MANIFEST_BYTES).saturating_add(1)).read_to_end(&mut bytes)?;
    Manifest::parse(&bytes)
}

struct InstalledRelease {
    dir: PathBuf,
    manifest: Manifest,
    active: bool,
}

/// What `releases/` holds, as far as it can be read: the manifests, and an index of the artifacts by content.
struct Installed {
    /// `current` first, then the rest newest first.
    releases: Vec<InstalledRelease>,
    index: HashMap<ContentKey, (usize, usize)>,
}

/// An artifact's identity for reuse: everything `commit` would do to it must be a no-op for an identical file.
type ContentKey = (String, String, u64, u32, u8);

fn content_key(a: &Artifact) -> ContentKey {
    let kind = match a.kind {
        ArtifactKind::Binary => 0,
        ArtifactKind::Asset => 1,
        ArtifactKind::Source => 2,
    };
    (a.path.clone(), a.sha256.clone(), a.size, a.mode, kind)
}

impl Installed {
    /// Unreadable releases are skipped (and logged): they cannot be reused from, and must not stop an update.
    fn scan(releases: &Releases) -> Self {
        let mut infos = releases.list().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the installed releases could not be listed");
            Vec::new()
        });
        infos.sort_by_key(|i| !i.active);
        let mut found = Vec::new();
        for info in infos {
            let Ok(id) = ReleaseId::parse(&info.id) else { continue };
            let dir = releases.dir(&id);
            match read_release_manifest(&dir) {
                Ok(manifest) => found.push(InstalledRelease { dir, manifest, active: info.active }),
                Err(e) => tracing::warn!(release = %info.id, error = %e, "an installed release's manifest cannot be read"),
            }
        }
        let mut index = HashMap::new();
        for (r, release) in found.iter().enumerate() {
            for (a, art) in release.manifest.artifacts.iter().enumerate() {
                index.entry(content_key(art)).or_insert((r, a));
            }
        }
        Self { releases: found, index }
    }

    /// An installed artifact with the very same content and permissions as `art`, with the release that holds it.
    fn candidate(&self, art: &Artifact) -> Option<(&InstalledRelease, &Artifact)> {
        let &(r, a) = self.index.get(&content_key(art))?;
        let release = self.releases.get(r)?;
        Some((release, release.manifest.artifacts.get(a)?))
    }

    fn current(&self) -> Option<&Manifest> {
        self.releases.first().filter(|r| r.active).map(|r| &r.manifest)
    }
}

/// What people are told about `manifest`: `changes` are the binaries that differ from the current release (all of
/// them when there is none), `download_bytes` what no installed release already holds.
fn summarize(manifest: &Manifest, keyids: Vec<String>, installed: &Installed) -> ReleaseSummary {
    let current = installed.current();
    let changes = manifest
        .binaries()
        .filter(|a| current.and_then(|c| c.artifact(&a.name)).is_none_or(|old| old.sha256 != a.sha256))
        .map(|a| a.name.clone())
        .collect();
    let download_bytes = manifest.artifacts.iter().filter(|a| installed.candidate(a).is_none()).fold(0u64, |n, a| n.saturating_add(a.size));
    let mut notes = manifest.notes.clone();
    if notes.len() > MAX_NOTES_BYTES {
        let mut cut = MAX_NOTES_BYTES;
        while !notes.is_char_boundary(cut) {
            cut -= 1;
        }
        notes.truncate(cut);
        notes.push_str("\n\n[the release notes were cut here]");
    }
    ReleaseSummary {
        id: manifest.id().map_or_else(|_| format!("{}+{}", manifest.version, manifest.commit), |id| id.to_string()),
        version: manifest.version.clone(),
        commit: manifest.commit.clone(),
        channel: manifest.channel.clone(),
        notes,
        published_ms: manifest.published_ms,
        download_bytes,
        api: manifest.api,
        store_schema: manifest.store_schema,
        changes,
        signed: true,
        signed_by: keyids,
    }
}

// ───────────────────────────────────── staging files ─────────────────────────────────────

/// `<staging>/<rel>` with its parent directories made (0700). `rel` was validated by the manifest rules and is
/// checked again; the staging directory is fresh and private, so nothing in it is a symlink.
fn prepare_dest(staging: &Path, rel: &str) -> Result<PathBuf> {
    check_artifact_path(rel)?;
    let dest = staging.join(rel);
    if let Some(parent) = dest.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    }
    Ok(dest)
}

/// The mode `Staging::commit` gives `art` (a binary or anything with an execute bit: 0555, else 0444). Hard-linking a
/// file that already has it makes the commit's `chmod` a no-op on the shared inode; any other mode is copied.
fn final_mode(art: &Artifact) -> u32 {
    if art.kind == ArtifactKind::Binary || art.mode & 0o111 != 0 { 0o555 } else { 0o444 }
}

/// Does `path` carry `com.apple.quarantine`? (`Staging::commit` would have to remove it, which a read-only file
/// shared with an installed release does not allow.) Errors read as "no".
fn has_quarantine(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    let name = c"com.apple.quarantine";
    #[cfg(target_os = "macos")]
    // SAFETY: both pointers are valid NUL-terminated strings; a null buffer of size 0 only asks for the attribute's size.
    let n = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW) };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: as above.
    let n = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    n >= 0
}

/// `base/rel`, where every directory on the way is a real directory (not a link): the file is looked at, not
/// something a link points to.
fn plain_join(base: &Path, rel: &str) -> Option<PathBuf> {
    check_artifact_path(rel).ok()?;
    let mut cur = base.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        cur.push(part);
        if parts.peek().is_some() && !std::fs::symlink_metadata(&cur).ok()?.is_dir() {
            return None;
        }
    }
    Some(cur)
}

/// A new file `dest` (0600) with the bytes of `src`, at most `size` of them; anything else is an error.
fn copy_new(src: &Path, dest: &Path, size: u64) -> std::io::Result<()> {
    let from = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src)?;
    let mut to = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(dest)?;
    // One byte more than expected shows that the source is not what the manifest says.
    let copied = std::io::copy(&mut from.take(size.saturating_add(1)), &mut to)?;
    if copied != size {
        return Err(std::io::Error::other(format!("the installed file has {copied} bytes (or more), expected {size}")));
    }
    to.sync_all()
}

/// Put the content of an installed artifact at `dest`: a hard link when the installed file is a plain regular
/// file whose mode already is the final one (no copy, no extra disk), otherwise a copy.
fn place(src: &Path, dest: &Path, art: &Artifact) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    if meta.permissions().mode() & 0o7777 == final_mode(art) && !has_quarantine(src) {
        match std::fs::hard_link(src, dest) {
            Ok(()) => return Ok(()),
            // Another file system, no hard links, too many links: a copy does the same job.
            Err(e) => tracing::debug!(error = %e, "hard link failed, copying"),
        }
    }
    copy_new(src, dest, art.size)
}

/// Take `art` from the installed release at `release_dir` instead of downloading it. `true` only when a file
/// that passed the same verification as a download is at `dest`; on any problem `dest` is left absent.
fn reuse_into(release_dir: &Path, rel: &str, dest: &Path, art: &Artifact, manifest: &Manifest) -> bool {
    let Some(src) = plain_join(release_dir, rel) else { return false };
    if let Err(e) = place(&src, dest, art) {
        tracing::debug!(artifact = %art.name, error = %e, "an installed artifact cannot be reused");
        let _ = std::fs::remove_file(dest);
        return false;
    }
    if let Err(e) = verify_artifact_file(dest, art, manifest) {
        tracing::warn!(artifact = %art.name, error = %e, "an installed artifact no longer matches its manifest; downloading it instead");
        let _ = std::fs::remove_file(dest);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn art(path: &str, kind: ArtifactKind, mode: u32, data: &[u8]) -> Artifact {
        Artifact { name: "x".into(), kind, path: path.into(), size: data.len() as u64, sha256: crate::verify::sha256_hex(data), mode, url: None }
    }

    #[test]
    fn final_mode_follows_the_commit_rule() {
        assert_eq!(final_mode(&art("bin/x", ArtifactKind::Binary, 0o755, b"")), 0o555);
        assert_eq!(final_mode(&art("a/x", ArtifactKind::Asset, 0o755, b"")), 0o555);
        assert_eq!(final_mode(&art("a/x", ArtifactKind::Asset, 0o644, b"")), 0o444);
    }

    #[test]
    fn peek_serial_reads_only_a_serial() {
        assert_eq!(peek_serial(br#"{"serial": 7, "keys": []}"#), Some(7));
        assert_eq!(peek_serial(b"[7]"), None);
        assert_eq!(peek_serial(b"not json"), None);
        assert_eq!(peek_serial(br#"{"serial": -1}"#), None);
        assert_eq!(peek_serial(br#"{"serial": "7"}"#), None);
        assert_eq!(peek_serial(&vec![b' '; MAX_KEYS_BYTES + 1]), None);
    }

    #[test]
    fn a_shared_file_is_linked_and_anything_else_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::write(&src, b"hello").unwrap();
        let asset = art("a/x", ArtifactKind::Asset, 0o644, b"hello");

        // Mode already final: same inode.
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444)).unwrap();
        let linked = dir.path().join("linked");
        place(&src, &linked, &asset).unwrap();
        assert_eq!(std::fs::metadata(&src).unwrap().ino(), std::fs::metadata(&linked).unwrap().ino());

        // Another mode: a copy (own inode, owner-only), so the commit's chmod cannot touch the installed file.
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o600)).unwrap();
        let copied = dir.path().join("copied");
        place(&src, &copied, &asset).unwrap();
        assert_ne!(std::fs::metadata(&src).unwrap().ino(), std::fs::metadata(&copied).unwrap().ino());
        assert_eq!(std::fs::metadata(&copied).unwrap().permissions().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read(&copied).unwrap(), b"hello");

        // `place` never overwrites, and refuses a symlink or a directory as the source.
        assert!(place(&src, &copied, &asset).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        assert!(place(&link, &dir.path().join("from-link"), &asset).is_err());
        assert!(place(dir.path(), &dir.path().join("from-dir"), &asset).is_err());
    }

    #[test]
    fn copy_new_is_bounded_by_the_declared_size() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::write(&src, b"0123456789").unwrap();
        assert!(copy_new(&src, &dir.path().join("exact"), 10).is_ok());
        assert!(copy_new(&src, &dir.path().join("short"), 11).is_err());
        assert!(copy_new(&src, &dir.path().join("long"), 9).is_err());
    }

    #[test]
    fn reuse_refuses_a_damaged_or_swapped_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let rel_dir = dir.path().join("rel");
        std::fs::create_dir_all(rel_dir.join("assets")).unwrap();
        std::fs::write(rel_dir.join("assets/a.txt"), b"tampered").unwrap();
        let asset = art("assets/a.txt", ArtifactKind::Asset, 0o644, b"original");
        let manifest = crate::manifest::Manifest {
            format: 1,
            product: "malachite".into(),
            channel: "stable".into(),
            platform: "macos-aarch64".into(),
            version: "1.0.0".into(),
            commit: "a1b2c3d4e5f6".into(),
            published_ms: 0,
            expires_ms: 0,
            api: 1,
            min_peer_api: 1,
            store_schema: 0,
            min_updater: None,
            notes: String::new(),
            artifacts: vec![asset.clone()],
        };
        let dest = dir.path().join("dest");
        // Same length, different bytes: the hash catches it, and no file is left at the destination.
        assert!(!reuse_into(&rel_dir, "assets/a.txt", &dest, &asset, &manifest));
        assert!(!dest.exists());
        // A missing source, a path that is not a path.
        assert!(!reuse_into(&rel_dir, "assets/missing.txt", &dest, &asset, &manifest));
        assert!(!reuse_into(&rel_dir, "../x", &dest, &asset, &manifest));
        assert!(!dest.exists());
        // The good file is reused.
        std::fs::write(rel_dir.join("assets/a.txt"), b"original").unwrap();
        assert!(reuse_into(&rel_dir, "assets/a.txt", &dest, &asset, &manifest));
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        // An intermediate symlinked directory is not followed.
        std::fs::create_dir_all(dir.path().join("elsewhere")).unwrap();
        std::fs::write(dir.path().join("elsewhere/a.txt"), b"original").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), rel_dir.join("linked")).unwrap();
        let _ = std::fs::remove_file(&dest);
        assert!(!reuse_into(&rel_dir, "linked/a.txt", &dest, &asset, &manifest));
    }

    #[test]
    fn the_stored_key_file_round_trips_and_only_goes_forward() {
        let home = tempfile::tempdir().unwrap();
        let keys = |serial: u64| TrustedKeys { format: 1, serial, threshold: 1, keys: Vec::new() };
        assert!(load_stored_keys(home.path()).unwrap().is_none());
        store_keys(home.path(), &keys(3)).unwrap();
        assert_eq!(load_stored_keys(home.path()).unwrap().unwrap().serial, 3);
        // An older or equal set never replaces it.
        store_keys(home.path(), &keys(2)).unwrap();
        store_keys(home.path(), &keys(3)).unwrap();
        assert_eq!(load_stored_keys(home.path()).unwrap().unwrap().serial, 3);
        store_keys(home.path(), &keys(9)).unwrap();
        assert_eq!(load_stored_keys(home.path()).unwrap().unwrap().serial, 9);
        let mode = std::fs::metadata(stored_keys_path(home.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // No temp file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(updates_dir(home.path())).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".tmp-")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_damaged_stored_key_file_is_an_error_not_the_embedded_set() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(updates_dir(home.path())).unwrap();
        let path = stored_keys_path(home.path());
        for junk in [&b"not json"[..], b"[]", b"{\"format\": 2}", b""] {
            std::fs::write(&path, junk).unwrap();
            assert!(matches!(load_stored_keys(home.path()), Err(ReleaseError::BadKeys(_))), "{junk:?}");
            assert!(matches!(effective_keys(home.path(), &UpdateState::default()), Err(ReleaseError::BadKeys(_))));
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        assert!(matches!(load_stored_keys(home.path()), Err(ReleaseError::BadKeys(_))));
    }

    #[test]
    fn an_older_key_set_than_the_one_accepted_before_is_refused() {
        let home = tempfile::tempdir().unwrap();
        // Far above any serial the embedded set will ever have.
        let serial = u64::MAX - 1;
        let state = UpdateState { keys_serial: serial, ..UpdateState::default() };
        // Nothing stored: only the embedded set, which is older.
        assert!(matches!(effective_keys(home.path(), &state), Err(ReleaseError::BadKeys(_))));
        store_keys(home.path(), &TrustedKeys { format: 1, serial, threshold: 1, keys: Vec::new() }).unwrap();
        assert_eq!(effective_keys(home.path(), &state).unwrap().serial, serial);
    }
}
