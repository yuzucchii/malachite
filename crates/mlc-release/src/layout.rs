//! The `$MLC_HOME/releases` directory: staging, install, atomic switch, rollback, prune
//! (docs/specs/updates.md §4). **Owner: work package B (`rel-layout`).**
//!
//! What this module guarantees:
//!
//! * A release directory under `releases/<id>` only ever appears through [`Staging::commit`] (or
//!   [`Releases::import_local`], which stages and commits). By the time it is renamed into place every artifact
//!   has been re-hashed against the manifest it will be audited with, and the tree is read-only.
//! * `current` and `previous` are relative symlinks that are replaced with `rename(2)`, so a reader never sees a
//!   missing or half-written link. Reading a link validates it: a target that is not a plain, valid
//!   [`ReleaseId`] naming a real directory (an absolute path, `../x`, a symlinked release directory, a dangling
//!   link) is "no release", never a panic and never a path outside `releases/`.
//! * Every file read from the directory is opened without following symlinks and is size-bounded, and no path
//!   that goes through a symlinked directory is ever used for an artifact.
//!
//! Locking: [`Releases::lock`] is an advisory `flock` and is **taken by the caller** around every mutating call
//! (`commit`, `import_local`, `switch_current`, `rollback`, `set_status`, `prune`); none of them locks by
//! itself, so a caller that already holds the lock can call them without deadlocking against itself. Staging
//! directories carry their own private lock (see [`Releases::begin_staging`]) so that `prune` can tell a live
//! download from an abandoned one.

use crate::error::{ReleaseError, Result};
use crate::manifest::{self, Artifact, ArtifactKind, BINARIES, Manifest, ReleaseId};
use crate::verify::{Sha256Stream, verify_artifact_file};
use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where a release came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Verified against these key ids.
    Signed { keyids: Vec<String> },
    /// Imported from a build directory on this machine (never from the network).
    Local { dir: String },
}

/// `releases/<id>/meta.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseMeta {
    pub id: String,
    pub status: ReleaseStatus,
    pub installed_ms: u64,
    #[serde(default)]
    pub activated_ms: Option<u64>,
    pub source: Source,
    /// SHA-256 of the `release.json` that was verified at install time (signed releases). `reverify` compares the
    /// stored file with it, so a manifest rewritten after the fact cannot keep the "signed" label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    /// SHA-256 of the `release.json.sig` kept with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_sha256: Option<String>,
}

/// `<home>/releases`.
pub fn releases_root(home: &Path) -> PathBuf {
    home.join("releases")
}

/// `<home>/releases/current/bin` when installed mode is active (a `current` link that points at a release with
/// a `bin` directory); `None` in dev mode. sub-zero resolves `MLC_BIN_DIR` through this at every daemon start.
pub fn current_bin_dir(home: &Path) -> Option<PathBuf> {
    let releases = Releases::new(home);
    let id = releases.current()?;
    let bin = releases.bin_dir(&id);
    let is_dir = fs::symlink_metadata(&bin).map(|m| m.is_dir()).unwrap_or(false);
    // The returned path goes through the `current` link on purpose: it is the stable name.
    is_dir.then(|| releases.root().join("current").join("bin"))
}

/// Holds `releases/.lock` (flock) until dropped.
pub struct ReleaseLock {
    _file: File,
}

/// The releases directory of one data dir.
#[derive(Clone, Debug)]
pub struct Releases {
    root: PathBuf,
}

/// An in-progress download directory (`.staging-<id>-<pid>`). Dropping it without [`Staging::commit`] removes it.
pub struct Staging {
    id: ReleaseId,
    dir: PathBuf,
    /// Private lock on `<dir>/.staging.lock`, held while the staging lives so `prune` leaves it alone.
    _lock: Option<File>,
    /// Set once the directory has been renamed into `releases/`: nothing is left to clean up.
    done: bool,
}

/// `meta.json`, `release.json` and signature files are tiny; anything bigger is not ours.
const MAX_META_BYTES: u64 = 64 << 10;
/// A staging directory untouched for this long, and not locked, is abandoned.
const STALE_STAGING: Duration = Duration::from_secs(10 * 60);
/// How many of the newest installed releases [`Releases::prune`] keeps, besides `current` and `previous`.
pub const KEEP_RELEASES: usize = 3;
const STAGING_LOCK: &str = ".staging.lock";
/// File names that belong to the release itself; an artifact may not use them.
const RESERVED: [&str; 3] = ["release.json", "release.json.sig", "meta.json"];

// ───────────────────────────── small filesystem helpers ─────────────────────────────

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0)
}

fn other<T>(msg: impl Into<String>) -> Result<T> {
    Err(ReleaseError::Other(msg.into()))
}

