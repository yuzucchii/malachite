//! The index (SQLite) and the files with the pieces (segments).
//!
//! ```text
//! <dir>/index.db          packs, pieces (hash → frame, place in it, how many packs refer to it), frames, segments
//! <dir>/pieces/<n>        frames, one behind the other; never changed once written, only replaced
//! <dir>/making/<n>        folders on their way in or out; nothing in here counts after a restart
//! ```

use crate::sys;
use crate::tree::{self, Entry};
use crate::{Error, Result, at};
use mlc_protocol::Millis;
use parking_lot::{Mutex, MutexGuard, RwLock};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) type Hash = [u8; 32];

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA fullfsync = 1;
CREATE TABLE IF NOT EXISTS segment (id INTEGER PRIMARY KEY, len INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS frame (id INTEGER PRIMARY KEY, segment INTEGER NOT NULL, off INTEGER NOT NULL, len INTEGER NOT NULL,
  raw INTEGER NOT NULL, live INTEGER NOT NULL, level INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS frame_segment ON frame(segment);
CREATE TABLE IF NOT EXISTS piece (id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, frame INTEGER NOT NULL, off INTEGER NOT NULL,
  len INTEGER NOT NULL, refs INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS piece_frame ON piece(frame);
CREATE TABLE IF NOT EXISTS pack (id INTEGER PRIMARY KEY, folder TEXT NOT NULL UNIQUE, owner TEXT NOT NULL, project TEXT NOT NULL,
  language TEXT NOT NULL, state INTEGER NOT NULL, boot TEXT NOT NULL, entries BLOB NOT NULL, files INTEGER NOT NULL,
  len INTEGER NOT NULL, freed INTEGER NOT NULL, left_out INTEGER NOT NULL, added INTEGER NOT NULL, packed_ms INTEGER NOT NULL,
  used_ms INTEGER NOT NULL);
";

/// The folder is only in the store.
pub(crate) const PACKED: i64 = 0;
/// The folder is back; its files may not have reached the disk yet.
pub(crate) const BACK: i64 = 1;
/// Nobody wants the pack any more.
pub(crate) const DROPPED: i64 = 2;

/// A packed folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pack {
    pub folder: PathBuf,
    /// Whose build it is (an agent), and of which project; the caller's names.
    pub owner: String,
    pub project: String,
    pub language: String,
    pub files: u64,
    /// The bytes of its files.
    pub len: u64,
    /// What the folder took on the disk.
    pub freed: u64,
    /// Of these, what was left out because it only makes building again faster.
    pub left_out: u64,
    /// What the store grew by.
    pub added: u64,
    pub packed_ms: Millis,
    /// When the build was last used.
    pub used_ms: Millis,
}

/// The whole store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub packs: u64,
    /// The bytes of the files of all packs.
    pub len: u64,
    /// What the folders took on the disk.
    pub freed: u64,
    /// What the store takes on the disk, its index included.
    pub disk: u64,
    /// The bytes of the distinct pieces, before compression.
    pub distinct: u64,
}

pub struct Store {
    pub(crate) dir: PathBuf,
    pub(crate) db: Mutex<Connection>,
    /// Held by who changes what pieces there are.
    pub(crate) writer: Mutex<()>,
    /// Shared while pieces are read, alone while a segment is replaced.
    pub(crate) segments: RwLock<()>,
    pub(crate) boot: String,
    names: AtomicU64,
}

impl Store {
    /// Open the store in `dir` and put right what a crash left behind.
    pub fn open(dir: &Path) -> Result<Self> { Self::open_as(dir, sys::boot()) }

    pub(crate) fn open_as(dir: &Path, boot: String) -> Result<Self> {
        for d in [dir.to_path_buf(), dir.join("pieces"), dir.join("making")] {
            std::fs::create_dir_all(&d).map_err(at(&d))?;
        }
        let index = dir.join("index.db");
        let connect = || -> Result<Connection> {
            let db = Connection::open(&index)?;
            db.busy_timeout(std::time::Duration::from_secs(10))?;
            db.execute_batch(SCHEMA)?;
            Ok(db)
        };
        let db = match connect() {
            Err(Error::Index(e)) if matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)) => {
                tracing::warn!("build store: the index is damaged and starts empty; packed builds have to be made again: {e}");
                for f in ["index.db", "index.db-wal", "index.db-shm"] {
                    let _ = std::fs::remove_file(dir.join(f));
                }
                connect()?
            }
            r => r?,
        };
        let s = Self { dir: dir.to_path_buf(), db: Mutex::new(db), writer: Mutex::new(()), segments: RwLock::new(()), boot, names: AtomicU64::new(0) };
        s.recover()?;
        Ok(s)
    }

    /// See the crate docs: what is there wins, unless the machine went down before it was on the disk.
    fn recover(&self) -> Result<()> {
        let rows: Vec<(i64, String, i64, String)> = {
            let db = self.db.lock();
            let mut q = db.prepare("SELECT id, folder, state, boot FROM pack")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (id, folder, state, boot) in rows {
            let folder = PathBuf::from(folder);
            if state == PACKED && has_something(&folder) {
                self.set_state(id, DROPPED)?;
            } else if state == BACK && boot != self.boot {
                if folder.exists() {
                    let aside = self.making();
                    std::fs::rename(&folder, &aside).map_err(at(&folder))?;
                }
                self.set_state(id, PACKED)?;
            }
        }
        // Segments a pack was being written to when the program ended.
        let known: std::collections::HashSet<i64> = {
            let db = self.db.lock();
            let mut q = db.prepare("SELECT id FROM segment")?;
            q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let pieces = self.dir.join("pieces");
        for e in std::fs::read_dir(&pieces).map_err(at(&pieces))?.flatten() {
            if e.file_name().to_string_lossy().parse::<i64>().is_ok_and(|id| !known.contains(&id)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let making = self.dir.join("making");
        for e in std::fs::read_dir(&making).map_err(at(&making))?.flatten() {
            tree::remove(&e.path()).map_err(at(&e.path()))?;
        }
        Ok(())
    }

    pub(crate) fn set_state(&self, id: i64, state: i64) -> Result<()> {
        self.db.lock().execute("UPDATE pack SET state = ?2, boot = ?3 WHERE id = ?1", params![id, state, self.boot])?;
        Ok(())
    }

    /// A new place for a folder on its way.
    pub(crate) fn making(&self) -> PathBuf {
        loop {
            let p = self.dir.join("making").join(self.names.fetch_add(1, Ordering::Relaxed).to_string());
            if !p.exists() {
                return p;
            }
        }
    }

    pub(crate) fn segment(&self, id: i64) -> PathBuf { self.dir.join("pieces").join(id.to_string()) }

    /// Every packed folder.
    pub fn packs(&self) -> Result<Vec<Pack>> {
        let db = self.db.lock();
        let mut q = db.prepare(
            "SELECT folder, owner, project, language, files, len, freed, left_out, added, packed_ms, used_ms FROM pack WHERE state = 0 ORDER BY used_ms, id",
        )?;
        let rows = q.query_map([], |r| {
            Ok(Pack {
                folder: PathBuf::from(r.get::<_, String>(0)?),
                owner: r.get(1)?,
                project: r.get(2)?,
                language: r.get(3)?,
                files: get(r, 4)?,
                len: get(r, 5)?,
                freed: get(r, 6)?,
                left_out: get(r, 7)?,
                added: get(r, 8)?,
                packed_ms: get(r, 9)?,
                used_ms: get(r, 10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Is `folder` packed?
    pub fn has(&self, folder: &Path) -> Result<bool> {
        let n: i64 = self.db.lock().prepare_cached("SELECT count(*) FROM pack WHERE folder = ?1 AND state = 0")?.query_row([name(folder)?], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// What a packed folder consists of; nothing when it is not packed.
    pub(crate) fn entries_of(&self, folder: &Path) -> Result<Vec<Entry>> {
        let entries: Option<Vec<u8>> = self.db.lock().query_row("SELECT entries FROM pack WHERE folder = ?1 AND state = 0", [name(folder)?], |r| r.get(0)).optional()?;
        entries.map_or(Ok(Vec::new()), |b| read_entries(&b).map_err(|why| Error::Damaged { folder: folder.to_path_buf(), why }))
    }

    pub fn totals(&self) -> Result<Totals> {
        let (packs, len, freed, distinct) = {
            let db = self.db.lock();
            let (n, len, freed) = db.query_row("SELECT count(*), coalesce(sum(len), 0), coalesce(sum(freed), 0) FROM pack WHERE state = 0", [], |r| Ok((get(r, 0)?, get(r, 1)?, get(r, 2)?)))?;
            (n, len, freed, db.query_row("SELECT coalesce(sum(live), 0) FROM frame", [], |r| get(r, 0))?)
        };
        Ok(Totals { packs, len, freed, disk: tree::weigh(&self.dir.join("pieces")).1 + self.index_len(), distinct })
    }

    fn index_len(&self) -> u64 {
        ["index.db", "index.db-wal", "index.db-shm"].iter().filter_map(|f| std::fs::metadata(self.dir.join(f)).ok()).map(|m| m.len()).sum()
    }

    /// The pack of `folder` is not wanted any more (its agent is gone, its build is to be made again). Its space comes
    /// back with the next [`Store::settle`].
    pub fn drop_pack(&self, folder: &Path) -> Result<bool> {
        Ok(self.db.lock().execute("UPDATE pack SET state = 2 WHERE folder = ?1 AND state = 0", [name(folder)?])? > 0)
    }

    /// Finish what [`Store::unpack`] and [`Store::drop_pack`] left to do: make sure that unpacked files are on the disk,
    /// and forget the pieces nobody refers to. Waits while a folder is packed.
    pub fn settle(&self) -> Result<()> {
        let writer = self.writer.lock();
        self.settle_with(&writer)
    }

    pub(crate) fn settle_with(&self, _writer: &MutexGuard<'_, ()>) -> Result<()> {
        let ids = |state: i64| -> Result<Vec<i64>> {
            let db = self.db.lock();
            let mut q = db.prepare("SELECT id FROM pack WHERE state = ?1")?;
            Ok(q.query_map([state], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
        };
        let back = ids(BACK)?;
        if !back.is_empty() {
            sys::sync_volume(&self.dir).map_err(at(&self.dir))?;
        }
        for id in back.into_iter().chain(ids(DROPPED)?) {
            self.forget(id)?;
        }
        Ok(())
    }

    /// Take a pack out, with the pieces only it has.
    fn forget(&self, id: i64) -> Result<()> {
        let entries: Option<Vec<u8>> = self.db.lock().query_row("SELECT entries FROM pack WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        let ids = entries.as_deref().and_then(|b| read_entries(b).ok()).map(|e| distinct(&e)).unwrap_or_default();
        let empty: Vec<i64> = {
            let mut db = self.db.lock();
            let tx = db.transaction()?;
            {
                let mut less = tx.prepare("UPDATE piece SET refs = refs - 1 WHERE id = ?1 RETURNING refs, frame, len")?;
                let mut gone = tx.prepare("DELETE FROM piece WHERE id = ?1")?;
                let mut frame = tx.prepare("UPDATE frame SET live = live - ?2 WHERE id = ?1")?;
                for id in ids {
                    let row: Option<(i64, i64, i64)> = less.query_row([id as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
                    if let Some((refs, of, len)) = row
                        && refs <= 0
                    {
                        gone.execute([id as i64])?;
                        frame.execute([of, len])?;
                    }
                }
            }
            tx.execute("DELETE FROM pack WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM frame WHERE live <= 0", [])?;
            let empty = {
                let mut q = tx.prepare("DELETE FROM segment WHERE id NOT IN (SELECT segment FROM frame) RETURNING id")?;
                q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            tx.commit()?;
            empty
        };
        // Who reads one has it open; and nobody reads a piece that no pack refers to.
        for id in empty {
            let _ = std::fs::remove_file(self.segment(id));
        }
        Ok(())
    }
}

/// Does `folder` hold something? What the Finder leaves in an empty folder is nothing.
pub(crate) fn has_something(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|d| d.flatten().any(|e| e.file_name() != ".DS_Store")) || folder.is_file()
}

/// A folder as the index knows it.
pub(crate) fn name(folder: &Path) -> Result<&str> { folder.to_str().ok_or_else(|| Error::Refused(format!("{} has a name that is no text", folder.display()))) }

pub(crate) fn get(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<u64> { r.get::<_, i64>(i).map(|n| u64::try_from(n).unwrap_or(0)) }

pub(crate) fn write_entries(e: &[Entry]) -> Result<Vec<u8>> {
    let raw = rmp_serde::to_vec(e).map_err(|e| Error::Refused(e.to_string()))?;
    zstd::bulk::compress(&raw, 9).map_err(at(Path::new("entries")))
}

pub(crate) fn read_entries(b: &[u8]) -> std::result::Result<Vec<Entry>, String> {
    let raw = zstd::stream::decode_all(b).map_err(|e| e.to_string())?;
    rmp_serde::from_slice(&raw).map_err(|e| e.to_string())
}

/// The ids of the pieces of a pack, each once.
pub(crate) fn distinct(entries: &[Entry]) -> Vec<u64> {
    let mut ids: Vec<u64> = entries
        .iter()
        .flat_map(|e| match &e.what {
            tree::What::File { pieces, .. } => pieces.as_slice(),
            _ => &[],
        })
        .flat_map(|(first, n)| *first..*first + u64::from(*n))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}
