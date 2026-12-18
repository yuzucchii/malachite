//! Persistent updater state: `$MLC_HOME/updates/state.json` (docs/specs/updates.md §5.6, §8).
//! **Owner: work package A.** The data type is final.
//!
//! This file is the anti-rollback memory: the highest version ever accepted per channel. Two rules follow from
//! that and are enforced here, not left to callers:
//!
//! * **Never silently reset.** A missing file is the empty state (a fresh install); a file that exists but
//!   cannot be used (corrupt JSON, a version that does not parse, a symlink, too large, written by a newer
//!   format) is an error naming the file. Treating it as empty would let an attacker (or a bug) reopen the
//!   rollback window by damaging one file.
//! * **Never lower.** [`UpdateState::save`] takes an exclusive lock, re-reads the file, and keeps the higher of
//!   the two `highest_seen` (and `keys_serial`) values per channel, so two processes (mlcd and the CLI) that
//!   loaded the same old state cannot overwrite each other's progress with a stale lower floor.
//!   Consequence: the floor cannot be lowered through this API; to reset it by hand, edit or delete the file.
//!
//! Writes are atomic (temp file in the same directory, `fsync`, `rename`) and private (`updates/` is 0700, the
//! files 0600).

use crate::error::{ReleaseError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The `format` written to `state.json`.
pub const STATE_FORMAT: u32 = 1;
const MAX_STATE_BYTES: u64 = 1 << 20;
const STATE_FILE: &str = "state.json";
const LOCK_FILE: &str = ".state.lock";
/// How long `save` waits for another saver (which holds the lock for a few milliseconds).
const LOCK_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    #[serde(default)]
    pub format: u32,
    /// Highest manifest version ever accepted, per channel (anti-rollback).
    #[serde(default)]
    pub highest_seen: BTreeMap<String, String>,
    /// Serial of the rotated key set stored in `trusted-keys.json`.
    #[serde(default)]
    pub keys_serial: u64,
    #[serde(default)]
    pub last_check_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// The release staged and waiting for `UpdateApply`.
    #[serde(default)]
    pub staged: Option<String>,
    /// Version the user was last told about (so a release is announced once).
    #[serde(default)]
    pub notified: Option<String>,
}

/// `<home>/updates`.
pub fn updates_dir(home: &Path) -> PathBuf {
    home.join("updates")
}

/// `<home>/updates/state.json`.
pub fn state_path(home: &Path) -> PathBuf {
    updates_dir(home).join(STATE_FILE)
}

fn bad_state(path: &Path, reason: impl Into<String>) -> ReleaseError {
    ReleaseError::BadState { path: path.display().to_string(), reason: reason.into() }
}

/// Every rule a state file must satisfy; used when reading and before writing.
fn check_state(path: &Path, state: &UpdateState) -> Result<()> {
    if state.format > STATE_FORMAT {
        return Err(bad_state(path, format!("format {} was written by a newer Malachite (this one reads up to {STATE_FORMAT})", state.format)));
    }
    for (channel, version) in &state.highest_seen {
        // An unparsable floor would read back as "nothing seen yet".
        if semver::Version::parse(version).is_err() {
            return Err(bad_state(path, format!("highest_seen for channel {channel:?} is {version:?}, which is not a version")));
        }
    }
    Ok(())
}

/// The state in `path`: `None` if there is no such file, an error for anything else that is not a good state.
fn read_state(path: &Path) -> Result<Option<UpdateState>> {
    // No symlinks (a planted link must not redirect the anti-rollback memory) and no blocking on a FIFO.
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(bad_state(path, "it is a symbolic link")),
        Err(e) => return Err(bad_state(path, format!("cannot be opened: {e}"))),
    };
    let meta = file.metadata().map_err(|e| bad_state(path, format!("cannot be inspected: {e}")))?;
    if !meta.is_file() {
        return Err(bad_state(path, "it is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| bad_state(path, format!("cannot be read: {e}")))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_STATE_BYTES {
        return Err(bad_state(path, format!("it is larger than {MAX_STATE_BYTES} bytes")));
    }
    if !crate::manifest::is_json_object(&bytes) {
        return Err(bad_state(path, "it is not a JSON object"));
    }
    let state: UpdateState = serde_json::from_slice(&bytes).map_err(|e| bad_state(path, format!("it is not valid JSON state: {e}")))?;
    check_state(path, &state)?;
    Ok(Some(state))
}

/// `updates/` exists, is a real directory (not a link) and is private.
fn ensure_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {
            if meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Ok(meta) if meta.file_type().is_symlink() => Err(bad_state(dir, "the updates directory is a symbolic link")),
        Ok(_) => Err(bad_state(dir, "the updates directory is not a directory")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Exclusive lock on `updates/.state.lock`, released when dropped (the descriptor closes).
struct SaveLock {
    _file: std::fs::File,
}

impl SaveLock {
    fn acquire(dir: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(LOCK_FILE))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(ReleaseError::Locked);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }
}

/// Write `bytes` to `path` atomically: a fresh 0600 file in the same directory, `fsync`, `rename`.
fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(".{STATE_FILE}.tmp-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
        // The umask may only remove bits; make the mode exact anyway.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    // Make the rename itself durable. Best effort: not every filesystem can fsync a directory.
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

impl UpdateState {
    /// Read `updates/state.json` (a missing file is the empty state; a corrupt one is an error that names the
    /// file, never silently reset: that would reopen the rollback window).
    pub fn load(home: &Path) -> Result<Self> {
        Ok(read_state(&state_path(home))?.unwrap_or(UpdateState { format: STATE_FORMAT, ..UpdateState::default() }))
    }

    /// Atomic write (tmp + fsync + rename) with mode 0600. Under an exclusive lock it keeps the higher of this
    /// state's and the file's `highest_seen` per channel (and of `keys_serial`), so a stale writer cannot lower
    /// the floor; it refuses (rather than overwrites) a state file that exists but is unusable.
    pub fn save(&self, home: &Path) -> Result<()> {
        let dir = updates_dir(home);
        let path = state_path(home);
        ensure_dir(&dir)?;
        let _lock = SaveLock::acquire(&dir)?;
        let mut out = self.clone();
        out.format = STATE_FORMAT;
        check_state(&path, &out)?;
        if let Some(on_disk) = read_state(&path)? {
            for (channel, version) in &on_disk.highest_seen {
                if let Ok(version) = semver::Version::parse(version) {
                    out.record_seen(channel, &version);
                }
            }
            out.keys_serial = out.keys_serial.max(on_disk.keys_serial);
        }
        let mut bytes = serde_json::to_vec_pretty(&out)?;
        bytes.push(b'\n');
        write_atomic(&dir, &path, &bytes)
    }

    pub fn highest_seen(&self, channel: &str) -> Option<semver::Version> {
        self.highest_seen.get(channel).and_then(|v| semver::Version::parse(v).ok())
    }

    /// Raise (never lower) the highest seen version of `channel`.
    pub fn record_seen(&mut self, channel: &str, version: &semver::Version) {
        let higher = self.highest_seen(channel).is_none_or(|h| version.cmp_precedence(&h) == std::cmp::Ordering::Greater);
        if higher {
            self.highest_seen.insert(channel.to_owned(), version.to_string());
        }
    }
}