/// Create `path` (and parents) with mode 0700 where it is created.
fn mkdir_private(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Read a regular file without following a symlink or blocking on a FIFO planted in its place (`O_NONBLOCK`:
/// `open(2)` of a FIFO with no writer would otherwise hang forever), refusing anything larger than `max`.
fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let md = file.metadata()?;
    if !md.is_file() {
        return other(format!("{} is not a regular file", path.display()));
    }
    if md.len() > max {
        return Err(ReleaseError::TooLarge { what: path.display().to_string(), size: md.len(), limit: max });
    }
    let mut buf = Vec::with_capacity(usize::try_from(md.len()).unwrap_or(0));
    // `take` bounds the read even if the file grows after the stat.
    file.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(ReleaseError::TooLarge { what: path.display().to_string(), size: buf.len() as u64, limit: max });
    }
    Ok(buf)
}

/// Create a new file (never overwriting), write `bytes`, fsync, then set `mode` exactly (umask-proof).
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    f.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn fsync_dir(path: &Path) {
    if let Ok(d) = File::open(path) {
        let _ = d.sync_all();
    }
}

/// Make every directory under (and including) `path` owner-writable so it can be removed. Symlinks are never
/// followed or chmod-ed.
fn make_writable_tree(path: &Path) {
    let Ok(md) = fs::symlink_metadata(path) else { return };
    if !md.is_dir() {
        return;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    if let Ok(rd) = fs::read_dir(path) {
        for e in rd.flatten() {
            make_writable_tree(&e.path());
        }
    }
}

/// Remove a file, symlink or whole tree (read-only trees included). A symlink is removed, never followed.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => {
            make_writable_tree(path);
            fs::remove_dir_all(path)
        }
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Take a non-blocking exclusive flock. `Ok(false)` when somebody else holds it.
fn try_flock(file: &File) -> std::io::Result<bool> {
    // SAFETY: `flock` on a valid, open file descriptor owned by `file`; no memory is shared.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(false) } else { Err(err) }
}

/// First 12 hex digits of a digest over every binary's `(name, sha256)`: the identity of a local build. It covers
/// all five binaries, so rebuilding only `malachite-ui` or `mlc` is a new release (keyed on `mlcd` alone it was not).
pub fn local_digest12<'a>(binaries: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut all: Vec<(&str, &str)> = binaries.collect();
    all.sort_unstable();
    let mut h = Sha256Stream::new();
    for (name, sha) in all {
        h.update(name.as_bytes());
        h.update(b"\0");
        h.update(sha.as_bytes());
        h.update(b"\n");
    }
    h.finish().get(..12).unwrap_or_default().to_owned()
}

/// Remove `com.apple.quarantine` from `path` (not following symlinks). Absence of the attribute and file
/// systems without extended attributes are not errors (§12).
fn strip_quarantine(path: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| ReleaseError::BadPath(format!("{path:?}")))?;
    let name = c"com.apple.quarantine";
    // `removexattr` needs write permission even when there is nothing to remove, and a read-only file (a release
    // file shared by a hard link with an installed release) refuses it with EACCES. Looking first needs only read
    // access: no attribute, nothing to do.
    #[cfg(target_os = "macos")]
    // SAFETY: both pointers are valid NUL-terminated strings; a null value buffer with size 0 only asks for the size.
    let present = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW) };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: as above.
    let present = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
    if present < 0 {
        let code = std::io::Error::last_os_error().raw_os_error();
        #[cfg(target_os = "macos")]
        let no_attr = libc::ENOATTR;
        #[cfg(not(target_os = "macos"))]
        let no_attr = libc::ENODATA;
        if matches!(code, Some(c) if c == no_attr || c == libc::ENOTSUP) {
            return Ok(());
        }
    }
    #[cfg(target_os = "macos")]
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::removexattr(c.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW) };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::removexattr(c.as_ptr(), name.as_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    #[cfg(target_os = "macos")]
    let no_attr = libc::ENOATTR;
    #[cfg(not(target_os = "macos"))]
    let no_attr = libc::ENODATA;
    match err.raw_os_error() {
        Some(code) if code == no_attr || code == libc::ENOTSUP => Ok(()),
        _ => Err(ReleaseError::Io(err)),
    }
}

fn strip_quarantine_tree(path: &Path) -> Result<()> {
    strip_quarantine(path)?;
    if fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
        for e in fs::read_dir(path)? {
            strip_quarantine_tree(&e?.path())?;
        }
    }
    Ok(())
}

/// Every proper directory prefix of the artifact paths (`bin/x` → `bin`), and the artifact paths themselves.
fn tree_shape(manifest: &Manifest) -> (HashSet<String>, HashSet<String>) {
    let mut files = HashSet::new();
    let mut dirs = HashSet::new();
    for a in &manifest.artifacts {
        files.insert(a.path.clone());
        let mut p = a.path.as_str();
        while let Some((parent, _)) = p.rsplit_once('/') {
            dirs.insert(parent.to_owned());
            p = parent;
        }
    }
    (files, dirs)
}

