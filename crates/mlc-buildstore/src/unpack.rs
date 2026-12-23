//! Taking a folder out of the store.

use crate::pack::{is_hole, quietly, take_out, takes};
use crate::store::{BACK, COMING, DROPPED, Hash, PACKED, Store, distinct, get, has_something, name, read_entries};
use crate::tree::{self, Entry, What};
use crate::{Error, Result, at};
use rayon::prelude::*;
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A piece and where it is in its frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Place {
    pub id: u64,
    pub off: u32,
    pub len: u32,
    pub hash: Hash,
}

/// Pieces that were compressed together (those somebody asked for).
pub(crate) struct Frame {
    pub segment: i64,
    pub off: u64,
    pub len: u64,
    pub raw: u64,
    pub pieces: Vec<Place>,
}

/// A folder that is back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpacked {
    pub files: u64,
    pub len: u64,
}

/// Why a frame gave nothing.
pub(crate) enum Bad {
    /// It is not what was written; the reason, in words.
    Rotten(String),
    /// Reading or writing failed, which says nothing about the frame.
    Failed(Error),
}

/// Read a frame and give each of its pieces to `take`, once it was compared with its hash.
pub(crate) fn check(path: &Path, f: &Frame, mut take: impl FnMut(usize, &[u8]) -> Result<()>) -> Result<(), Bad> {
    use std::io::ErrorKind::{NotFound, UnexpectedEof};
    let gone = |e: std::io::Error| {
        // A disk that cannot read it any more (EIO) has lost it as well.
        if matches!(e.kind(), NotFound | UnexpectedEof) || e.raw_os_error() == Some(libc::EIO) { Bad::Rotten(e.to_string()) } else { Bad::Failed(at(path)(e)) }
    };
    let file = File::open(path).map_err(gone)?;
    crate::sys::uncached(&file);
    let mut small = vec![0u8; f.len as usize];
    file.read_exact_at(&mut small, f.off).map_err(gone)?;
    let raw = zstd::bulk::decompress(&small, f.raw as usize).map_err(|e| Bad::Rotten(e.to_string()))?;
    for (i, p) in f.pieces.iter().enumerate() {
        let bytes = raw.get(p.off as usize..(p.off + p.len) as usize).ok_or_else(|| Bad::Rotten("a piece is too short".into()))?;
        if *blake3::hash(bytes).as_bytes() != p.hash {
            return Err(Bad::Rotten("a piece is not what was stored".into()));
        }
        take(i, bytes).map_err(Bad::Failed)?;
    }
    Ok(())
}

/// Where a piece goes: the entry, and the place in its file.
type Use = (u32, u64);

impl Store {
    /// The frames with these pieces (`ids` in order), in the order they are on the disk.
    pub(crate) fn frames_of(&self, ids: &[u64]) -> Result<Vec<Frame>> {
        let db = self.db.lock();
        let mut q = db.prepare_cached("SELECT id, hash, frame, off, len FROM piece WHERE id BETWEEN ?1 AND ?2")?;
        let mut by_frame: HashMap<i64, Vec<Place>> = HashMap::new();
        let mut rest = ids;
        while let Some(first) = rest.first() {
            let n = rest.iter().enumerate().take_while(|(i, id)| **id == first + *i as u64).count();
            let mut rows = q.query(params![*first as i64, (first + n as u64 - 1) as i64])?;
            while let Some(r) = rows.next()? {
                let hash: Hash = r.get(1)?;
                by_frame.entry(r.get(2)?).or_default().push(Place { id: get(r, 0)?, off: r.get(3)?, len: r.get(4)?, hash });
            }
            rest = &rest[n..];
        }
        let mut frame = db.prepare_cached("SELECT segment, off, len, raw FROM frame WHERE id = ?1")?;
        let mut out = Vec::with_capacity(by_frame.len());
        for (id, pieces) in by_frame {
            out.push(frame.query_row([id], |r| Ok(Frame { segment: r.get(0)?, off: get(r, 1)?, len: get(r, 2)?, raw: get(r, 3)?, pieces }))?);
        }
        out.sort_by_key(|f| (f.segment, f.off));
        Ok(out)
    }

