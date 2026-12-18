//! # mlc-store — SQLite (WAL) persistence
//!
//! Stores every entity of [`mlc_protocol::model`]: categories, channels, forum
//! threads, messages (parts as JSON), agents (+ an opaque `backend_session`),
//! persistent approvals, permission requests, settings and memory records
//! (with their pins and links; see `docs/specs/memory-retrieval.md`).
//!
//! * One writer connection behind a mutex; every write runs in an IMMEDIATE
//!   transaction. A small pool of `query_only` read connections serves reads
//!   concurrently (WAL lets readers proceed while a write is in progress).
//! * Before migrating an existing database, `open` snapshots it to `backups/` next to the file
//!   ([`backup`], docs/specs/updates.md §7.5); a refused snapshot refuses the open.
//! * All methods are synchronous; async callers should use `spawn_blocking`
//!   for anything heavier than a single-row read.
//! * Foreign keys cascade: deleting a category removes its channels, threads,
//!   messages, agents, permission requests and category-scoped approvals.
//!   Deleting a channel removes its threads, messages and the agents living in
//!   it. Removing an agent removes its permission requests and agent-scoped
//!   approvals.
//! * Upserts never use `INSERT OR REPLACE` (which would delete the row and
//!   trigger cascades); they update in place.

pub mod backup;
mod agents;
mod categories;
mod codec;
mod error;
mod memory;
mod messages;
mod permissions;
mod schema;
mod settings;

pub use backup::{LastMigration, read_last_migration};
pub use error::{Result, StoreError};
pub use permissions::Approval;
pub use schema::SCHEMA_VERSION;

use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use rusqlite::{Connection, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Number of read connections used by [`Store::open`].
pub const DEFAULT_READERS: usize = 4;

const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// Handle to the database. Cheap to clone; `Send + Sync`.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    writer: Mutex<Connection>,
    pool_tx: Sender<Connection>,
    pool_rx: Receiver<Connection>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.inner.path).finish()
    }
}

impl Store {
    /// Open (creating if needed) the database at `path` with
    /// [`DEFAULT_READERS`] read connections, and migrate it to [`SCHEMA_VERSION`].
    pub fn open(path: impl AsRef<Path>) -> Result<Store> { Self::open_with_readers(path, DEFAULT_READERS) }

    /// Open the default database at `mlc_protocol::paths::db_path()`
    /// (honours `MLC_HOME`).
    pub fn open_default() -> Result<Store> { Self::open(mlc_protocol::paths::db_path()) }

    /// Like [`Store::open`] with an explicit read-pool size (min 1).
    pub fn open_with_readers(path: impl AsRef<Path>, readers: usize) -> Result<Store> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut writer = Connection::open(&path)?;
        writer.busy_timeout(BUSY_TIMEOUT)?;
        // Before ANY pragma that could write to the file: a refused snapshot leaves the database as it was.
        let pending_backup = backup::prepare(&writer, &path)?;
        let mode: String = writer.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!(%mode, path = %path.display(), "could not enable WAL journal mode");
        }
        writer.pragma_update(None, "synchronous", "NORMAL")?;
        writer.pragma_update(None, "foreign_keys", true)?;
        writer.pragma_update(None, "temp_store", "MEMORY")?;
        writer.set_prepared_statement_cache_capacity(64);
        schema::migrate(&mut writer)?;
        if let Some(pending) = pending_backup {
            pending.finish();
        }

        let readers = readers.max(1);
        let (pool_tx, pool_rx) = crossbeam_channel::bounded(readers);
        for _ in 0..readers {
            let conn = Connection::open(&path)?;
            conn.busy_timeout(BUSY_TIMEOUT)?;
            conn.pragma_update(None, "foreign_keys", true)?;
            conn.pragma_update(None, "query_only", true)?;
            conn.set_prepared_statement_cache_capacity(64);
            pool_tx.send(conn).expect("pool has capacity");
        }

        Ok(Store { inner: Arc::new(Inner { path, writer: Mutex::new(writer), pool_tx, pool_rx }) })
    }

    /// Path of the database file.
    pub fn path(&self) -> &Path { &self.inner.path }

    /// Current `PRAGMA user_version` of the database.
    pub fn schema_version(&self) -> Result<u32> { self.read(schema::user_version) }

    /// Run `f` on a pooled read-only connection (blocks while all are busy).
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.inner.pool_rx.recv().expect("store read pool closed");
        let guard = PoolGuard { conn: Some(conn), tx: &self.inner.pool_tx };
        f(guard.conn.as_ref().expect("connection present"))
    }

    /// Run `f` inside an IMMEDIATE transaction on the writer connection;
    /// commits if `f` returns `Ok`, rolls back otherwise.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.inner.writer.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Force a WAL checkpoint (truncating the WAL file). Optional; SQLite
    /// auto-checkpoints on its own.
    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.inner.writer.lock();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