/// Delete everything under `dir` that the manifest does not list, so only verified bytes remain.
fn remove_extras(dir: &Path, prefix: &str, files: &HashSet<String>, dirs: &HashSet<String>) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let path = e.path();
        let md = fs::symlink_metadata(&path)?;
        if md.is_dir() {
            if dirs.contains(&rel) {
                remove_extras(&path, &rel, files, dirs)?;
            } else {
                remove_tree(&path)?;
            }
        } else if !(md.is_file() && files.contains(&rel)) {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// `base/rel` where no directory component along `rel` is a symlink (the final component is the caller's to
/// open with `O_NOFOLLOW`).
fn checked_join(base: &Path, rel: &str) -> Result<PathBuf> {
    manifest::check_artifact_path(rel)?;
    let mut cur = base.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        cur.push(part);
        if parts.peek().is_some() {
            let md = fs::symlink_metadata(&cur).map_err(|e| ReleaseError::BadPath(format!("{rel}: {e}")))?;
            if !md.is_dir() {
                return Err(ReleaseError::BadPath(format!("{rel}: {part:?} is not a plain directory (symlinks are refused)")));
            }
        }
    }
    Ok(cur)
}

/// Streams a file into `sha256`/size without following symlinks.
fn hash_input(path: &Path, name: &str) -> Result<(u64, String)> {
    let bad = |reason: String| ReleaseError::ArtifactMismatch { name: name.to_owned(), reason };
    let md = fs::symlink_metadata(path).map_err(|e| bad(format!("cannot stat {}: {e}", path.display())))?;
    if md.file_type().is_symlink() {
        return Err(bad(format!("{} is a symlink; a local release only takes regular files", path.display())));
    }
    if !md.is_file() {
        return Err(bad(format!("{} is not a regular file", path.display())));
    }
    let mut f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| bad(format!("cannot open {}: {e}", path.display())))?;
    let size = f.metadata().map_err(|e| bad(e.to_string()))?.len();
    if size > manifest::MAX_ARTIFACT_BYTES {
        return Err(ReleaseError::TooLarge { what: name.to_owned(), size, limit: manifest::MAX_ARTIFACT_BYTES });
    }
    let mut h = Sha256Stream::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut seen = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| bad(format!("read failed: {e}")))?;
        if n == 0 {
            break;
        }
        seen = seen.saturating_add(n as u64);
        if seen > size {
            return Err(bad("the file grew while it was being read".into()));
        }
        h.update(buf.get(..n).unwrap_or_default());
    }
    Ok((seen, h.finish()))
}

/// The mode a verified artifact gets after install: executable bit kept (binaries always), nothing writable.
fn final_mode(a: &Artifact) -> u32 {
    if a.kind == ArtifactKind::Binary || a.mode & 0o111 != 0 { 0o555 } else { 0o444 }
}

/// Temporarily makes a read-only release directory writable (to replace `meta.json`), restoring it on drop.
struct DirWritable {
    dir: PathBuf,
    mode: u32,
}

impl DirWritable {
    fn open(dir: &Path) -> Result<Self> {
        let mode = fs::symlink_metadata(dir)?.permissions().mode() & 0o7777;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
        Ok(Self { dir: dir.to_path_buf(), mode })
    }
}

impl Drop for DirWritable {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(self.mode));
    }
}

// ───────────────────────────────────── Staging ─────────────────────────────────────

impl Staging {
    pub fn id(&self) -> &ReleaseId {
        &self.id
    }
    /// Directory the artifacts are written into (their manifest `path`s are relative to it).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Re-verify every artifact of `manifest` in this directory (size + SHA-256, no symlinks), write
    /// `release.json`/`release.json.sig`/`meta.json`, set permissions (§4.1), strip `com.apple.quarantine`, and
    /// rename into `releases/<id>`. `source` records how it was verified. Never switches `current`.
    ///
    /// Refusals leave no release and no staging directory behind. If `releases/<id>` already exists with the
    /// same artifacts the existing release is returned (re-staging is idempotent); with different content it is
    /// an error and the installed release is untouched. For [`Source::Local`] pass an empty `sig_bytes`: a local
    /// release has no signature file; its staging id must be `<version>+dev<12 hex of the digest of every binary>`.
    /// Binaries end up `0o555`; assets `0o444`, or `0o555` when the manifest `mode` has an execute bit.
    /// The caller holds [`Releases::lock`].
    pub fn commit(mut self, releases: &Releases, manifest: &Manifest, manifest_bytes: &[u8], sig_bytes: &[u8], source: Source) -> Result<ReleaseInfo> {
        // `done` is set inside, by the rename; every other way out (including "already installed") lets Drop
        // remove the staging copy.
        self.commit_inner(releases, manifest, manifest_bytes, sig_bytes, source)
    }

