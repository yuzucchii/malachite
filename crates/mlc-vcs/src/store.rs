//! Content-addressed object store.
//!
//! * Objects are hashed with BLAKE3 over `[kind byte] ++ body` and stored
//!   zstd-compressed (small or incompressible objects are stored raw).
//! * Every writer appends to its **own** segment file
//!   (`objects/seg-<writer>-<n>`), so concurrent writers never contend on a
//!   file. A record is `[hash 32][len u32 LE][flags u8][payload len bytes]`.
//!   Flags: bit 0 = zstd (payload is `[raw len u32 LE][zstd frame]`),
//!   bits 4..8 = object kind.
//! * An in-memory `DashMap<ObjectId, Loc>` index is rebuilt on open by scanning
//!   the segments, starting from the offsets saved in `objects/index.ckpt`.
//! * Reads go through a (lazily refreshed) read-only mmap of each segment.

use crate::error::{IoCtx, Result, VcsError};
use crate::id::{IdBuildHasher, ObjectId, ObjectKind};
use dashmap::DashMap;
use memmap2::Mmap;
use parking_lot::{Mutex, RwLock};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const HEADER: usize = 32 + 4 + 1;
const FLAG_ZSTD: u8 = 1;
const SEGMENT_MAX: u64 = 512 << 20;
const COMPRESS_MIN: usize = 64;
const CKPT_MAGIC: &[u8; 8] = b"MLCIDX01";
const CKPT_NAME: &str = "index.ckpt";

#[derive(Clone, Copy, Debug)]
struct Loc {
    seg: u32,
    /// Offset of the payload (after the header).
    off: u64,
    len: u32,
    flags: u8,
}

struct Segment {
    name: String,
    path: PathBuf,
    map: RwLock<Option<Arc<Mmap>>>,
}

struct Writer {
    seg: u32,
    file: File,
    len: u64,
    writer: String,
    n: u32,
    dirty: bool,
    compressor: zstd::bulk::Compressor<'static>,
    buf: Vec<u8>,
}

/// Statistics about an [`ObjectStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub objects: u64,
    pub segments: u64,
    pub bytes_written: u64,
}

/// The object store. `Send + Sync`; share it behind an `Arc` (the [`crate::Repo`] does).
pub struct ObjectStore {
    dir: PathBuf,
    index: DashMap<ObjectId, Loc, IdBuildHasher>,
    segments: RwLock<Vec<Arc<Segment>>>,
    pool: Mutex<Vec<Writer>>,
    session: String,
    next_writer: AtomicU64,
    level: i32,
    bytes_written: AtomicU64,
    new_objects: AtomicU64,
}

