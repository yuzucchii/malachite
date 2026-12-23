//! The index (SQLite) and the files with the pieces (segments).
//!
//! ```text
//! <dir>/index.db          packs, pieces (hash → frame, place in it, how many packs refer to it), frames, segments
//! <dir>/packs/<n>         whose pack this is and of which folder: what is still known when the index is damaged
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
  len INTEGER NOT NULL, takes INTEGER NOT NULL, freed INTEGER NOT NULL, left_out INTEGER NOT NULL, added INTEGER NOT NULL, packed_ms INTEGER NOT NULL,
  used_ms INTEGER NOT NULL, again INTEGER NOT NULL);
";

/// The folder is only in the store. What is in its place somebody put there since; it stays when the folder comes back.
pub(crate) const PACKED: i64 = 0;
/// The folder is back; its files may not have reached the disk yet.
pub(crate) const BACK: i64 = 1;
/// Nobody wants the pack any more.
pub(crate) const DROPPED: i64 = 2;
/// The folder is made and about to be moved to its place.
pub(crate) const COMING: i64 = 3;
/// Everything is stored and the folder itself still counts: it is in its place, or on its way out ([`Store::aside`]).
pub(crate) const RECORDED: i64 = 4;
/// What is packed comes into a folder that was there, one file after the other.
pub(crate) const FILLING: i64 = 5;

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
    /// What the disk needs to have it back.
    pub takes: u64,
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

/// A pack that is gone because the index was damaged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    pub owner: String,
    pub folder: PathBuf,
    /// It can be made again.
    pub again: bool,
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
    lost: Vec<Lost>,
}

impl Store {
    /// Open the store in `dir` and put right what a crash left behind.
    pub fn open(dir: &Path) -> Result<Self> { Self::open_as(dir, sys::boot()) }

    pub(crate) fn open_as(dir: &Path, boot: String) -> Result<Self> {
        for d in [dir.to_path_buf(), dir.join("pieces"), dir.join("making"), dir.join("packs")] {
            std::fs::create_dir_all(&d).map_err(at(&d))?;
        }
        let connect = |index: &Path| -> Result<Connection> {
            let db = Connection::open(index)?;
            db.busy_timeout(std::time::Duration::from_secs(10))?;
            db.execute_batch(SCHEMA)?;
            Ok(db)
        };
        let db = crate::repair::open(dir, &connect)?;
        let mut s = Self { dir: dir.to_path_buf(), db: Mutex::new(db), writer: Mutex::new(()), segments: RwLock::new(()), boot, names: AtomicU64::new(0), lost: Vec::new() };
        s.recover()?;
        s.lost = s.missing()?;
        Ok(s)
    }

    /// The packs that the index had lost when the store was opened, and whose folders are not there either.
    pub fn lost(&self) -> &[Lost] { &self.lost }

