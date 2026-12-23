//! Putting a folder into the store.

use crate::cut::{self, Sizes};
use crate::store::{DROPPED, Hash, PACKED, RECORDED, Store, name, write_entries};
use crate::sys;
use crate::tree::{self, Entry, Tree, What};
use crate::unpack::{Bad, Frame, Place, check};
use crate::{Error, Go, Result, Step, at};
use rayon::prelude::*;
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

/// New pieces are compressed together until they are this long: short files compress badly alone.
pub(crate) const FRAME: usize = 1 << 20;
/// A file is read and cut in parts of this size, so that a long one keeps all threads busy.
const PART: u64 = 8 << 20;
/// What is in memory at once: as much of the files, and once more as frames.
const BATCH: u64 = 32 << 20;
/// Files looked at in one go (many small ones make no batch).
const BATCH_PARTS: usize = 4096;
/// A file of pieces ends after this many bytes.
const SEGMENT: u64 = 256 << 20;
/// The shortest row of zeros that is worth a hole.
const HOLE: usize = 64 << 10;
/// The disk gives space in blocks of this size (APFS, ext4), …
const BLOCK: u64 = 4096;
/// … and an entry takes about this much besides its contents.
const PER_FILE: u64 = 512;

/// A folder to pack.
pub struct Job<'a> {
    pub folder: &'a Path,
    pub owner: &'a str,
    pub project: &'a str,
    pub language: &'a str,
    /// zstd's: 3 is fast, 10 is small ([`crate::kinds`] and the settings choose).
    pub level: i32,
    /// Parts that only make building again faster (patterns below the folder, [`crate::matches`]): not stored.
    pub leave_out: &'a [String],
    /// All of it can be made again: when it is damaged it goes as a whole, for a tool would take the rest of it for all of it.
    pub again: bool,
    pub threads: usize,
    pub used_ms: mlc_protocol::Millis,
}

/// A folder the store has and that is still there. [`Store::swap`] takes it away.
pub struct Prepared {
    pub folder: PathBuf,
    /// What the store grew by.
    pub added: u64,
    /// The bytes of its files, and what removing the folder frees.
    pub len: u64,
    pub freed: u64,
    id: i64,
    tree: Tree,
    leave_out: Vec<String>,
}

struct Part {
    entry: usize,
    off: u64,
    len: usize,
}

/// The bytes of a part, and the hash and length of each of its pieces.
type Read = (Vec<u8>, Vec<(Hash, u32)>);

struct New {
    raw: Vec<u8>,
    pieces: Vec<Place>,
}

/// Writes frames one behind the other, in as many segments as they need. Dropped before the index has them, they go.
pub(crate) struct Segments<'a> {
    store: &'a Store,
    open: Option<(File, i64, u64)>,
    next: i64,
    pub done: Vec<(i64, u64)>,
    kept: bool,
}

impl<'a> Segments<'a> {
    pub fn new(store: &'a Store) -> Result<Self> {
        let next = store.db.lock().query_row("SELECT coalesce(max(id), 0) + 1 FROM segment", [], |r| r.get(0))?;
        Ok(Self { store, open: None, next, done: Vec::new(), kept: false })
    }

    /// Where `frame` is now: its segment and the place in it.
    pub fn write(&mut self, frame: &[u8]) -> Result<(i64, u64)> {
        if self.open.as_ref().is_some_and(|(_, _, len)| *len >= SEGMENT) {
            self.close()?;
        }
        if self.open.is_none() {
            let id = self.next;
            self.next += 1;
            let path = self.store.segment(id);
            let f = File::options().write(true).create(true).truncate(true).open(&path).map_err(at(&path))?;
            sys::uncached(&f);
            self.open = Some((f, id, 0));
        }
        let Some((f, id, len)) = &mut self.open else { unreachable!("opened above") };
        let path = self.store.segment(*id);
        f.write_all(frame).map_err(at(&path))?;
        let off = *len;
        *len += frame.len() as u64;
        Ok((*id, off))
    }