thread_local! {
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

impl ObjectStore {
    /// Open (or create) the store in `dir`, rebuilding the index.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_level(dir, 3)
    }

    /// Like [`ObjectStore::open`] with an explicit zstd level.
    pub fn open_with_level(dir: impl AsRef<Path>, level: i32) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).at(&dir)?;
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .at(&dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("seg-"))
            .collect();
        names.sort();
        let segments: Vec<Arc<Segment>> = names
            .iter()
            .map(|n| Arc::new(Segment { name: n.clone(), path: dir.join(n), map: RwLock::new(None) }))
            .collect();
        let store = ObjectStore {
            index: DashMap::with_hasher(IdBuildHasher::default()),
            segments: RwLock::new(segments),
            pool: Mutex::new(Vec::new()),
            session: session_id(),
            next_writer: AtomicU64::new(0),
            level,
            bytes_written: AtomicU64::new(0),
            new_objects: AtomicU64::new(0),
            dir,
        };
        store.rebuild_index()?;
        Ok(store)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn rebuild_index(&self) -> Result<()> {
        let segs = self.segments.read().clone();
        let mut start = vec![0u64; segs.len()];
        if let Some(ck) = self.load_checkpoint(&segs) {
            for (i, s) in ck.into_iter().enumerate() {
                start[i] = s;
            }
        } else {
            self.index.clear();
        }
        for (i, seg) in segs.iter().enumerate() {
            let len = std::fs::metadata(&seg.path).at(&seg.path)?.len();
            if len <= start[i] {
                continue;
            }
            let f = File::open(&seg.path).at(&seg.path)?;
            // SAFETY: segments are append-only and never truncated while open.
            let map = unsafe { Mmap::map(&f) }.at(&seg.path)?;
            let mut pos = start[i] as usize;
            while pos + HEADER <= map.len() {
                let mut h = [0u8; 32];
                h.copy_from_slice(&map[pos..pos + 32]);
                let plen = u32::from_le_bytes(map[pos + 32..pos + 36].try_into().unwrap());
                let flags = map[pos + 36];
                let end = pos + HEADER + plen as usize;
                if end > map.len() {
                    break; // torn tail
                }
                self.index.entry(ObjectId(h)).or_insert(Loc {
                    seg: i as u32,
                    off: (pos + HEADER) as u64,
                    len: plen,
                    flags,
                });
                pos = end;
            }
        }
        Ok(())
    }

    /// Returns per-segment scanned offsets (indexed like `segs`) after loading entries.
    fn load_checkpoint(&self, segs: &[Arc<Segment>]) -> Option<Vec<u64>> {
        let path = self.dir.join(CKPT_NAME);
        let data = std::fs::read(&path).ok()?;
        let mut r = Reader { d: &data, p: 0 };
        if r.take(8)? != CKPT_MAGIC {
            return None;
        }
        let nseg = r.u32()? as usize;
        let mut map_idx = Vec::with_capacity(nseg); // ckpt seg idx -> current idx
        let mut start = vec![0u64; segs.len()];
        for _ in 0..nseg {
            let nlen = r.u16()? as usize;
            let name = std::str::from_utf8(r.take(nlen)?).ok()?.to_string();
            let scanned = r.u64()?;
            let cur = segs.iter().position(|s| s.name == name)?;
            let flen = std::fs::metadata(&segs[cur].path).ok()?.len();
            if flen < scanned {
                return None;
            }
            start[cur] = scanned;
            map_idx.push(cur as u32);
        }
        let n = r.u64()? as usize;
        self.index.clear();
        for _ in 0..n {
            let mut h = [0u8; 32];
            h.copy_from_slice(r.take(32)?);
            let seg = r.u32()? as usize;
            let off = r.u64()?;
            let len = r.u32()?;
            let flags = r.take(1)?[0];
            let seg = *map_idx.get(seg)?;
            self.index.insert(ObjectId(h), Loc { seg, off, len, flags });
        }
        Some(start)
    }

    /// Persist the index so the next open only scans new data.
    pub fn checkpoint(&self) -> Result<()> {
        let segs = self.segments.read().clone();
        let mut ends = vec![0u64; segs.len()];
        let mut entries = Vec::with_capacity(self.index.len() * 49 + 64);
        let mut n = 0u64;
        for e in self.index.iter() {
            let loc = *e.value();
            if loc.seg as usize >= segs.len() {
                continue;
            }
            let end = loc.off + loc.len as u64;
            if end > ends[loc.seg as usize] {
                ends[loc.seg as usize] = end;
            }
            entries.extend_from_slice(&e.key().0);
            entries.extend_from_slice(&loc.seg.to_le_bytes());
            entries.extend_from_slice(&loc.off.to_le_bytes());
            entries.extend_from_slice(&loc.len.to_le_bytes());
            entries.push(loc.flags);
            n += 1;
        }
        let mut out = Vec::with_capacity(entries.len() + 1024);
        out.extend_from_slice(CKPT_MAGIC);
        out.extend_from_slice(&(segs.len() as u32).to_le_bytes());
        for (i, s) in segs.iter().enumerate() {
            out.extend_from_slice(&(s.name.len() as u16).to_le_bytes());
            out.extend_from_slice(s.name.as_bytes());
            out.extend_from_slice(&ends[i].to_le_bytes());
        }
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&entries);
        crate::fsutil::atomic_write(&self.dir.join(CKPT_NAME), &out)?;
        self.new_objects.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Number of objects written since the last checkpoint.
    pub fn objects_since_checkpoint(&self) -> u64 {
        self.new_objects.load(Ordering::Relaxed)
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.index.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn stats(&self) -> StoreStats {
        StoreStats {
            objects: self.index.len() as u64,
            segments: self.segments.read().len() as u64,
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
        }
    }

    /// Store an object using a pooled writer. Returns its id (dedup'd).
    pub fn put(&self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::compute(kind, body);
        if self.index.contains_key(&id) {
            return Ok(id);
        }
        let mut w = self.take_writer()?;
        let r = self.write_record(&mut w, id, kind, body);
        self.pool.lock().push(w);
        r.map(|_| id)
    }

    /// Open an exclusive write session (its own segment writer) — use this for
    /// a batch of writes followed by [`WriteSession::sync`].
    pub fn writer(&self) -> WriteSession<'_> {
        WriteSession { store: self, w: None }
    }

    /// fsync every pooled writer that has unsynced data.
    pub fn sync(&self) -> Result<()> {
        let mut pool = self.pool.lock();
        for w in pool.iter_mut() {
            if w.dirty {
                crate::fsutil::fsync(&w.file).at(self.dir.join(&w.writer))?;
                w.dirty = false;
            }
        }
        Ok(())
    }

    fn take_writer(&self) -> Result<Writer> {
        if let Some(w) = self.pool.lock().pop() {
            return Ok(w);
        }
        let n = self.next_writer.fetch_add(1, Ordering::Relaxed);
        let writer = format!("{}{:04x}", self.session, n);
        let compressor = zstd::bulk::Compressor::new(self.level).map_err(VcsError::IoPlain)?;
        self.new_segment(writer, 0, compressor)
    }

    fn new_segment(&self, writer: String, n: u32, compressor: zstd::bulk::Compressor<'static>) -> Result<Writer> {
        let name = format!("seg-{writer}-{n:04}");
        let path = self.dir.join(&name);
        let file = OpenOptions::new().create_new(true).append(true).open(&path).at(&path)?;
        let mut segs = self.segments.write();
        let seg = segs.len() as u32;
        segs.push(Arc::new(Segment { name, path, map: RwLock::new(None) }));
        Ok(Writer { seg, file, len: 0, writer, n, dirty: false, compressor, buf: Vec::new() })
    }

    fn write_record(&self, w: &mut Writer, id: ObjectId, kind: ObjectKind, body: &[u8]) -> Result<()> {
        let mut flags = (kind as u8) << 4;
        w.buf.clear();
        w.buf.extend_from_slice(&id.0);
        w.buf.extend_from_slice(&[0u8; 5]); // len + flags placeholder
        let mut stored_raw = true;
        if body.len() >= COMPRESS_MIN {
            let c = w.compressor.compress(body).map_err(VcsError::IoPlain)?;
            if c.len() + 4 < body.len() {
                w.buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
                w.buf.extend_from_slice(&c);
                flags |= FLAG_ZSTD;
                stored_raw = false;
            }
        }
        if stored_raw {
            w.buf.extend_from_slice(body);
        }
        let plen = (w.buf.len() - HEADER) as u32;
        w.buf[32..36].copy_from_slice(&plen.to_le_bytes());
        w.buf[36] = flags;
        if w.len > 0 && w.len + w.buf.len() as u64 > SEGMENT_MAX {
            if w.dirty {
                let _ = crate::fsutil::fsync(&w.file);
            }
            let comp = std::mem::replace(&mut w.compressor, zstd::bulk::Compressor::new(self.level)?);
            let buf = std::mem::take(&mut w.buf);
            let mut nw = self.new_segment(w.writer.clone(), w.n + 1, comp)?;
            nw.buf = buf;
            *w = nw;
        }
        w.file.write_all(&w.buf).at(self.dir.join(&w.writer))?;
        let loc = Loc { seg: w.seg, off: w.len + HEADER as u64, len: plen, flags };
        w.len += w.buf.len() as u64;
        w.dirty = true;
        self.bytes_written.fetch_add(w.buf.len() as u64, Ordering::Relaxed);
        self.new_objects.fetch_add(1, Ordering::Relaxed);
        self.index.insert(id, loc);
        Ok(())
    }

    /// Read an object; returns its kind and body.
    pub fn get(&self, id: &ObjectId) -> Result<(ObjectKind, Vec<u8>)> {
        let loc = *self.index.get(id).ok_or_else(|| VcsError::NotFound(format!("object {id}")))?;
        let seg = self
            .segments
            .read()
            .get(loc.seg as usize)
            .cloned()
            .ok_or_else(|| VcsError::Corrupt(format!("segment {} missing", loc.seg)))?;
        let end = loc.off + loc.len as u64;
        let map = {
            let g = seg.map.read();
            g.as_ref().filter(|m| m.len() as u64 >= end).cloned()
        };
        let map = match map {
            Some(m) => m,
            None => {
                let mut g = seg.map.write();
                match g.as_ref().filter(|m| m.len() as u64 >= end) {
                    Some(m) => m.clone(),
                    None => {
                        let f = File::open(&seg.path).at(&seg.path)?;
                        // SAFETY: segments are append-only; bytes below `end` never change.
                        let m = Arc::new(unsafe { Mmap::map(&f) }.at(&seg.path)?);
                        if (m.len() as u64) < end {
                            return Err(VcsError::Corrupt(format!("object {id} beyond end of {}", seg.name)));
                        }
                        *g = Some(m.clone());
                        m
                    }
                }
            }
        };
        let kind = ObjectKind::from_u8(loc.flags >> 4)
            .ok_or_else(|| VcsError::Corrupt(format!("object {id} has bad kind")))?;
        let bytes = &map[loc.off as usize..end as usize];
        let body = if loc.flags & FLAG_ZSTD != 0 {
            if bytes.len() < 4 {
                return Err(VcsError::Corrupt(format!("object {id} truncated")));
            }
            let raw = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            DECOMPRESSOR.with(|d| -> Result<Vec<u8>> {
                let mut d = d.borrow_mut();
                if d.is_none() {
                    *d = Some(zstd::bulk::Decompressor::new()?);
                }
                let out = d.as_mut().unwrap().decompress(&bytes[4..], raw)?;
                Ok(out)
            })?
        } else {
            bytes.to_vec()
        };
        Ok((kind, body))
    }

    /// Read an object and check its kind.
    pub fn get_kind(&self, id: &ObjectId, kind: ObjectKind) -> Result<Vec<u8>> {
        let (k, body) = self.get(id)?;
        if k != kind {
            return Err(VcsError::Corrupt(format!("object {id} is a {k:?}, expected {kind:?}")));
        }
        Ok(body)
    }

    /// Re-hash an object and compare against its id.
    pub fn verify(&self, id: &ObjectId) -> Result<bool> {
        let (k, body) = self.get(id)?;
        Ok(ObjectId::compute(k, &body) == *id)
    }
}