    /// Make `folder` again as it was packed. `None`: it is not packed, or there is something in its place (which wins).
    /// A damaged pack is dropped and nothing is left in the place; with any other error it stays packed.
    /// [`Store::settle`] afterwards, when nobody waits.
    pub fn unpack(&self, folder: &Path, threads: usize) -> Result<Option<Unpacked>> {
        let row: Option<(i64, Vec<u8>, [u64; 3])> = self
            .db
            .lock()
            .query_row("SELECT id, entries, len, files, takes FROM pack WHERE folder = ?1 AND state = 0", [name(folder)?], |r| Ok((r.get(0)?, r.get(1)?, [get(r, 2)?, get(r, 3)?, get(r, 4)?])))
            .optional()?;
        let Some((id, entries, [len, files, takes])) = row else { return Ok(None) };
        if has_something(folder) {
            self.set_state(id, DROPPED)?;
            return Ok(None);
        }
        // The project may be laid out without this part of it just now: the pack waits.
        if !folder.parent().is_some_and(Path::is_dir) {
            return Ok(None);
        }
        let made = read_entries(&entries).map_err(|why| Error::Damaged { folder: folder.to_path_buf(), why }).and_then(|e| self.make(folder, &e, takes, threads));
        let making = match made {
            Ok(m) => m,
            Err(e) => {
                if matches!(e, Error::Damaged { .. }) {
                    self.set_state(id, DROPPED)?;
                }
                return Err(e);
            }
        };
        let placed = self.set_state(id, COMING).and_then(|()| self.place(folder, &making));
        if let Err(e) = placed {
            let _ = tree::remove(&making);
            self.set_state(id, PACKED)?;
            return Err(e.full(&self.dir, takes));
        }
        self.set_state(id, BACK)?;
        Ok(Some(Unpacked { files, len }))
    }

    /// Put `entries` of its pack in the place of `folder`; the pack is not touched.
    pub(crate) fn bring_only(&self, folder: &Path, entries: &[Entry], threads: usize) -> Result<()> {
        if has_something(folder) {
            return Err(Error::Refused(format!("there is something else in {}", folder.display())));
        }
        let making = self.make(folder, entries, takes(entries), threads)?;
        self.place(folder, &making).inspect_err(|_| drop(tree::remove(&making)))
    }

    fn place(&self, folder: &Path, making: &Path) -> Result<()> {
        if folder.exists() {
            take_out(folder, &self.making())?;
        }
        quietly(folder, || tree::moving(making, folder, || std::fs::rename(making, folder)))
    }

    /// Make `entries` beside the store. Nothing is left of it when that fails.
    fn make(&self, folder: &Path, entries: &[Entry], takes: u64, threads: usize) -> Result<PathBuf> {
        if let Some(free) = crate::free(&self.dir)
            && free < takes + (256 << 20)
        {
            return Err(Error::NoSpace { needs: takes, free });
        }
        let making = self.making();
        match self.write(folder, &making, entries, threads) {
            Ok(()) => Ok(making),
            Err(e) => {
                let e = e.full(&self.dir, takes);
                let _ = tree::remove(&making);
                Err(e)
            }
        }
    }

