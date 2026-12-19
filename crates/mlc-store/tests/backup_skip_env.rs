//! `MLC_SKIP_MIGRATION_BACKUP=1` migrates without a snapshot. Its own test binary: the environment
//! is process-wide, so it must not share a process with tests that expect snapshots.

use mlc_store::{SCHEMA_VERSION, Store, read_last_migration};
use rusqlite::Connection;

#[test]
fn skip_env_migrates_without_snapshot_or_marker() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.db");
    drop(Store::open(&p).unwrap());
    {
        let c = Connection::open(&p).unwrap();
        c.execute_batch("ALTER TABLE channels DROP COLUMN icon; ALTER TABLE channels DROP COLUMN icon_color;").unwrap();
        c.pragma_update(None, "user_version", 3_i64).unwrap();
    }
    // SAFETY: the only test of this binary, so no other thread reads the environment concurrently.
    unsafe { std::env::set_var("MLC_SKIP_MIGRATION_BACKUP", "1") };
    let store = Store::open(&p).unwrap();
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    assert!(!dir.path().join("backups").exists(), "no snapshot, no directory");
    assert_eq!(read_last_migration(dir.path()), None);
}