/// Returns a read connection to the pool on drop (also on panic).
struct PoolGuard<'a> {
    conn: Option<Connection>,
    tx: &'a Sender<Connection>,
}

impl Drop for PoolGuard<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            let _ = self.tx.send(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_is_send_sync_clone() {
        fn assert_traits<T: Send + Sync + Clone + 'static>() {}
        assert_traits::<Store>();
    }

    #[test]
    fn open_sets_pragmas_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("sub/dir/m.db")).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let (mode, fk): (String, i64) = store
            .read(|c| {
                Ok((
                    c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
                    c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(fk, 1);
        let sync: i64 = store.write(|c| Ok(c.query_row("PRAGMA synchronous", [], |r| r.get(0))?)).unwrap();
        assert_eq!(sync, 1, "synchronous=NORMAL");
    }

    #[test]
    fn readers_are_query_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("m.db")).unwrap();
        let err = store.read(|c| Ok(c.execute("INSERT INTO settings(key, value) VALUES ('a', '1')", [])?));
        assert!(err.is_err());
    }

    #[test]
    fn rejects_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.db");
        drop(Store::open(&p).unwrap());
        {
            let c = Connection::open(&p).unwrap();
            c.pragma_update(None, "user_version", (SCHEMA_VERSION + 5) as i64).unwrap();
        }
        match Store::open(&p) {
            Err(StoreError::SchemaTooNew { found, supported }) => {
                assert_eq!(found, SCHEMA_VERSION + 5);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("expected SchemaTooNew, got {other:?}"),
        }
    }

    /// A database left by the build before channel icons (schema version 3) opens, gains the two
    /// columns, and its channels read as the default look.
    #[test]
    fn channel_icon_migration_keeps_existing_channels() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.db");
        let (cat, ch) = (mlc_protocol::CategoryId::new(), mlc_protocol::ChannelId::new());
        {
            let c = Connection::open(&p).unwrap();
            for step in &schema::MIGRATIONS[..3] {
                c.execute_batch(step).unwrap();
            }
            c.pragma_update(None, "user_version", 3_i64).unwrap();
            c.execute("INSERT INTO categories (id, name, root, position, created_ms) VALUES (?1, 'p', '/p', 0, 1)", [cat.to_string()])
                .unwrap();
            c.execute(
                "INSERT INTO channels (id, category, name, kind, topic, position, created_ms)
                 VALUES (?1, ?2, 'general', 'text', 'talk', 0, 1)",
                [ch.to_string(), cat.to_string()],
            )
            .unwrap();
        }
        let store = Store::open(&p).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 4) };
        let old = store.get_channel(ch).unwrap().expect("the channel survived");
        assert_eq!((old.name.as_str(), old.topic.as_deref()), ("general", Some("talk")));
        assert_eq!((old.icon, old.icon_color), (None, None));
        let set = store.set_channel_icon(ch, Some(Some("bug")), Some(Some("red"))).unwrap();
        assert_eq!((set.icon.as_deref(), set.icon_color.as_deref()), (Some("bug"), Some("red")));
        // Opening again is a no-op, and the choice is kept.
        drop(store);
        let store = Store::open(&p).unwrap();
        assert_eq!(store.get_channel(ch).unwrap().unwrap().icon.as_deref(), Some("bug"));
    }

    #[test]
    fn write_rolls_back_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("m.db")).unwrap();
        let r: Result<()> = store.write(|c| {
            c.execute("INSERT INTO settings(key, value) VALUES ('k', '1')", [])?;
            Err(StoreError::not_found("boom"))
        });
        assert!(r.unwrap_err().is_not_found());
        assert_eq!(store.get_setting("k").unwrap(), None);
    }
}
