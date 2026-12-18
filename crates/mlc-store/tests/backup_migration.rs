//! Snapshot-before-migration (docs/specs/updates.md §7.5), end to end through `Store::open`.
//! The env var that skips the snapshot lives in `backup_skip_env.rs` (it needs its own process).

use mlc_store::{LastMigration, SCHEMA_VERSION, Store, read_last_migration};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const OLD: u32 = 3;

/// A real schema-v3 database: open a current one, then undo exactly what v4 added.
fn make_v3(dir: &Path) -> PathBuf {
    assert_eq!(SCHEMA_VERSION, OLD + 1, "these tests build the v3 -> v4 step; extend make_v3 for newer schemas");
    let p = dir.join("m.db");
    drop(Store::open(&p).unwrap());
    let c = Connection::open(&p).unwrap();
    c.execute_batch("ALTER TABLE channels DROP COLUMN icon; ALTER TABLE channels DROP COLUMN icon_color;").unwrap();
    c.execute("INSERT INTO categories (id, name, root, position, created_ms) VALUES ('cat1', 'p', '/p', 0, 1)", []).unwrap();
    c.execute(
        "INSERT INTO channels (id, category, name, kind, topic, position, created_ms)
         VALUES ('ch1', 'cat1', 'general', 'text', 'talk', 0, 1)",
        [],
    )
    .unwrap();
    c.pragma_update(None, "user_version", i64::from(OLD)).unwrap();
    // Rollback-journal mode: a refused open must not even flip the header to WAL.
    let mode: String = c.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "delete");
    p
}

fn version(p: &Path) -> u32 {
    let c = Connection::open(p).unwrap();
    c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap() as u32
}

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

fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64 }

#[test]
fn v3_to_v4_takes_one_valid_snapshot_and_writes_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_v3(dir.path());
    let before = now_ms();
    let store = Store::open(&p).unwrap();
    let after = now_ms();
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);

    let snaps = snapshots(dir.path());
    assert_eq!(snaps.len(), 1, "{snaps:?}");
    let snap = &snaps[0];
    let name = snap.file_name().unwrap().to_str().unwrap();
    let ms: u64 = name.strip_prefix("malachite-v3-").unwrap().strip_suffix(".db").unwrap().parse().unwrap();
    assert!((before..=after).contains(&ms), "{name} not within [{before}, {after}]");

    // The snapshot is the OLD database: version 3, old rows, no icon columns, intact.
    let c = Connection::open(snap).unwrap();
    assert_eq!(version(snap), 3);
    let ic: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(ic, "ok");
    let (n, topic): (String, String) =
        c.query_row("SELECT name, topic FROM channels WHERE id='ch1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((n.as_str(), topic.as_str()), ("general", "talk"));
    assert!(c.prepare("SELECT icon FROM channels").is_err());

    // Modes: file 0600, directory 0700.
    assert_eq!(std::fs::metadata(snap).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(dir.path().join("backups")).unwrap().permissions().mode() & 0o777, 0o700);

    // The marker, read back through the public reader and as raw JSON.
    let m = read_last_migration(dir.path()).expect("marker written");
    assert_eq!((m.from, m.to), (3, SCHEMA_VERSION));
    assert_eq!(Path::new(&m.backup), snap.as_path());
    assert!(Path::new(&m.backup).is_absolute());
    assert!(m.ms >= ms && m.ms <= now_ms());
    let raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("backups/last-migration.json")).unwrap()).unwrap();
    assert_eq!(raw["from"], 3);
    assert_eq!(raw["to"], SCHEMA_VERSION);
    assert_eq!(raw["backup"], m.backup.as_str());
    assert_eq!(raw["ms"], m.ms);

    // No temp files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("backups"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // And the live database kept its data and gained the new columns.
    let c = Connection::open(&p).unwrap();
    let (n, icon): (String, Option<String>) =
        c.query_row("SELECT name, icon FROM channels WHERE id='ch1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((n.as_str(), icon), ("general", None));
}

#[test]
fn fresh_and_current_databases_take_no_backup() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.db");
    drop(Store::open(&p).unwrap());
    assert!(!dir.path().join("backups").exists(), "a fresh database leaves nothing");
    drop(Store::open(&p).unwrap());
    assert!(!dir.path().join("backups").exists(), "an up-to-date database leaves nothing");
    assert_eq!(read_last_migration(dir.path()), None);
}

#[test]
fn reopening_after_migration_takes_no_new_backup() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_v3(dir.path());
    drop(Store::open(&p).unwrap());
    let first = read_last_migration(dir.path()).unwrap();
    let snaps = snapshots(dir.path());
    std::thread::sleep(std::time::Duration::from_millis(5));
    drop(Store::open(&p).unwrap());
    drop(Store::open(&p).unwrap());
    assert_eq!(snapshots(dir.path()), snaps);
    assert_eq!(read_last_migration(dir.path()), Some(first));
}