/// An exclusive writer (own segment). Returned to the pool on drop.
pub struct WriteSession<'a> {
    store: &'a ObjectStore,
    w: Option<Writer>,
}

impl WriteSession<'_> {
    pub fn put(&mut self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::compute(kind, body);
        if self.store.index.contains_key(&id) {
            return Ok(id);
        }
        if self.w.is_none() {
            self.w = Some(self.store.take_writer()?);
        }
        self.store.write_record(self.w.as_mut().unwrap(), id, kind, body)?;
        Ok(id)
    }

    /// fsync this session's segment.
    pub fn sync(&mut self) -> Result<()> {
        if let Some(w) = self.w.as_mut()
            && w.dirty
        {
            crate::fsutil::fsync(&w.file).at(self.store.dir.join(&w.writer))?;
            w.dirty = false;
        }
        Ok(())
    }
}

impl Drop for WriteSession<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.w.take() {
            self.store.pool.lock().push(w);
        }
    }
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.d.get(self.p..self.p + n)?;
        self.p += n;
        Some(s)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

fn session_id() -> String {
    let mut h = blake3::Hasher::new();
    h.update(&std::process::id().to_le_bytes());
    h.update(&mlc_protocol::now_ms().to_le_bytes());
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    h.update(&t.as_nanos().to_le_bytes());
    static C: AtomicU64 = AtomicU64::new(0);
    h.update(&C.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    crate::id::to_hex(&h.finalize().as_bytes()[..6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_reopen() {
        let d = tempfile::tempdir().unwrap();
        let big = vec![b'x'; 10_000];
        let (a, b) = {
            let s = ObjectStore::open(d.path()).unwrap();
            let a = s.put(ObjectKind::Blob, b"hello").unwrap();
            let b = s.put(ObjectKind::Blob, &big).unwrap();
            assert_eq!(s.put(ObjectKind::Blob, b"hello").unwrap(), a);
            assert_eq!(s.get(&a).unwrap(), (ObjectKind::Blob, b"hello".to_vec()));
            assert_eq!(s.get(&b).unwrap().1, big);
            (a, b)
        };
        // reopen without checkpoint: full scan
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.get(&a).unwrap().1, b"hello");
        assert_eq!(s.get(&b).unwrap().1, big);
        let c = s.put(ObjectKind::Tree, b"tree-ish").unwrap();
        s.checkpoint().unwrap();
        let e = s.put(ObjectKind::Blob, b"after checkpoint").unwrap();
        drop(s);
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(s.get(&c).unwrap().0, ObjectKind::Tree);
        assert_eq!(s.get(&e).unwrap().1, b"after checkpoint");
        assert!(s.verify(&b).unwrap());
    }

    #[test]
    fn torn_tail_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let a = {
            let s = ObjectStore::open(d.path()).unwrap();
            s.put(ObjectKind::Blob, b"complete").unwrap()
        };
        let seg = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .unwrap()
            .path();
        let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
        f.write_all(&[1u8; 40]).unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s.get(&a).unwrap().1, b"complete");
    }
}