    fn commit_inner(&mut self, releases: &Releases, manifest: &Manifest, manifest_bytes: &[u8], sig_bytes: &[u8], source: Source) -> Result<ReleaseInfo> {
        // 1. The bytes that will be kept for audit must be exactly the manifest that is being installed.
        let parsed = Manifest::parse(manifest_bytes)?;
        if &parsed != manifest {
            return other("the manifest bytes do not match the manifest being installed");
        }
        manifest.validate()?;
        match &source {
            Source::Signed { keyids } => {
                if sig_bytes.is_empty() || keyids.is_empty() {
                    return other("a signed release needs its signature file and the key ids that verified it");
                }
                // "Signed" is a label for bytes that were verified: the signature file must at least be one.
                if serde_json::from_slice::<crate::keys::SignatureFile>(sig_bytes).is_err() {
                    return other("a signed release needs a signature file in the release.json.sig format; this one is not");
                }
                if self.id != manifest.id()? {
                    return other(format!("staging {} does not match the manifest's release {}", self.id, manifest.id()?));
                }
            }
            Source::Local { .. } => {
                if !sig_bytes.is_empty() {
                    return other("a local release carries no signature file");
                }
                // `<version>+dev<12 hex of the digest of all binaries>` (see `import_local`).
                let expected = format!("{}+dev{}", manifest.version, local_digest12(manifest.binaries().map(|a| (a.name.as_str(), a.sha256.as_str()))));
                if self.id.as_str() != expected {
                    return other(format!("staging {} does not match the local release {expected} the manifest describes", self.id));
                }
            }
        }
        for a in &manifest.artifacts {
            let lower = a.path.to_ascii_lowercase();
            if RESERVED.contains(&lower.as_str()) {
                return Err(ReleaseError::BadPath(format!("{} collides with a file the release directory itself uses", a.path)));
            }
        }
        let own = fs::symlink_metadata(&self.dir)?;
        if !own.is_dir() || own.file_type().is_symlink() {
            return other("the staging directory is not a plain directory");
        }

        // 2. Only listed files may exist; then every one of them is re-hashed.
        let (files, dirs) = tree_shape(manifest);
        remove_extras(&self.dir, "", &files, &dirs)?;
        for a in &manifest.artifacts {
            let path = checked_join(&self.dir, &a.path)?;
            verify_artifact_file(&path, a, manifest)?;
        }

        // 3. Quarantine goes only after verification, and before anything is read-only (removing an extended
        //    attribute needs write access). The files written next are ours and never carry one.
        strip_quarantine_tree(&self.dir)?;

        // The audit trail.
        let installed_ms = now_ms();
        let signed = matches!(source, Source::Signed { .. });
        let meta = ReleaseMeta {
            id: self.id.to_string(),
            status: ReleaseStatus::Staged,
            installed_ms,
            activated_ms: None,
            source: source.clone(),
            manifest_sha256: signed.then(|| crate::verify::sha256_hex(manifest_bytes)),
            signature_sha256: signed.then(|| crate::verify::sha256_hex(sig_bytes)),
        };
        write_new(&self.dir.join("release.json"), manifest_bytes, 0o444)?;
        if !sig_bytes.is_empty() {
            write_new(&self.dir.join("release.json.sig"), sig_bytes, 0o444)?;
        }
        write_new(&self.dir.join("meta.json"), &serde_json::to_vec_pretty(&meta)?, 0o444)?;

        // 4. Only now, after verification: make everything read-only, directories last and deepest first.
        for a in &manifest.artifacts {
            let path = checked_join(&self.dir, &a.path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(final_mode(a)))?;
        }
        // Every directory here is an ancestor of a verified artifact, so none is a symlink (`checked_join`).
        let mut dir_list: Vec<&String> = dirs.iter().collect();
        dir_list.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
        for d in dir_list {
            fs::set_permissions(self.dir.join(d), fs::Permissions::from_mode(0o555))?;
        }
        fsync_dir(&self.dir);
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o555))?;

        // 5. Into place.
        let final_dir = releases.dir(&self.id);
        match fs::symlink_metadata(&final_dir) {
            Ok(_) => {
                // An installed copy that is intact is kept (re-staging is idempotent). One that is damaged or
                // unreadable can never be activated, and installing the same release again must repair it: it is
                // replaced by the verified copy staged here. Different content under the same id is refused only
                // when the installed copy is itself intact (a real conflict, not bit rot).
                let intact = releases.load_release(&self.id).ok().filter(|_| releases.reverify(&self.id).is_ok());
                if let Some((existing_meta, existing)) = intact {
                    let same = existing.artifacts == manifest.artifacts && existing.version == manifest.version && existing.commit == manifest.commit;
                    if !same {
                        return other(format!("release {} is already installed with different content; refusing to replace it", self.id));
                    }
                    // Same bytes: keep what is installed (its status and history), drop the staging copy.
                    let (cur, prev) = (releases.current(), releases.previous());
                    return Ok(releases.info(&existing_meta, &existing, cur.as_ref(), prev.as_ref()));
                }
                tracing::warn!(release = %self.id, "the installed copy does not match its manifest; replacing it with the verified one");
                releases.remove(&self.id)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::rename(&self.dir, &final_dir)?;
        self.done = true;
        fsync_dir(releases.root());
        let (cur, prev) = (releases.current(), releases.previous());
        Ok(releases.info(&meta, manifest, cur.as_ref(), prev.as_ref()))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.done {
            let _ = remove_tree(&self.dir);
        }
    }
}