#[test]
fn retention_keeps_three_and_never_touches_other_files() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_v3(dir.path());
    let b = dir.path().join("backups");
    std::fs::create_dir(&b).unwrap();
    let old = [
        "malachite-v1-1000.db",
        "malachite-v2-2000.db",
        "malachite-v2-3000.db",
        "malachite-v3-4000.db",
        "malachite-v3-5000.db",
    ];
    for n in old {
        std::fs::write(b.join(n), n).unwrap();
    }
    let others = [
        "notes.txt",
        "malachite-v3-5000.db.bak",
        "malachite-vX-1.db",
        "malachite-v3-1000.db.tmp",
        "other-v3-1000.db",
        "malachite.db",
        "last-migration.json",
    ];
    for n in others {
        std::fs::write(b.join(n), n).unwrap();
    }
    std::fs::create_dir(b.join("malachite-v3-1.db.d")).unwrap();

    drop(Store::open(&p).unwrap());

    let kept: Vec<String> = snapshots(dir.path()).iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
    let pattern_kept: Vec<&String> = kept
        .iter()
        .filter(|n| {
            let body = n.strip_prefix("malachite-v").and_then(|s| s.strip_suffix(".db")).unwrap_or("x");
            body.split_once('-').is_some_and(|(a, c)| {
                !a.is_empty() && !c.is_empty() && a.bytes().all(|x| x.is_ascii_digit()) && c.bytes().all(|x| x.is_ascii_digit())
            })
        })
        .collect();
    assert_eq!(pattern_kept.len(), 3, "{kept:?}");
    assert!(kept.contains(&"malachite-v3-5000.db".to_owned()));
    assert!(kept.contains(&"malachite-v3-4000.db".to_owned()));
    for gone in ["malachite-v1-1000.db", "malachite-v2-2000.db", "malachite-v2-3000.db"] {
        assert!(!b.join(gone).exists(), "{gone} should be pruned");
    }
    for n in others.iter().filter(|n| **n != "last-migration.json") {
        assert_eq!(std::fs::read_to_string(b.join(n)).unwrap(), *n, "{n} must be untouched");
    }
    assert!(b.join("malachite-v3-1.db.d").is_dir());
    // last-migration.json was rewritten with the real marker, and points at the new snapshot.
    let m = read_last_migration(dir.path()).unwrap();
    assert!(Path::new(&m.backup).exists());
    assert_eq!(version(Path::new(&m.backup)), 3);
}

#[test]
fn a_backups_path_that_is_a_file_refuses_to_migrate() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_v3(dir.path());
    std::fs::write(dir.path().join("backups"), b"in the way").unwrap();
    let before = std::fs::read(&p).unwrap();
    let err = Store::open(&p).unwrap_err().to_string();
    assert!(err.contains("cannot back up the database") && err.contains("v3"), "{err}");
    assert_eq!(std::fs::read(&p).unwrap(), before, "database file untouched, byte for byte");
    assert_eq!(version(&p), 3);
    assert_eq!(std::fs::read(dir.path().join("backups")).unwrap(), b"in the way");
    assert_eq!(read_last_migration(dir.path()), None);
}

#[test]
fn a_read_only_backups_dir_refuses_to_migrate_and_works_again_once_writable() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_v3(dir.path());
    let b = dir.path().join("backups");
    std::fs::create_dir(&b).unwrap();
    std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::File::create(b.join("probe")).is_ok() {
        std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o700)).unwrap();
        eprintln!("skipped: directory permissions are not enforced here (running as root?)");
        return;
    }
    let before = std::fs::read(&p).unwrap();
    let err = Store::open(&p).unwrap_err().to_string();
    assert!(err.contains("cannot back up the database"), "{err}");
    assert!(err.to_lowercase().contains("permission denied"), "names the cause: {err}");
    assert_eq!(std::fs::read(&p).unwrap(), before);
    assert_eq!(version(&p), 3);

    std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Store::open(&p).unwrap();
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(snapshots(dir.path()).len(), 1);
}

#[test]
fn concurrent_openers_produce_one_backup_and_one_migration() {
    for round in 0..6 {
        let dir = tempfile::tempdir().unwrap();
        let p = make_v3(dir.path());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (p, barrier) = (p.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    Store::open(&p).map(|s| s.schema_version().unwrap())
                })
            })
            .collect();
        for h in handles {
            // A second ALTER TABLE ADD COLUMN would fail "duplicate column": all four succeeding means one migration.
            assert_eq!(h.join().unwrap().unwrap_or_else(|e| panic!("round {round}: {e}")), SCHEMA_VERSION);
        }
        assert_eq!(snapshots(dir.path()).len(), 1, "round {round}");
        let m: LastMigration = read_last_migration(dir.path()).unwrap();
        assert_eq!(m.from, 3);
        assert_eq!(version(Path::new(&m.backup)), 3, "the one snapshot is the pre-migration state");
    }
}