    /// Everything written is on the disk.
    pub fn close(&mut self) -> Result<()> {
        if let Some((f, id, len)) = self.open.take() {
            self.done.push((id, len));
            f.sync_all().map_err(at(&self.store.segment(id)))?;
        }
        Ok(())
    }

    /// The index has them now.
    pub fn keep(mut self) { self.kept = true; }
}

impl Drop for Segments<'_> {
    fn drop(&mut self) {
        if !self.kept {
            for id in self.done.iter().map(|(id, _)| *id).chain(self.open.iter().map(|(_, id, _)| *id)) {
                let _ = std::fs::remove_file(self.store.segment(id));
            }
        }
    }
}

pub(crate) fn skips(patterns: &[String]) -> impl Fn(&str) -> bool + '_ { move |p| patterns.iter().any(|x| tree::matches(x, p)) }

impl Store {
    /// Store `job.folder` and compare what was stored with it. The folder stays: [`Store::swap`] takes it away.
    pub fn pack(&self, job: &Job<'_>, go: Go<'_>) -> Result<Prepared> { self.pack_now(job, go).map_err(|e| e.full(&self.dir, 1 << 30)) }

    fn pack_now(&self, job: &Job<'_>, go: Go<'_>) -> Result<Prepared> {
        let folder = name(job.folder)?;
        let here = std::fs::metadata(&self.dir).map_err(at(&self.dir))?.dev();
        if std::fs::symlink_metadata(job.folder).map_err(at(job.folder))?.dev() != here {
            return Err(Error::Refused(format!("{folder} is not on the disk of the build store")));
        }
        let writer = self.writer.lock();
        self.settle_with(&writer)?;
        // One that was recorded and never taken away.
        self.recorded(folder)?.into_iter().try_for_each(|id| self.put_back(id, job.folder))?;
        self.settle_with(&writer)?;
        let skip = skips(job.leave_out);
        let mut tree = tree::read(job.folder, &skip)?;
        // What it may take before the folder goes: more than its files never, and less in every build measured.
        if let Some(free) = crate::free(&self.dir)
            && free < tree.len + (1 << 30)
        {
            return Err(Error::NoSpace { needs: tree.len, free });
        }
        let pool = crate::pool(job.threads, true)?;
        let mut segments = Segments::new(self)?;
        let (mut frames, holes) = self.write_pieces(job, &mut tree, &pool, &mut segments, go)?;
        segments.close()?;
        if !go(Step::Written) {
            return Err(Error::Stopped);
        }
        // Read back: the new pieces, and those of other packs this one relies on.
        let new = frames.len();
        let ids = crate::store::distinct(&tree.entries);
        let first_new = frames.iter().flat_map(|f| &f.pieces).map(|p| p.id).min().unwrap_or(u64::MAX);
        let old: Vec<u64> = ids.iter().copied().filter(|id| *id < first_new).collect();
        frames.extend(self.frames_of(&old)?);
        pool.install(|| {
            frames.par_iter().try_for_each(|f| {
                if !go(Step::Working) {
                    return Err(Error::Stopped);
                }
                check(&self.segment(f.segment), f, |_, _| Ok(())).map_err(|bad| self.bad(job.folder, f, bad))
            })
        })?;
        if !go(Step::Compared) {
            return Err(Error::Stopped);
        }
        let added: u64 = frames[..new].iter().map(|f| f.len).sum();
        let id = {
            let mut db = self.db.lock();
            let tx = db.transaction()?;
            {
                let mut segment = tx.prepare("INSERT INTO segment (id, len) VALUES (?1, ?2)")?;
                for (id, len) in &segments.done {
                    segment.execute(params![id, *len as i64])?;
                }
                let mut frame = tx.prepare("INSERT INTO frame (segment, off, len, raw, live, level) VALUES (?1, ?2, ?3, ?4, ?4, ?5)")?;
                let mut piece = tx.prepare("INSERT INTO piece (id, hash, frame, off, len, refs) VALUES (?1, ?2, ?3, ?4, ?5, 1)")?;
                for f in &frames[..new] {
                    let id = frame.insert(params![f.segment, f.off as i64, f.len as i64, f.raw as i64, job.level])?;
                    for p in &f.pieces {
                        piece.execute(params![p.id as i64, p.hash.as_slice(), id, p.off, p.len])?;
                    }
                }
                let mut more = tx.prepare("UPDATE piece SET refs = refs + 1 WHERE id = ?1")?;
                for id in &old {
                    more.execute([*id as i64])?;
                }
            }
            let files = tree.entries.iter().filter(|e| matches!(e.what, What::File { .. } | What::Same(_))).count();
            tx.execute(
                "INSERT INTO pack (folder, owner, project, language, boot, entries, files, len, freed, left_out, added, packed_ms, used_ms, takes, state, again)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    folder,
                    job.owner,
                    job.project,
                    job.language,
                    self.boot,
                    write_entries(&tree.entries)?,
                    files as i64,
                    tree.len as i64,
                    tree.frees as i64,
                    tree.left_out.1 as i64,
                    added as i64,
                    mlc_protocol::now_ms() as i64,
                    job.used_ms as i64,
                    takes(&tree.entries).saturating_sub(holes) as i64,
                    RECORDED,
                    job.again
                ],
            )?;
            let id = tx.last_insert_rowid();
            let note = self.note(id);
            std::fs::write(&note, format!("{}\n{}\n{folder}", job.owner, if job.again { "again" } else { "only here" })).map_err(at(&note))?;
            tx.commit()?;
            id
        };
        segments.keep();
        let p = Prepared { folder: job.folder.to_path_buf(), added, len: tree.len, freed: tree.frees, id, tree, leave_out: job.leave_out.to_vec() };
        if !go(Step::Recorded) {
            self.set_state(p.id, DROPPED)?;
            return Err(Error::Stopped);
        }
        Ok(p)
    }

    /// Take the packed folder out of its place, if it is still what was packed, and remove it. Whoever uses it is the
    /// caller's to know, and to keep out until this returns. Who writes in it all the same is noticed: then it is in its
    /// place again, with what was written.
    pub fn swap(&self, p: &Prepared, go: Go<'_>) -> Result<()> {
        let state: Option<i64> = self.db.lock().query_row("SELECT state FROM pack WHERE id = ?1", [p.id], |r| r.get(0)).optional()?;
        if state != Some(RECORDED) {
            return Err(Error::Changed(p.folder.clone()));
        }
        if !tree::unchanged(&p.folder, &p.tree, &skips(&p.leave_out)) {
            self.set_state(p.id, DROPPED)?;
            return Err(Error::Changed(p.folder.clone()));
        }
        let aside = self.aside(p.id);
        // Of a pack before it that had the same number.
        let free = tree::remove(&aside).map_err(at(&aside));
        if let Err(e) = free.and_then(|()| take_out(&p.folder, &aside)) {
            // It stays where it is, and then it is no pack.
            self.set_state(p.id, DROPPED)?;
            return Err(e);
        }
        // Nobody finds it any more. Who has something of it open can still write; when nobody has, what is seen now is all.
        let still = go(Step::Aside) && crate::in_use(&[&aside]).is_none() && tree::unchanged_in(&aside, &p.tree, &skips(&p.leave_out));
        let counts = if still { self.set_state(p.id, PACKED) } else { Err(Error::Changed(p.folder.clone())) };
        if let Err(e) = counts {
            self.put_back(p.id, &p.folder)?;
            return Err(e);
        }
        go(Step::Moved);
        // What stays of it goes when the store is opened again.
        tree::remove(&aside).unwrap_or_else(|e| tracing::warn!("build store: {}: {e}", aside.display()));
        Ok(())
    }

    /// The folder of a pack that was recorded and does not count is in its place, and the pack is not wanted.
    pub(crate) fn put_back(&self, id: i64, folder: &Path) -> Result<()> {
        let aside = self.aside(id);
        if aside.exists() {
            self.place(folder, &aside, || Ok(()))?;
            // What it left there is in the folder in a newer version.
            tree::remove(&aside).map_err(at(&aside))?;
        }
        self.set_state(id, DROPPED)
    }

    /// Read, cut and compress the files of `tree`; its entries get their pieces. The new frames come back, and how many
    /// bytes of the files are holes ([`is_hole`]).
    fn write_pieces(&self, job: &Job<'_>, tree: &mut Tree, pool: &rayon::ThreadPool, segments: &mut Segments<'_>, go: Go<'_>) -> Result<(Vec<Frame>, u64)> {
        let mut holes = 0;
        let mut next: u64 = self.db.lock().query_row("SELECT coalesce(max(id), 0) + 1 FROM piece", [], |r| crate::store::get(r, 0))?;
        let mut mine: HashMap<Hash, u64> = HashMap::new();
        let mut frames = Vec::new();
        let mut filling = New { raw: Vec::with_capacity(FRAME * 2), pieces: Vec::new() };
        let mut parts = parts(tree).into_iter().peekable();
        while parts.peek().is_some() {
            if !go(Step::Working) {
                return Err(Error::Stopped);
            }
            let (mut batch, mut size) = (Vec::new(), 0);
            while size < BATCH && batch.len() < BATCH_PARTS {
                let Some(p) = parts.next() else { break };
                size += p.len as u64;
                batch.push(p);
            }
            let read: Vec<Read> = pool.install(|| batch.par_iter().map(|p| read_part(&tree::path_in(job.folder, &tree.entries[p.entry].path), p, job.folder)).collect::<Result<_>>())?;
            let mut full = Vec::new();
            {
                let db = self.db.lock();
                let mut find = db.prepare_cached("SELECT id FROM piece WHERE hash = ?1")?;
                for (part, (data, pieces)) in batch.iter().zip(read) {
                    let mut off = 0usize;
                    for (hash, len) in pieces {
                        let bytes = &data[off..off + len as usize];
                        off += len as usize;
                        holes += if is_hole(bytes) { u64::from(len) } else { 0 };
                        let id = match mine.get(&hash) {
                            Some(id) => *id,
                            None => {
                                let known: Option<i64> = find.query_row([hash.as_slice()], |r| r.get(0)).optional()?;
                                let id = known.map_or(next, |id| id as u64);
                                if known.is_none() {
                                    next += 1;
                                    filling.pieces.push(Place { id, off: filling.raw.len() as u32, len, hash });
                                    filling.raw.extend_from_slice(bytes);
                                    if filling.raw.len() >= FRAME {
                                        full.push(std::mem::replace(&mut filling, New { raw: Vec::with_capacity(FRAME * 2), pieces: Vec::new() }));
                                    }
                                }
                                mine.insert(hash, id);
                                id
                            }
                        };
                        let What::File { pieces, .. } = &mut tree.entries[part.entry].what else { unreachable!("parts are of files") };
                        match pieces.last_mut() {
                            Some((first, n)) if *first + u64::from(*n) == id => *n += 1,
                            _ => pieces.push((id, 1)),
                        }
                    }
                }
            }
            self.write_frames(full, job.level, pool, segments, &mut frames)?;
        }
        if !filling.pieces.is_empty() {
            self.write_frames(vec![filling], job.level, pool, segments, &mut frames)?;
        }
        Ok((frames, holes))
    }

    fn write_frames(&self, full: Vec<New>, level: i32, pool: &rayon::ThreadPool, segments: &mut Segments<'_>, frames: &mut Vec<Frame>) -> Result<()> {
        let small: Vec<Vec<u8>> = pool.install(|| full.par_iter().map(|f| zstd::bulk::compress(&f.raw, level)).collect::<std::io::Result<_>>()).map_err(at(&self.dir))?;
        for (f, small) in full.into_iter().zip(small) {
            let (segment, off) = segments.write(&small)?;
            frames.push(Frame { segment, off, len: small.len() as u64, raw: f.raw.len() as u64, pieces: f.pieces });
        }
        Ok(())
    }

    /// What a frame that gave nothing means. One that is not what was written: whatever relies on it has to be made
    /// again, also other packs.
    pub(crate) fn bad(&self, folder: &Path, f: &Frame, bad: Bad) -> Error {
        let why = match bad {
            Bad::Failed(e) => return e,
            Bad::Rotten(why) => why,
        };
        // Nobody finds these pieces any more, so that the next pack stores them anew. Who has them still knows what they were
        // ([`crate::store::hash`]): the disk may read them again another time.
        let forgotten = self.db.lock().execute(
            "UPDATE piece SET hash = CAST(hash || randomblob(8) AS BLOB) WHERE length(hash) = 32 AND frame IN (SELECT id FROM frame WHERE segment = ?1 AND off = ?2)",
            params![f.segment, f.off as i64],
        );
        if let Err(e) = forgotten {
            tracing::warn!("build store: {e}");
        }
        Error::Damaged { folder: folder.to_path_buf(), why }
    }
}

