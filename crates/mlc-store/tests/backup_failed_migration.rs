//! A migration that fails half way (docs/specs/updates.md §7.5) and what sub-zero's rollback finds afterwards.
//!
//! A failing migration is simulated honestly: the database already contains what a step wants to add, so
//! SQLite refuses the step ("duplicate column name"), exactly like a migration bug would.

use mlc_store::{SCHEMA_VERSION, Store, read_last_migration};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

fn snapshots(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir.join("backups")) else { return vec![] };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_str().unwrap();
            n.starts_with("malachite-v") && n.ends_with(".db")
        })
        .collect();
    v.sort();
    v
}

fn user_version(p: &Path) -> u32 {
    let c = Connection::open(p).unwrap();
    c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap() as u32
}

/// A database at `version` (2 or 3) in rollback-journal mode whose LAST migration step (v3 -> v4, which adds
/// `channels.icon`) will fail, because `icon` already exists.
fn doomed_db(dir: &Path, version: u32) -> PathBuf {
    assert_eq!(SCHEMA_VERSION, 4, "written for the v3 -> v4 step as the last one");
    let p = dir.join("m.db");
    drop(Store::open(&p).unwrap());
    let c = Connection::open(&p).unwrap();
    if version <= 2 {
        // Undo v3 (agents.last_active_ms) so that the open has TWO steps to run: v2 -> v3 (fine), v3 -> v4 (fails).
        c.execute_batch("ALTER TABLE agents DROP COLUMN last_active_ms;").unwrap();
    }
    c.pragma_update(None, "user_version", i64::from(version)).unwrap();
    let mode: String = c.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "delete");
    p
}

/// v2 -> v4 where the second step fails after the first one committed. The database is left at v3: too new
/// for the v2 release that sub-zero rolls back to (`SchemaTooNew`). The rollback decides from
/// `last-migration.json` alone, so the marker must exist and point at the snapshot of the v2 database.
#[test]
fn a_partially_applied_migration_leaves_a_marker_that_points_at_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let p = doomed_db(dir.path(), 2);
    let err = Store::open(&p).expect_err("the v3 -> v4 step fails");
    assert!(err.to_string().to_lowercase().contains("duplicate column"), "{err}");

    assert_eq!(user_version(&p), 3, "the first step committed: the database is no longer a v2 database");
    let snaps = snapshots(dir.path());
    assert_eq!(snaps.len(), 1, "the snapshot of the v2 database exists");
    assert_eq!(user_version(&snaps[0]), 2, "and it is the state before ANY step ran");
    let m = read_last_migration(dir.path()).expect("the marker was written before the first step");
    assert_eq!((m.from, m.to), (2, SCHEMA_VERSION));
    assert_eq!(Path::new(&m.backup), snaps[0].as_path());
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.path().join("backups/last-migration.json")).unwrap()).unwrap();
    assert_eq!(raw["pending"], true, "an unfinished migration says so");
}

/// A migration that keeps failing (mlcd restarts up to 5 times per activation) takes ONE snapshot, and the
/// marker keeps pointing at it.
#[test]
fn repeated_failing_migrations_keep_one_snapshot_and_one_marker() {
    let dir = tempfile::tempdir().unwrap();
    let p = doomed_db(dir.path(), 3);
    for _ in 0..6 {
        let _ = Store::open(&p).expect_err("the v3 -> v4 step fails");
        // Same millisecond would reuse the name; make the names differ like real restarts do.
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert_eq!(user_version(&p), 3, "each failed attempt left the database as it was (the step is atomic)");
    let snaps = snapshots(dir.path());
    assert_eq!(snaps.len(), 1, "{snaps:?}: a retry reuses the snapshot of the unfinished migration");
    let m = read_last_migration(dir.path()).unwrap();
    assert_eq!(Path::new(&m.backup), snaps[0].as_path());
}

/// Retries of a half-failed v2 -> v4 migration must not replace the v2 snapshot by a snapshot of the v3
/// database they find: the marker has to keep naming the state before the first attempt.
#[test]
fn a_retry_after_a_partial_migration_keeps_the_original_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let p = doomed_db(dir.path(), 2);
    let _ = Store::open(&p).expect_err("fails");
    let first = read_last_migration(dir.path()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let _ = Store::open(&p).expect_err("fails again");
    let again = read_last_migration(dir.path()).unwrap();
    assert_eq!((again.from, again.backup.as_str()), (2, first.backup.as_str()));
    assert_eq!(snapshots(dir.path()).len(), 1);
    assert_eq!(user_version(Path::new(&again.backup)), 2);
}

/// Once the migration finally commits, the marker is the ordinary finished one and later attempts do not
/// resume anything.
#[test]
fn a_migration_that_finally_succeeds_finishes_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let p = doomed_db(dir.path(), 3);
    let _ = Store::open(&p).expect_err("fails");
    // The cause is fixed (the duplicate column goes away): the next open migrates.
    let c = Connection::open(&p).unwrap();
    c.execute_batch("ALTER TABLE channels DROP COLUMN icon; ALTER TABLE channels DROP COLUMN icon_color;").unwrap();
    drop(c);
    drop(Store::open(&p).expect("the migration succeeds this time"));
    assert_eq!(user_version(&p), SCHEMA_VERSION);
    let m = read_last_migration(dir.path()).unwrap();
    assert_eq!((m.from, m.to), (3, SCHEMA_VERSION));
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.path().join("backups/last-migration.json")).unwrap()).unwrap();
    assert!(raw.get("pending").is_none(), "{raw}");
}

/// Failed attempts make room before they add a snapshot: the directory never grows beyond `KEEP`.
#[test]
fn a_failing_migration_prunes_before_it_adds_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let p = doomed_db(dir.path(), 3);
    let b = dir.path().join("backups");
    std::fs::create_dir_all(&b).unwrap();
    for ms in [1000u64, 2000, 3000, 4000, 5000] {
        std::fs::write(b.join(format!("malachite-v2-{ms}.db")), b"old").unwrap();
    }
    let _ = Store::open(&p).expect_err("fails");
    assert_eq!(snapshots(dir.path()).len(), 3, "{:?}", snapshots(dir.path()));
}