    /// See the crate docs.
    fn recover(&self) -> Result<()> {
        let rows: Vec<(i64, String, i64, String)> = {
            let db = self.db.lock();
            let mut q = db.prepare("SELECT id, folder, state, boot FROM pack")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (id, folder, state, boot) in rows {
            let folder = PathBuf::from(folder);
            // One step made its folder come: it is there, or still where it was made.
            let came = match state {
                BACK => true,
                COMING => !self.coming(id).exists(),
                _ => false,
            };
            match state {
                RECORDED => self.put_back(id, &folder).unwrap_or_else(|e| tracing::warn!("build store: {} is not back in its place: {e}", folder.display())),
                BACK if boot == self.boot => {}
                COMING if boot == self.boot => self.set_state(id, if came && has_something(&folder) { BACK } else { PACKED })?,
                BACK | COMING | FILLING => {
                    let whole = boot == self.boot || self.arrived(id, &folder)?;
                    self.set_state(id, if whole && came && has_something(&folder) { BACK } else { PACKED })?;
                }
                _ => {}
            }
        }
        let kept: Vec<PathBuf> = self.ids("SELECT id FROM pack WHERE state = 4")?.into_iter().map(|id| self.aside(id)).collect();
        // Segments a pack was being written to when the program ended.
        let known = self.ids("SELECT id FROM segment")?;
        for (_, segment) in self.numbered("pieces")?.into_iter().filter(|(id, _)| !known.contains(id)) {
            let _ = std::fs::remove_file(segment);
        }
        let making = self.dir.join("making");
        for e in std::fs::read_dir(&making).map_err(at(&making))?.flatten().filter(|e| !kept.contains(&e.path())) {
            tree::remove(&e.path()).unwrap_or_else(|err| tracing::warn!("build store: {}: {err}", e.path().display()));
        }
        Ok(())
    }

    fn ids(&self, of: &str) -> Result<std::collections::HashSet<i64>> {
        let db = self.db.lock();
        let mut q = db.prepare(of)?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// The files in a folder of the store that are called by a number.
    fn numbered(&self, folder: &str) -> Result<Vec<(i64, PathBuf)>> {
        let dir = self.dir.join(folder);
        Ok(std::fs::read_dir(&dir).map_err(at(&dir))?.flatten().filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path()))).collect())
    }

    /// The notes about packs the index does not have (any more) go; where the folder is not there either, something is lost.
    fn missing(&self) -> Result<Vec<Lost>> {
        let known = self.ids("SELECT id FROM pack")?;
        let mut lost = Vec::new();
        for (_, note) in self.numbered("packs")?.into_iter().filter(|(id, _)| !known.contains(id)) {
            let text = std::fs::read_to_string(&note).unwrap_or_default();
            if let Some((owner, rest)) = text.split_once('\n')
                && let Some((again, folder)) = rest.split_once('\n')
                && !has_something(Path::new(folder))
            {
                lost.push(Lost { owner: owner.into(), folder: folder.into(), again: again == "again" });
            }
            let _ = std::fs::remove_file(note);
        }
        Ok(lost)
    }

    pub(crate) fn note(&self, id: i64) -> PathBuf { self.dir.join("packs").join(id.to_string()) }

    /// Did everything that was unpacked reach the disk before the machine went down? A file that did not is taken away. What
    /// was written since is not judged: it stays.
    fn arrived(&self, id: i64, folder: &Path) -> Result<bool> {
        let entries: Vec<u8> = self.db.lock().query_row("SELECT entries FROM pack WHERE id = ?1", [id], |r| r.get(0))?;
        // Without its list the pack is worth nothing, and the folder is all there is.
        let Ok(entries) = read_entries(&entries) else { return Ok(true) };
        let frames = self.frames_of(&distinct(&entries))?;
        let pieces: std::collections::HashMap<u64, (Hash, usize)> = frames.iter().flat_map(|f| &f.pieces).map(|p| (p.id, (p.hash, p.len as usize))).collect();
        let mut all = true;
        for e in &entries {
            use std::io::{ErrorKind, Read};
            use std::os::unix::fs::MetadataExt;
            // Each name of a file by itself: some may be gone or something else by now.
            let what = if let tree::What::Same(first) = &e.what { entries.get(*first as usize).map_or(&e.what, |f| &f.what) } else { &e.what };
            let tree::What::File { len, pieces: of } = what else { continue };
            let path = tree::path_in(folder, &e.path);
            let md = match path.symlink_metadata() {
                Ok(md) => md,
                Err(e) => {
                    // Whether one is there that nobody may look at is not known.
                    all &= matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
                    continue;
                }
            };
            if !md.is_file() || (md.mtime(), md.mtime_nsec()) != (e.mtime.0, i64::from(e.mtime.1)) {
                continue;
            }
            let same = |file: &mut std::fs::File, id: u64| -> std::io::Result<bool> {
                let Some((hash, len)) = pieces.get(&id) else { return Ok(true) };
                let mut bytes = vec![0; *len];
                file.read_exact(&mut bytes)?;
                Ok(blake3::hash(&bytes).as_bytes() == hash)
            };
            let mut ids = of.iter().flat_map(|(first, n)| *first..*first + u64::from(*n));
            let right = md.len() == *len && std::fs::File::open(&path).is_ok_and(|mut f| ids.all(|id| same(&mut f, id).unwrap_or(false)));
            if !right {
                all = false;
                let dir = path.parent().unwrap_or(folder);
                tree::in_folders(&[dir], || std::fs::remove_file(&path)).map_err(at(&path))?;
            }
        }
        Ok(all)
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

    /// Where a packed folder goes on its way out, …
    pub(crate) fn aside(&self, id: i64) -> PathBuf { self.dir.join("making").join(format!("out-{id}")) }

    /// … and where it is made on its way back.
    pub(crate) fn coming(&self, id: i64) -> PathBuf { self.dir.join("making").join(format!("in-{id}")) }

    /// The packs of `folder` that were recorded and never counted.
    pub(crate) fn recorded(&self, folder: &str) -> Result<Vec<i64>> {
        let db = self.db.lock();
        let mut q = db.prepare("SELECT id FROM pack WHERE folder = ?1 AND state = 4")?;
        Ok(q.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn segment(&self, id: i64) -> PathBuf { self.dir.join("pieces").join(id.to_string()) }

    /// Every packed folder.
    pub fn packs(&self) -> Result<Vec<Pack>> {
        let db = self.db.lock();
        let mut q = db.prepare(
            "SELECT folder, owner, project, language, files, len, freed, left_out, added, packed_ms, used_ms, takes FROM pack WHERE state = 0 ORDER BY used_ms, id",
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
                takes: get(r, 11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Is `folder` packed?
    pub fn has(&self, folder: &Path) -> Result<bool> {
        let n: i64 = self.db.lock().prepare_cached("SELECT count(*) FROM pack WHERE folder = ?1 AND state = 0")?.query_row([name(folder)?], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// Was `folder` packed as something that can be made again ([`crate::Job::again`])?
    pub fn again(&self, folder: &Path) -> Result<bool> {
        Ok(self.db.lock().query_row("SELECT again FROM pack WHERE folder = ?1 AND state = 0", [name(folder)?], |r| r.get(0)).optional()?.unwrap_or(false))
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
        Ok(self.db.lock().execute("UPDATE pack SET state = 2 WHERE folder = ?1 AND state IN (0, 4)", [name(folder)?])? > 0)
    }

    /// Unpacked folders are on the disk itself when this returns, and count from now on whatever happens. Waits for nobody.
    fn land(&self) -> Result<()> {
        let back = self.ids("SELECT id FROM pack WHERE state = 1")?;
        if back.is_empty() {
            return Ok(());
        }
        sys::sync_volume(&self.dir).map_err(at(&self.dir))?;
        let db = self.db.lock();
        back.into_iter().try_for_each(|id| db.execute("UPDATE pack SET state = 2 WHERE id = ?1 AND state = 1", [id]).map(drop))?;
        Ok(())
    }

    /// Finish what [`Store::unpack`] and [`Store::drop_pack`] left to do: make sure that unpacked files are on the disk,
    /// and forget the pieces nobody refers to. Waits for that while a folder is packed.
    pub fn settle(&self) -> Result<()> {
        self.land()?;
        let writer = self.writer.lock();
        self.settle_with(&writer)
    }

    pub(crate) fn settle_with(&self, _writer: &MutexGuard<'_, ()>) -> Result<()> {
        self.land()?;
        self.ids("SELECT id FROM pack WHERE state = 2")?.into_iter().try_for_each(|id| self.forget(id))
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
        let _ = std::fs::remove_file(self.note(id));
        Ok(())
    }
}

/// Is there something in the place of `folder`? What the Finder leaves in an empty folder is nothing; what cannot be read
/// may be anything.
pub(crate) fn has_something(folder: &Path) -> bool {
    let link = || folder.symlink_metadata().is_ok_and(|m| m.is_symlink());
    match std::fs::read_dir(folder) {
        Ok(d) => d.into_iter().any(|e| e.map_or(true, |e| e.file_name() != ".DS_Store")),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound || link(),
    }
}

/// The hash of a piece as the index has it. One that turned out to be damaged has more behind it, so that nobody finds it by
/// its hash.
pub(crate) fn hash(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Hash> {
    let all: Vec<u8> = r.get(i)?;
    all.first_chunk().copied().ok_or(rusqlite::Error::InvalidColumnType(i, "hash".into(), rusqlite::types::Type::Blob))
}

/// A folder as the index knows it.
pub(crate) fn name(folder: &Path) -> Result<&str> { folder.to_str().ok_or_else(|| Error::Refused(format!("{} has a name that is no text", folder.display()))) }

pub(crate) fn get(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<u64> { r.get::<_, i64>(i).map(|n| u64::try_from(n).unwrap_or(0)) }

pub(crate) fn write_entries(e: &[Entry]) -> Result<Vec<u8>> {
    let raw = rmp_serde::to_vec(e).map_err(|e| Error::Refused(e.to_string()))?;
    let mut z = zstd::bulk::Compressor::new(9).map_err(at(Path::new("entries")))?;
    // Whoever reads it learns when the disk changed something.
    z.include_checksum(true).and_then(|()| z.compress(&raw)).map_err(at(Path::new("entries")))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Job;

    /// What a machine that went down leaves behind after `change`, when `build` had just been restored: `whole` says whether
    /// everything had reached the disk.
    fn after_a_restart(state: i64, change: impl Fn(&Path)) -> (tempfile::TempDir, PathBuf, Store) {
        let t = tempfile::tempdir().unwrap();
        let folder = t.path().join("build");
        std::fs::create_dir(&folder).unwrap();
        for f in ["old", "older"] {
            std::fs::write(folder.join(f), f.repeat(50_000)).unwrap();
        }
        let dir = t.path().join("store");
        let store = Store::open_as(&dir, "monday".into()).unwrap();
        let job = Job { folder: &folder, owner: "a", project: "p", language: "x", level: 3, leave_out: &[], again: true, threads: 2, used_ms: 0 };
        let packed = store.pack(&job, &|_| true).unwrap();
        store.swap(&packed, &|_| true).unwrap();
        store.unpack(&folder, 2).unwrap().unwrap();
        store.db.lock().execute("UPDATE pack SET state = ?1", [state]).unwrap();
        change(&folder);
        drop(store);
        let store = Store::open_as(&dir, "tuesday".into()).unwrap();
        (t, folder, store)
    }

    #[test]
    fn what_was_written_after_a_restore_stays_when_the_machine_starts_again() {
        for state in [BACK, COMING] {
            let (_t, folder, store) = after_a_restart(state, |f| {
                std::fs::write(f.join("new"), "made since").unwrap();
                std::fs::write(f.join("old"), "changed since").unwrap();
                std::fs::remove_file(f.join("older")).unwrap();
            });
            assert!(!store.has(&folder).unwrap());
            store.settle().unwrap();
            assert_eq!(store.totals().unwrap().distinct, 0);
            assert_eq!((std::fs::read(folder.join("new")).unwrap(), std::fs::read(folder.join("old")).unwrap()), (b"made since".to_vec(), b"changed since".to_vec()));
            assert!(!folder.join("older").exists());
        }
    }

    #[test]
    fn a_restored_folder_that_did_not_reach_the_disk_is_restored_again() {
        // As long and as old as it should be, but not what was written; or not there at all.
        let empty = |f: &Path| {
            let p = f.join("old");
            let at = p.metadata().unwrap().modified().unwrap();
            std::fs::write(&p, vec![0; 150_000]).unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
        };
        let gone = |f: &Path| std::fs::remove_dir_all(f).unwrap();
        for (state, change) in [(BACK, &empty as &dyn Fn(&Path)), (COMING, &empty), (BACK, &gone), (COMING, &gone)] {
            let (_t, folder, store) = after_a_restart(state, change);
            assert!(store.has(&folder).unwrap() && !folder.join("old").exists(), "{state}");
            store.unpack(&folder, 2).unwrap().unwrap();
            assert_eq!(std::fs::read(folder.join("old")).unwrap(), "old".repeat(50_000).into_bytes());
            assert_eq!(std::fs::read(folder.join("older")).unwrap(), "older".repeat(50_000).into_bytes());
        }
    }

    /// What the disk lost is made again; what somebody made since stays.
    #[test]
    fn what_was_written_since_stays_when_the_rest_did_not_reach_the_disk() {
        for state in [BACK, COMING, FILLING] {
            let (_t, folder, store) = after_a_restart(state, |f| {
                std::fs::write(f.join("new.png"), "made since").unwrap();
                std::fs::write(f.join("older"), "changed since").unwrap();
                let p = f.join("old");
                let at = p.metadata().unwrap().modified().unwrap();
                std::fs::write(&p, vec![0; 150_000]).unwrap();
                std::fs::File::options().write(true).open(&p).unwrap().set_modified(at).unwrap();
            });
            store.unpack(&folder, 2).unwrap().unwrap();
            assert_eq!((std::fs::read(folder.join("new.png")).unwrap(), std::fs::read(folder.join("older")).unwrap()), (b"made since".to_vec(), b"changed since".to_vec()), "{state}");
            assert_eq!(std::fs::read(folder.join("old")).unwrap(), "old".repeat(50_000).into_bytes(), "{state}");
        }
    }

    /// Killed while the files came one after the other: the rest of them comes the next time.
    #[test]
    fn a_folder_that_was_filled_in_part_is_filled_further() {
        let (_t, folder, store) = after_a_restart(FILLING, |f| std::fs::remove_file(f.join("older")).unwrap());
        assert!(store.has(&folder).unwrap());
        store.db.lock().execute("UPDATE pack SET state = 5", []).unwrap();
        let dir = store.dir.clone();
        drop(store);
        let store = Store::open_as(&dir, "tuesday".into()).unwrap();
        store.unpack(&folder, 2).unwrap().unwrap();
        assert_eq!(std::fs::read(folder.join("older")).unwrap(), "older".repeat(50_000).into_bytes());
    }

    #[test]
    fn a_folder_that_was_never_put_in_its_place_is_still_packed() {
        let (_t, folder, store) = after_a_restart(COMING, |f| std::fs::remove_dir_all(f).unwrap());
        store.db.lock().execute("UPDATE pack SET state = 3", []).unwrap();
        let dir = store.dir.clone();
        drop(store);
        let store = Store::open_as(&dir, "tuesday".into()).unwrap();
        assert!(store.has(&folder).unwrap());
    }

    #[test]
    fn a_restored_folder_counts_also_while_another_is_packed() {
        let (_t, _folder, store) = after_a_restart(BACK, |_| {});
        let packing = store.writer.lock();
        std::thread::scope(|s| {
            s.spawn(|| store.settle().unwrap());
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let landed = loop {
                if !store.ids("SELECT id FROM pack WHERE state = 2").unwrap().is_empty() {
                    break true;
                }
                if std::time::Instant::now() > end {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            drop(packing);
            assert!(landed, "it waited for the other one");
        });
    }

    #[test]
    fn a_full_disk_is_told_apart() {
        let error = |n| Error::Io { path: "x".into(), source: std::io::Error::from_raw_os_error(n) }.full(Path::new("/"), 7);
        assert!(matches!(error(libc::ENOSPC), Error::NoSpace { needs: 7, .. }));
        assert!(matches!(error(libc::EACCES), Error::Io { .. }));
    }
}