/// Move `folder` to `aside`; its parent does not show that something happened in it.
pub(crate) fn take_out(folder: &Path, aside: &Path) -> Result<()> { quietly(folder, || tree::moving(folder, aside, || std::fs::rename(folder, aside))) }

/// A piece long enough and empty: it comes back as a hole in the file, which takes no space. Programs write files with
/// holes (databases, disk images).
pub(crate) fn is_hole(bytes: &[u8]) -> bool { bytes.len() >= HOLE && bytes.iter().all(|b| *b == 0) }

/// What the disk needs for these, holes included: whole blocks for each file, and something for its name.
pub(crate) fn takes(entries: &[Entry]) -> u64 {
    let of = |e: &Entry| {
        let len = if let What::File { len, .. } = e.what { len.next_multiple_of(BLOCK) } else { 0 };
        len + PER_FILE + e.xattrs.iter().map(|(_, v)| v.len() as u64).sum::<u64>()
    };
    entries.iter().map(of).sum()
}

/// Do something to an entry of a folder and leave the folder's times as they were.
pub(crate) fn quietly(entry: &Path, change: impl FnOnce() -> std::io::Result<()>) -> Result<()> {
    let parent = entry.parent().unwrap_or(entry);
    let before = std::fs::symlink_metadata(parent).map_err(at(parent))?;
    change().map_err(at(entry))?;
    let time = |s: i64, ns: i64| (s, u32::try_from(ns).unwrap_or(0));
    let _ = sys::set_times(parent, time(before.atime(), before.atime_nsec()), time(before.mtime(), before.mtime_nsec()), None);
    Ok(())
}

fn parts(tree: &Tree) -> Vec<Part> {
    let mut out = Vec::new();
    for (entry, e) in tree.entries.iter().enumerate() {
        if let What::File { len, .. } = e.what {
            let mut off = 0;
            while off < len {
                let n = PART.min(len - off);
                out.push(Part { entry, off, len: n as usize });
                off += n;
            }
        }
    }
    out
}

fn read_part(path: &Path, p: &Part, folder: &Path) -> Result<Read> {
    let f = File::open(path).map_err(at(path))?;
    sys::uncached(&f);
    let mut data = vec![0u8; p.len];
    f.read_exact_at(&mut data, p.off).map_err(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { Error::Changed(folder.to_path_buf()) } else { at(path)(e) })?;
    let pieces = cut::pieces(&data, Sizes::default()).map(|x| (*blake3::hash(x).as_bytes(), x.len() as u32)).collect();
    Ok((data, pieces))
}
