//! Snapshot of the database before a migration (docs/specs/updates.md §7.5).
//!
//! Guarantees:
//! * An EXISTING database (`user_version` in `1..SCHEMA_VERSION`) is copied with `VACUUM INTO` to
//!   `<db dir>/backups/malachite-v<old>-<unix ms>.db` (file 0600, directory 0700) before the first
//!   migration step runs. A fresh database (version 0) and an up-to-date one take no snapshot and
//!   leave nothing behind, not even the directory.
//! * If the snapshot cannot be taken the open fails with an error that names the cause, and the
//!   database file has not been written to (the caller runs this before it changes any pragma).
//! * The newest [`KEEP`] snapshots are kept. Only files named exactly like a snapshot are pruned.
//! * `last-migration.json` is written atomically right after the snapshot and BEFORE the first step
//!   (marked `pending`), and again when the whole migration committed. So its presence means "this
//!   database was, or was being, migrated from `from` and `backup` holds the previous state": a
//!   migration that fails after its first step has left the database at an intermediate version that no
//!   older release can open, and the rollback in sub-zero still finds the snapshot to restore.
//! * A migration that keeps failing takes ONE snapshot, not one per attempt: while a recent `pending`
//!   marker covers the database's version and its snapshot still exists, the next attempt reuses it (a
//!   new snapshot would be of a half-migrated database and would replace the good one in the marker).
//!   Old snapshots are pruned before a new one is added, so repeated failures cannot fill the disk.
//! * Concurrent openers (threads or processes) serialise on an advisory lock file in `backups/`, and
//!   re-read the version under it: exactly one of them snapshots and migrates, the others find the
//!   work done. The lock is taken only when a migration is pending.
//!
//! The snapshot is taken from the writer connection, outside the per-step IMMEDIATE transactions of
//! [`crate::schema::migrate`], whose semantics are unchanged.

use crate::error::{Result, StoreError};
use crate::schema::{self, SCHEMA_VERSION};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Snapshots kept after a migration.
pub const KEEP: usize = 3;
/// Name of the directory (next to the database file) that holds snapshots.
pub const BACKUPS_DIR: &str = "backups";
/// Name of the marker file inside [`BACKUPS_DIR`].
pub const LAST_MIGRATION_FILE: &str = "last-migration.json";
/// Set to `1` to skip the snapshot (tests, emergencies). A warning is logged.
pub const SKIP_ENV: &str = "MLC_SKIP_MIGRATION_BACKUP";

const LOCK_FILE: &str = ".migrate.lock";
const TMP_SNAPSHOT: &str = ".snapshot.tmp";
const TMP_MARKER: &str = ".last-migration.json.tmp";
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
/// A `pending` marker older than this is not resumed: the database may have been used since.
const RESUME_WINDOW_MS: u64 = 60 * 60 * 1000;

/// Content of `<db dir>/backups/last-migration.json`.
///
/// This is an on-disk format shared with sub-zero, which reads it with plain `std` (a tiny JSON
/// scan, no dependency on this crate): keep the four field names and types stable, only add fields.
/// It exists iff a migration committed on a database that had data; `ms` is the unix time in
/// milliseconds at which the migration finished, `backup` the absolute path of the snapshot taken
/// before it (schema version `from`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastMigration {
    pub from: u32,
    pub to: u32,
    pub backup: String,
    pub ms: u64,
}

/// Read `<dir>/backups/last-migration.json`, where `dir` is the directory that holds the database
/// file (`$MLC_HOME`). `None` if it is missing or unreadable or malformed (never panics, never errors).
pub fn read_last_migration(dir: &Path) -> Option<LastMigration> {
    let path = dir.join(BACKUPS_DIR).join(LAST_MIGRATION_FILE);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    serde_json::from_slice(&std::fs::read(&path).ok()?).ok()
}

/// What is on disk: [`LastMigration`] plus `pending`. Readers that only know the four stable fields ignore it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct MarkerFile {
    from: u32,
    to: u32,
    backup: String,
    ms: u64,
    /// The migration was started and has not committed completely (yet).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pending: bool,
}

fn read_marker_file(dir: &Path) -> Option<MarkerFile> {
    let path = dir.join(LAST_MIGRATION_FILE);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    serde_json::from_slice(&std::fs::read(&path).ok()?).ok()
}