// ───────────────────────────────────── Releases ─────────────────────────────────────

impl Releases {
    pub fn new(home: &Path) -> Self {
        Self { root: releases_root(home) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `releases/<id>`.
    pub fn dir(&self, id: &ReleaseId) -> PathBuf {
        self.root.join(id.as_str())
    }

    /// `releases/<id>/bin`.
    pub fn bin_dir(&self, id: &ReleaseId) -> PathBuf {
        self.dir(id).join("bin")
    }

    /// Take the exclusive lock; `Locked` if another process holds it.
    pub fn lock(&self) -> Result<ReleaseLock> {
        mkdir_private(&self.root)?;
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(self.root.join(".lock"))?;
        if try_flock(&file)? { Ok(ReleaseLock { _file: file }) } else { Err(ReleaseError::Locked) }
    }

    /// The id `current` points to (installed mode), if any.
    pub fn current(&self) -> Option<ReleaseId> {
        self.link_target("current")
    }

    pub fn previous(&self) -> Option<ReleaseId> {
        self.link_target("previous")
    }

    /// The release a link names, only if the link is a plain relative id and that is a real directory.
    fn link_target(&self, name: &str) -> Option<ReleaseId> {
        let target = fs::read_link(self.root.join(name)).ok()?;
        let id = ReleaseId::parse(target.to_str()?).ok()?;
        fs::symlink_metadata(self.dir(&id)).ok()?.is_dir().then_some(id)
    }

    /// `releases/<id>` if it is a real directory (not a symlink).
    fn dir_checked(&self, id: &ReleaseId) -> Result<PathBuf> {
        let dir = self.dir(id);
        match fs::symlink_metadata(&dir) {
            Ok(md) if md.is_dir() => Ok(dir),
            Ok(_) => Err(ReleaseError::BadPath(format!("{} is not a plain directory", dir.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ReleaseError::NotFound(id.to_string())),
            Err(e) => Err(e.into()),
        }
    }

    fn load_release(&self, id: &ReleaseId) -> Result<(ReleaseMeta, Manifest)> {
        let dir = self.dir_checked(id)?;
        let meta: ReleaseMeta = serde_json::from_slice(&read_bounded(&dir.join("meta.json"), MAX_META_BYTES)?)?;
        if meta.id != id.as_str() {
            return other(format!("meta.json of {id} says it is {}", meta.id));
        }
        let manifest = Manifest::parse(&read_bounded(&dir.join("release.json"), manifest::MAX_MANIFEST_BYTES as u64)?)?;
        Ok((meta, manifest))
    }

    fn info(&self, meta: &ReleaseMeta, m: &Manifest, current: Option<&ReleaseId>, previous: Option<&ReleaseId>) -> ReleaseInfo {
        ReleaseInfo {
            id: meta.id.clone(),
            version: m.version.clone(),
            commit: m.commit.clone(),
            channel: m.channel.clone(),
            status: meta.status,
            active: current.is_some_and(|c| c.as_str() == meta.id),
            previous: previous.is_some_and(|p| p.as_str() == meta.id),
            installed_ms: meta.installed_ms,
            activated_ms: meta.activated_ms,
            api: m.api,
            store_schema: m.store_schema,
            signed: matches!(meta.source, Source::Signed { .. }),
            signed_by: match &meta.source {
                Source::Signed { keyids } => keyids.clone(),
                _ => Vec::new(),
            },
            subzero_differs: false,
        }
    }

    /// Ids of the plain directories that look like releases (junk, `.staging-*` and links are skipped).
    fn release_ids(&self) -> Result<Vec<ReleaseId>> {
        let rd = match fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = Vec::new();
        for e in rd {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let Ok(id) = ReleaseId::parse(name) else { continue };
            if fs::symlink_metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Installed releases, newest first, with `active`/`previous` flags set. A release whose metadata is
    /// unreadable is skipped (and logged), never fatal.
    pub fn list(&self) -> Result<Vec<ReleaseInfo>> {
        let (cur, prev) = (self.current(), self.previous());
        let mut out = Vec::new();
        for id in self.release_ids()? {
            match self.load_release(&id) {
                Ok((meta, m)) => out.push(self.info(&meta, &m, cur.as_ref(), prev.as_ref())),
                Err(e) => tracing::warn!(release = %id, error = %e, "skipping an unreadable release"),
            }
        }
        out.sort_by(|a, b| b.installed_ms.cmp(&a.installed_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(out)
    }

    pub fn get(&self, id: &ReleaseId) -> Result<ReleaseInfo> {
        let (meta, m) = self.load_release(id)?;
        Ok(self.info(&meta, &m, self.current().as_ref(), self.previous().as_ref()))
    }

    /// Create a fresh staging directory (removing a stale one of the same id). The directory is
    /// `.staging-<id>-<pid>`, mode 0700, and holds a private lock file while the [`Staging`] lives; a live
    /// staging of the same name in another handle is refused with `Locked` instead of being wiped.
    pub fn begin_staging(&self, id: &ReleaseId) -> Result<Staging> {
        mkdir_private(&self.root)?;
        let dir = self.root.join(format!(".staging-{id}-{}", std::process::id()));
        match fs::symlink_metadata(&dir) {
            Ok(md) => {
                if md.is_dir() && !md.file_type().is_symlink() {
                    make_writable_tree(&dir);
                    if let Ok(f) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(STAGING_LOCK))
                        && !try_flock(&f)?
                    {
                        return Err(ReleaseError::Locked);
                    }
                }
                remove_tree(&dir)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let lock = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(dir.join(STAGING_LOCK))?;
        try_flock(&lock)?;
        Ok(Staging { id: id.clone(), dir, _lock: Some(lock), done: false })
    }

    /// Import a local build directory (`mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero`) as an **unsigned
    /// local release** (`Source::Local`), id `<version>+dev<12 hex of the digest of every binary>`; versions come from the
    /// embedded identities (`mlc_protocol::build::read_embedded`). Never reachable from the network.
    ///
    /// The version, api levels and commit come from `mlcd`'s embedded identity. Without one the version falls
    /// back to this crate's and the manifest `notes` say so. The manifest's `commit` is the embedded git commit
    /// when it has the shape a commit must have, otherwise the 12 hex digits of the digest, so a health check
    /// comparing `commit` with the running daemon's build works for local releases too. `store_schema` is 0
    /// (unknown): the binaries do not embed it. Every input must be a regular file, never a symlink. The caller
    /// holds [`Releases::lock`].
    pub fn import_local(&self, bin_dir: &Path) -> Result<ReleaseInfo> {
        let mut inputs: Vec<(&str, PathBuf, u64, String)> = Vec::new();
        for name in BINARIES {
            let path = bin_dir.join(name);
            let (size, sha) = hash_input(&path, name)?;
            inputs.push((name, path, size, sha));
        }
        let mlcd = inputs.iter().find(|i| i.0 == "mlcd").map(|i| (i.1.clone(), i.3.clone()));
        let (mlcd_path, _mlcd_sha) = mlcd.ok_or_else(|| ReleaseError::Other("mlcd is missing".into()))?;
        let digest12 = local_digest12(inputs.iter().map(|i| (i.0, i.3.as_str())));

        let embedded = mlc_protocol::build::read_embedded(&mlcd_path);
        let fallback_version = env!("CARGO_PKG_VERSION");
        let (version, mut notes) = match embedded.as_ref().map(|e| e.version.as_str()) {
            Some(v) if semver::Version::parse(v).is_ok() => (v.to_owned(), String::new()),
            Some(v) => (fallback_version.to_owned(), format!("mlcd embeds an invalid version {v:?}; using this tool's version {fallback_version}. ")),
            None => (fallback_version.to_owned(), format!("mlcd carries no embedded build identity; using this tool's version {fallback_version}. ")),
        };
        let commit = embedded
            .as_ref()
            .map(|e| e.commit.as_str())
            .filter(|c| (7..=40).contains(&c.len()) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .map(str::to_owned)
            .unwrap_or_else(|| digest12.clone());
        let dir_str = fs::canonicalize(bin_dir).unwrap_or_else(|_| bin_dir.to_path_buf()).to_string_lossy().into_owned();
        notes.push_str(&format!("Local development build imported from {dir_str}. Not signed."));

        let artifacts = inputs
            .iter()
            .map(|(name, _, size, sha)| Artifact { name: (*name).to_owned(), kind: ArtifactKind::Binary, path: format!("bin/{name}"), size: *size, sha256: sha.clone(), mode: 0o755, url: None })
            .collect();
        let now = now_ms();
        let m = Manifest {
            format: manifest::FORMAT,
            product: manifest::PRODUCT.into(),
            channel: "dev".into(),
            platform: manifest::current_platform(),
            version: version.clone(),
            commit,
            published_ms: now,
            expires_ms: now.saturating_add(10 * 365 * 24 * 3600 * 1000),
            api: embedded.as_ref().map(|e| e.api).unwrap_or(mlc_protocol::build::API_LEVEL),
            min_peer_api: embedded.as_ref().map(|e| e.min_peer_api).unwrap_or(mlc_protocol::build::MIN_PEER_API),
            store_schema: 0,
            min_updater: None,
            notes,
            artifacts,
        };
        m.validate()?;
        let id = ReleaseId::parse(&format!("{version}+dev{digest12}"))?;

        // Already imported with the very same bytes *and still intact*: nothing to do. A damaged copy falls through:
        // `commit` replaces it with the fresh, verified one, so importing again repairs a release.
        if let Ok((_, existing)) = self.load_release(&id)
            && existing.artifacts == m.artifacts
            && self.reverify(&id).is_ok()
        {
            return self.get(&id);
        }

        let staging = self.begin_staging(&id)?;
        fs::DirBuilder::new().mode(0o700).create(staging.dir().join("bin"))?;
        for (name, src, _, _) in &inputs {
            let dest = checked_join(staging.dir(), &format!("bin/{name}"))?;
            let mut from = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src)?;
            let mut to = OpenOptions::new().write(true).create_new(true).mode(0o700).open(&dest)?;
            std::io::copy(&mut from, &mut to)?;
            to.sync_all()?;
        }
        let bytes = serde_json::to_vec_pretty(&m)?;
        staging.commit(self, &m, &bytes, &[], Source::Local { dir: dir_str })
    }

    /// Re-hash every file of release `id` against its own `release.json` (size + SHA-256, no symlinks).
    pub fn reverify(&self, id: &ReleaseId) -> Result<()> {
        let dir = self.dir_checked(id)?;
        let manifest_bytes = read_bounded(&dir.join("release.json"), manifest::MAX_MANIFEST_BYTES as u64)?;
        let manifest = Manifest::parse(&manifest_bytes)?;
        // A release that claims a signature must still hold the manifest and signature file that were verified
        // when it was installed: otherwise a binary could be swapped, `release.json` rewritten to match, and the
        // release would keep reading "signed by <key>".
        let meta: ReleaseMeta = serde_json::from_slice(&read_bounded(&dir.join("meta.json"), MAX_META_BYTES)?)?;
        if matches!(meta.source, Source::Signed { .. }) {
            if let Some(expected) = &meta.manifest_sha256
                && crate::verify::sha256_hex(&manifest_bytes) != *expected
            {
                return other(format!("release {id}: release.json is not the manifest that was signed and installed; the release is no longer trusted"));
            }
            if let Some(expected) = &meta.signature_sha256 {
                let sig = read_bounded(&dir.join("release.json.sig"), manifest::MAX_SIGNATURE_BYTES as u64)?;
                if crate::verify::sha256_hex(&sig) != *expected {
                    return other(format!("release {id}: release.json.sig is not the signature file that was verified and installed; the release is no longer trusted"));
                }
            }
        }
        for a in &manifest.artifacts {
            let path = checked_join(&dir, &a.path)?;
            verify_artifact_file(&path, a, &manifest)?;
        }
        Ok(())
    }

    /// `id` is what `current` or `previous` names: running, or the way back. Such a release is never removed.
    pub fn in_use(&self, id: &ReleaseId) -> bool {
        self.current().as_ref() == Some(id) || self.previous().as_ref() == Some(id)
    }

    /// Delete the installed release `id` (a damaged one, or one nobody wants): renamed to `.removing-*` first, so a
    /// half-deleted tree is never listed as a release. Refused for `current` and `previous`. A release that is
    /// not there is not an error. The caller holds [`Releases::lock`].
    pub fn remove(&self, id: &ReleaseId) -> Result<()> {
        if self.in_use(id) {
            return other(format!("release {id} is the current or the previous release; it is not removed while it may be in use"));
        }
        let dir = self.dir(id);
        match fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let gone = self.root.join(format!(".removing-{id}-{}", std::process::id()));
        let _ = remove_tree(&gone);
        fs::rename(&dir, &gone)?;
        fsync_dir(&self.root);
        remove_tree(&gone)?;
        Ok(())
    }

    /// Replace the symlink `root/<name>` with one pointing at `id`, atomically (tmp symlink + `rename(2)`).
    fn set_link(&self, name: &str, id: &ReleaseId) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let tmp = self.root.join(format!(".{name}.tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(id.as_str(), &tmp)?;
        if let Err(e) = fs::rename(&tmp, self.root.join(name)) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        fsync_dir(&self.root);
        Ok(())
    }

    /// Atomically point `current` at `id` (tmp symlink + rename) and `previous` at the old `current`; the caller
    /// holds [`Releases::lock`]. Returns the previous id.
    ///
    /// `previous` moves first: a crash between the two renames leaves both links on the old release (rollback
    /// then refuses, visibly) instead of a `previous` that names the wrong release.
    pub fn switch_current(&self, id: &ReleaseId) -> Result<Option<ReleaseId>> {
        self.load_release(id)?;
        let old = self.current();
        if old.as_ref() == Some(id) {
            return Ok(self.previous());
        }
        if let Some(old) = &old {
            self.set_link("previous", old)?;
        }
        self.set_link("current", id)?;
        Ok(old)
    }

    /// Put `current` and `previous` back exactly as they were (`None`: no such link). For undoing a switch whose
    /// follow-up failed: [`Releases::switch_current`] would move `previous` again. The caller holds
    /// [`Releases::lock`]. `previous` goes first, like in `switch_current`.
    pub fn restore_links(&self, current: Option<&ReleaseId>, previous: Option<&ReleaseId>) -> Result<()> {
        for (name, id) in [("previous", previous), ("current", current)] {
            match id {
                Some(id) => self.set_link(name, id)?,
                None => {
                    let link = self.root.join(name);
                    if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
                        fs::remove_file(&link)?;
                        fsync_dir(&self.root);
                    }
                }
            }
        }
        Ok(())
    }

    /// Point `current` back at `previous`; returns `(from, to)`. The two links swap, so a second rollback goes
    /// forward again. Statuses are the caller's to set.
    pub fn rollback(&self) -> Result<(ReleaseId, ReleaseId)> {
        let Some(to) = self.previous() else {
            return other("there is no previous release to go back to");
        };
        let Some(from) = self.current() else {
            return other("there is no current release to roll back from");
        };
        if from == to {
            return other("the previous release is the current one; there is nothing to go back to");
        }
        self.load_release(&to)?;
        // Losing the pointer to the release being left is the lesser evil if we crash in between.
        self.set_link("current", &to)?;
        self.set_link("previous", &from)?;
        Ok((from, to))
    }

    /// Rewrite `meta.json` atomically. `Active` records `activated_ms`. The caller holds [`Releases::lock`].
    pub fn set_status(&self, id: &ReleaseId, status: ReleaseStatus) -> Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let (mut meta, _) = self.load_release(id)?;
        meta.status = status;
        if status == ReleaseStatus::Active {
            meta.activated_ms = Some(now_ms());
        }
        let dir = self.dir_checked(id)?;
        let bytes = serde_json::to_vec_pretty(&meta)?;
        // The release directory is read-only (§4.1): open it for the duration of the swap only.
        let _writable = DirWritable::open(&dir)?;
        let tmp = dir.join(format!(".meta.json.tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_file(&tmp);
        write_new(&tmp, &bytes, 0o444)?;
        if let Err(e) = fs::rename(&tmp, dir.join("meta.json")) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        fsync_dir(&dir);
        Ok(())
    }

    /// Delete releases beyond the newest `keep` that are neither current nor previous, and stale staging
    /// directories (older than 10 minutes and not locked). Returns how many directories were removed (releases
    /// and staging directories). A release whose metadata cannot be read is left alone: we do not delete what we
    /// do not understand. The caller holds [`Releases::lock`].
    pub fn prune(&self, keep: usize) -> Result<u32> {
        let mut removed = 0u32;
        for id in self.old(keep)? {
            self.remove(&id)?;
            removed = removed.saturating_add(1);
        }

        Ok(removed.saturating_add(self.prune_staging()?))
    }

    /// The releases [`Releases::prune`] removes.
    pub fn old(&self, keep: usize) -> Result<Vec<ReleaseId>> {
        let (cur, prev) = (self.current(), self.previous());
        let mut all: Vec<(u64, ReleaseId)> = Vec::new();
        for id in self.release_ids()? {
            match self.load_release(&id) {
                Ok((meta, _)) => all.push((meta.installed_ms, id)),
                Err(e) => tracing::warn!(release = %id, error = %e, "prune: leaving an unreadable release alone"),
            }
        }
        all.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        Ok(all.into_iter().skip(keep).map(|(_, id)| id).filter(|id| Some(id) != cur.as_ref() && Some(id) != prev.as_ref()).collect())
    }

    /// The staging half of [`Releases::prune`]: temporary links of an interrupted switch, `.staging-*` directories older than 10 minutes that nobody holds
    /// the lock of (a killed daemon's half download: the name carries its pid, so no later process ever reuses
    /// it), and `.removing-*` leftovers of a crash mid-removal. Returns how many were removed. The caller holds
    /// [`Releases::lock`].
    pub fn prune_staging(&self) -> Result<u32> {
        let mut removed = 0u32;
        let rd = match fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
            Err(e) => return Err(e.into()),
        };
        for e in rd {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = e.path();
            if name.starts_with(".removing-") {
                // Left behind by a crash mid-prune; we hold the lock, so nobody else is removing it.
                let _ = remove_tree(&path);
                continue;
            }
            if is_switch_leftover(name) {
                // `.current.tmp-<pid>-<n>` / `.previous.tmp-<pid>-<n>`: a switch killed between the temporary
                // symlink and its rename. Links are only created under the lock, which we hold.
                if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                    let _ = fs::remove_file(&path);
                    removed = removed.saturating_add(1);
                }
                continue;
            }
            if !name.starts_with(".staging-") {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            if !md.is_dir() {
                continue;
            }
            let age = md.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok());
            if !age.is_some_and(|a| a > STALE_STAGING) {
                continue;
            }
            make_writable_tree(&path);
            if let Ok(f) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(path.join(STAGING_LOCK))
                && !matches!(try_flock(&f), Ok(true))
            {
                continue; // a live download holds it
            }
            if remove_tree(&path).is_ok() {
                removed = removed.saturating_add(1);
            }
        }
        Ok(removed)
    }
}

/// A temporary link of [`Releases::set_link`] that a crash left behind.
fn is_switch_leftover(name: &str) -> bool { name.starts_with(".current.tmp-") || name.starts_with(".previous.tmp-") }