    fn write(&self, folder: &Path, making: &Path, entries: &[Entry], threads: usize) -> Result<()> {
        let damaged = |why: &str| Error::Damaged { folder: folder.to_path_buf(), why: why.into() };
        // Nothing of a pack may lead out of its folder.
        if entries.iter().skip(1).any(|e| e.path.is_empty() || e.path[0] == b'/' || e.path.split(|b| *b == b'/').any(|p| p == b".." || p.is_empty())) {
            return Err(damaged("a path in it is none"));
        }
        let paths: Vec<PathBuf> = entries.iter().map(|e| tree::path_in(making, &e.path)).collect();
        for (e, p) in entries.iter().zip(&paths) {
            if e.what == What::Folder {
                std::fs::create_dir(p).map_err(at(p))?;
            }
        }
        // Which file wants a piece where, and how many it still waits for.
        let _shared = self.segments.read();
        let ids = distinct(entries);
        let frames = self.frames_of(&ids)?;
        let mut lens = vec![0u32; ids.len()];
        let mut found = 0;
        let place = |id: u64| ids.binary_search(&id).ok();
        for p in frames.iter().flat_map(|f| &f.pieces) {
            if let Some(i) = place(p.id) {
                lens[i] = p.len;
                found += 1;
            }
        }
        if found != ids.len() {
            return Err(damaged("pieces are missing"));
        }
        let mut uses: Vec<Vec<Use>> = vec![Vec::new(); ids.len()];
        let waits: Vec<AtomicU32> = entries.iter().map(|_| AtomicU32::new(0)).collect();
        for (n, e) in entries.iter().enumerate() {
            let What::File { len, pieces } = &e.what else { continue };
            let (mut off, mut count) = (0u64, 0u32);
            for id in pieces.iter().flat_map(|(first, n)| *first..*first + u64::from(*n)) {
                let i = place(id).ok_or_else(|| damaged("pieces are missing"))?;
                uses[i].push((n as u32, off));
                off += u64::from(lens[i]);
                count += 1;
            }
            if off != *len {
                return Err(damaged("a file has another length"));
            }
            waits[n].store(count, Ordering::Relaxed);
        }
        crate::pool(threads, false)?.install(|| {
            // Empty files wait for no piece.
            entries.par_iter().enumerate().filter(|(_, e)| matches!(e.what, What::File { len: 0, .. })).try_for_each(|(i, e)| {
                File::create_new(&paths[i]).and_then(|_| tree::dress(&paths[i], e)).map_err(at(&paths[i]))
            })?;
            frames.par_iter().try_for_each(|f| {
                let mut open: Option<(u32, File)> = None;
                let checked = check(&self.segment(f.segment), f, |i, bytes| {
                    for (n, off) in place(f.pieces[i].id).map(|i| uses[i].as_slice()).unwrap_or_default() {
                        let path = &paths[*n as usize];
                        if open.as_ref().is_none_or(|(o, _)| o != n) {
                            open = Some((*n, File::options().write(true).create(true).truncate(false).mode(0o600).open(path).map_err(at(path))?));
                        }
                        let Some((_, file)) = &open else { unreachable!("opened above") };
                        if !is_hole(bytes) {
                            file.write_all_at(bytes, *off).map_err(at(path))?;
                        } else if let What::File { len, .. } = entries[*n as usize].what
                            && off + bytes.len() as u64 == len
                        {
                            // Nothing is written behind it that would make the file long enough.
                            file.set_len(len).map_err(at(path))?;
                        }
                        // The last of its pieces, whichever thread has it.
                        if waits[*n as usize].fetch_sub(1, Ordering::AcqRel) == 1 {
                            open = None;
                            tree::dress(path, &entries[*n as usize]).map_err(at(path))?;
                        }
                    }
                    Ok(())
                });
                checked.map_err(|bad| self.bad(folder, f, bad))
            })
        })?;
        for (e, p) in entries.iter().zip(&paths) {
            match &e.what {
                What::Link(to) => std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(to), p).and_then(|()| tree::dress(p, e)).map_err(at(p))?,
                What::Same(first) => {
                    let first = paths.get(*first as usize).ok_or_else(|| damaged("a link leads nowhere"))?;
                    std::fs::hard_link(first, p).map_err(at(p))?;
                }
                What::Folder | What::File { .. } => {}
            }
        }
        // From the inside out: whatever is made in a folder changes its time.
        for (e, p) in entries.iter().zip(&paths).rev() {
            if e.what == What::Folder {
                tree::dress(p, e).map_err(at(p))?;
            }
        }
        Ok(())
    }
}