/// A snapshot has been taken (or deliberately skipped) and the migration may run; call
/// [`Pending::finish`] once it committed. Holds the cross-opener lock until dropped.
pub(crate) struct Pending {
    from: u32,
    backup: PathBuf,
    dir: PathBuf,
    _lock: File,
}

/// Decide whether `conn`'s database needs a snapshot and take it. Call before changing any pragma
/// of the database and before [`schema::migrate`]. `None` means: nothing to do for the backup system.
pub(crate) fn prepare(conn: &Connection, db_path: &Path) -> Result<Option<Pending>> {
    let seen = schema::user_version(conn)?;
    if !needs_backup(seen) {
        return Ok(None);
    }
    if std::env::var(SKIP_ENV).is_ok_and(|v| v == "1") {
        tracing::warn!(from = seen, "{SKIP_ENV}=1: migrating without a database backup");
        return Ok(None);
    }
    let from = seen;
    let ctx = |what: &str| format!("cannot back up the database before migrating it from schema v{from} to v{SCHEMA_VERSION} ({what})");

    let dir = backups_dir(db_path).map_err(|e| failure(&ctx("resolving the backups directory"), e))?;
    create_private_dir(&dir).map_err(|e| failure(&ctx(&format!("creating {}", dir.display())), e))?;
    let lock = take_lock(&dir).map_err(|e| failure(&ctx(&format!("locking {}", dir.display())), e))?;

    // Someone else may have migrated while we waited for the lock.
    let seen = schema::user_version(conn)?;
    if !needs_backup(seen) {
        return Ok(None);
    }
    let now = now_ms();

    // An earlier attempt started this very migration and did not finish it (a step failed, mlcd was killed
    // while it migrated a big database): its snapshot is the state before ANY step ran. Keep it.
    if let Some(m) = read_marker_file(&dir)
        && m.pending
        && m.from <= seen
        && seen < m.to
        && now.saturating_sub(m.ms) <= RESUME_WINDOW_MS
        && std::fs::symlink_metadata(&m.backup).is_ok_and(|md| md.is_file() && md.len() > 0)
    {
        let backup = PathBuf::from(&m.backup);
        tracing::info!(from = m.from, seen, backup = %backup.display(), "resuming an unfinished migration with its earlier snapshot");
        let marker = MarkerFile { to: SCHEMA_VERSION, ms: now, pending: true, ..m.clone() };
        write_marker(&dir, &marker).map_err(|e| failure(&ctx("writing the migration marker"), e))?;
        return Ok(Some(Pending { from: m.from, backup, dir, _lock: lock }));
    }

    // Make room first: a snapshot is a full copy of the database.
    let referenced = read_marker_file(&dir).map(|m| PathBuf::from(m.backup));
    prune(&dir, referenced.as_deref(), KEEP.saturating_sub(1));
    let from = seen;
    let backup = dir.join(format!("malachite-v{from}-{now}.db"));
    snapshot(conn, &dir, &backup).map_err(|e| failure(&ctx(&format!("writing {}", backup.display())), e))?;
    tracing::info!(from, backup = %backup.display(), "took a database snapshot before migrating");
    // Before the first step: whatever the steps do from here, rollback knows which snapshot belongs to them.
    let marker = MarkerFile { from, to: SCHEMA_VERSION, backup: backup.to_string_lossy().into_owned(), ms: now, pending: true };
    if let Err(e) = write_marker(&dir, &marker) {
        let _ = std::fs::remove_file(&backup);
        return Err(failure(&ctx("writing the migration marker"), e));
    }
    Ok(Some(Pending { from, backup, dir, _lock: lock }))
}

impl Pending {
    /// The migration committed: write `last-migration.json` and prune old snapshots. Failures only
    /// warn: the database is already migrated and a daemon that refuses to start would be worse.
    pub(crate) fn finish(self) {
        let marker = MarkerFile {
            from: self.from,
            to: SCHEMA_VERSION,
            backup: self.backup.to_string_lossy().into_owned(),
            ms: now_ms(),
            pending: false,
        };
        if let Err(e) = write_marker(&self.dir, &marker) {
            tracing::warn!(error = %e, dir = %self.dir.display(), "could not write {LAST_MIGRATION_FILE}");
        }
        prune(&self.dir, Some(&self.backup), KEEP);
    }
}

fn needs_backup(version: u32) -> bool { version > 0 && version < SCHEMA_VERSION }

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0)
}

fn failure(what: &str, cause: impl std::fmt::Display) -> StoreError {
    StoreError::Io(io::Error::other(format!("{what}: {cause}")))
}

fn backups_dir(db_path: &Path) -> io::Result<PathBuf> {
    let parent = match db_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Ok(std::path::absolute(parent)?.join(BACKUPS_DIR))
}

/// Create `dir` with mode 0700. A directory that already exists is left as it is (its owner may
/// have made it read-only on purpose, and then the snapshot fails loudly, as it should).
fn create_private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists and is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            // A concurrent opener created it between our check and our create.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
            other => other,
        },
        Err(e) => Err(e),
    }
}

fn take_lock(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(dir.join(LOCK_FILE))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < LOCK_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "another process holds the migration lock"));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// `VACUUM INTO` a private temp file, fsync it, then rename it to `target` so a crash never leaves a
/// half-written file under a snapshot name.
fn snapshot(conn: &Connection, dir: &Path, target: &Path) -> io::Result<()> {
    let tmp = dir.join(TMP_SNAPSHOT);
    let _ = std::fs::remove_file(&tmp); // leftover of a crashed attempt (we hold the lock)
    if target.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "snapshot file already exists"));
    }
    // Pre-create the empty file with 0600 so the data never sits in a world-readable file.
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| -> io::Result<()> {
        let tmp_str = tmp.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8"))?;
        conn.execute("VACUUM INTO ?1", [tmp_str]).map_err(io::Error::other)?;
        File::open(&tmp)?.sync_all()?;
        std::fs::rename(&tmp, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_marker(dir: &Path, marker: &MarkerFile) -> io::Result<()> {
    let tmp = dir.join(TMP_MARKER);
    let _ = std::fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let body = serde_json::to_vec(marker).map_err(io::Error::other)?;
    let written = f.write_all(&body).and_then(|()| f.sync_all());
    drop(f);
    match written.and_then(|()| std::fs::rename(&tmp, dir.join(LAST_MIGRATION_FILE))) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// `(version, ms)` if `name` is exactly `malachite-v<digits>-<digits>.db`.
fn parse_snapshot_name(name: &str) -> Option<(u32, u64)> {
    let body = name.strip_prefix("malachite-v")?.strip_suffix(".db")?;
    let (v, ms) = body.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(v) || !digits(ms) {
        return None;
    }
    Some((v.parse().ok()?, ms.parse().ok()?))
}

/// Keep the newest `keep` snapshots (and always `keep_always`); delete the other files whose name
/// matches the snapshot pattern. Anything else in the directory is not ours and stays.
fn prune(dir: &Path, keep_always: Option<&Path>, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut found: Vec<((u64, u32), PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let (v, ms) = parse_snapshot_name(name.to_str()?)?;
            e.file_type().ok()?.is_file().then(|| ((ms, v), e.path()))
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.0)); // newest first
    for (_, path) in found.into_iter().skip(keep) {
        if Some(path.as_path()) != keep_always
            && let Err(e) = std::fs::remove_file(&path)
        {
            tracing::warn!(error = %e, path = %path.display(), "could not prune an old database snapshot");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names_are_matched_exactly() {
        assert_eq!(parse_snapshot_name("malachite-v3-1700000000000.db"), Some((3, 1_700_000_000_000)));
        for bad in [
            "malachite-v3-1700000000000.db.bak",
            "malachite-v3-.db",
            "malachite-v-5.db",
            "malachite-v3-17x.db",
            "malachite-v3-5-6.db",
            "xmalachite-v3-5.db",
            "malachite-v3-5.DB",
            "malachite.db",
            "last-migration.json",
            "malachite-v3-99999999999999999999999999.db",
            "malachite-v-3-5.db",
            "",
        ] {
            assert_eq!(parse_snapshot_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn missing_or_malformed_marker_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_last_migration(dir.path()), None);
        let b = dir.path().join(BACKUPS_DIR);
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join(LAST_MIGRATION_FILE), b"{not json").unwrap();
        assert_eq!(read_last_migration(dir.path()), None);
        std::fs::write(b.join(LAST_MIGRATION_FILE), br#"{"from":3}"#).unwrap();
        assert_eq!(read_last_migration(dir.path()), None);
        std::fs::write(b.join(LAST_MIGRATION_FILE), br#"{"from":3,"to":4,"backup":"/x.db","ms":7}"#).unwrap();
        assert_eq!(read_last_migration(dir.path()), Some(LastMigration { from: 3, to: 4, backup: "/x.db".into(), ms: 7 }));
    }
}
