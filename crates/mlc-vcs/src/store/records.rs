//! Records as they travel: handed out as they are stored, and checked before
//! one that somebody else sent is stored ([`crate::remote`]).

use super::{FLAG_ZSTD, HEADER, Loc, ObjectStore, WriteSession, decode_payload};
use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::object::{FileVersion, validate};
use bytes::{Buf, Bytes};
use memmap2::Mmap;
use std::borrow::Cow;
use std::io::Read;
use std::ops::Range;
use std::sync::Arc;
use zstd::zstd_safe::{MAGICNUMBER, find_frame_compressed_size};

/// Largest object accepted from another repository.
pub(crate) const MAX_OBJECT: usize = crate::repo::MAX_IMPORT_FILE as usize;
/// Like [`MAX_OBJECT`], for trees.
const MAX_TREE: usize = 16 << 20;
/// Like [`MAX_OBJECT`], for changesets and file versions: every walk over history reads them.
pub(crate) const MAX_CHANGESET: usize = 1 << 20;
/// Memory that unpacking a file piece by piece may take, as a power of two: 8 MiB,
/// which every reader of zstd is asked to have. What we pack ourselves needs less.
const WINDOW_LOG: u32 = 23;
/// Uploads stored at the same time in one repository.
pub(super) const MAX_UPLOADS: usize = 2;
/// Objects that one checkpoint of the index may leave out.
const CHECKPOINT_EVERY: u64 = 10_000;

impl ObjectStore {
    /// Is there an object of this kind? If so it also stays: something is about to
    /// refer to it ([`ObjectStore::touch`]).
    pub(crate) fn has(&self, id: &ObjectId, kind: ObjectKind) -> bool {
        self.index.get(id).and_then(|loc| loc.kind()) == Some(kind) && self.touch(id)
    }

    /// The whole record of an object, straight from the mapped segment.
    pub(crate) fn record(&self, id: &ObjectId) -> Result<Bytes> {
        struct Mapped(Arc<Mmap>, Range<usize>);
        impl AsRef<[u8]> for Mapped {
            fn as_ref(&self) -> &[u8] {
                &self.0[self.1.clone()]
            }
        }
        let (map, loc) = self.locate(id)?;
        let off = loc.off as usize;
        Ok(Bytes::from_owner(Mapped(map, off - HEADER..off + loc.len as usize)))
    }

    /// Where an object is, and its segment mapped at least up to the object's end.
    fn locate(&self, id: &ObjectId) -> Result<(Arc<Mmap>, Loc)> {
        // A repack may move it between the lookup and the read (as in `get`).
        for _ in 0..2 {
            let loc = self.loc(id)?;
            let end = loc.off + loc.len as u64;
            if let Some(map) = self.map_segment(loc.seg, end)?.filter(|m| m.len() as u64 >= end) {
                return Ok((map, loc));
            }
        }
        Err(VcsError::Corrupt(format!("object {id} beyond the end of its segment")))
    }

    /// Size and content of a file, to be read piece by piece: a slow reader of a
    /// big one needs little memory.
    pub fn open_blob(&self, id: &ObjectId) -> Result<(u64, Box<dyn Read + Send>)> {
        let record = self.record(id)?;
        let (flags, payload) = (record[HEADER - 1], record.slice(HEADER..));
        if flags >> 4 != ObjectKind::Blob as u8 {
            return Err(VcsError::NotFound(format!("blob {id}")));
        }
        let size = raw_len(flags, &payload) as u64;
        if flags & FLAG_ZSTD == 0 {
            return Ok((size, Box::new(payload.reader())));
        }
        let mut content = zstd::Decoder::with_buffer(payload.slice(4..).reader())?;
        content.window_log_max(WINDOW_LOG)?;
        Ok((size, Box::new(content)))
    }

    /// Save the index if much is new. The objects are stored already: if this
    /// fails, only the next open is slower.
    pub(crate) fn checkpoint_if_due(&self) {
        if self.objects_since_checkpoint() > CHECKPOINT_EVERY
            && let Err(e) = self.checkpoint()
        {
            tracing::warn!("object index checkpoint failed: {e}");
        }
    }
}

impl WriteSession<'_> {
    /// Store a record that came from another repository, as it is, once its size,
    /// hash and content have been checked. Returns how much had to be unpacked:
    /// nothing, if it was here already.
    ///
    /// A file version is only taken after its parents and its content. So
    /// whatever version the store has, all of the file's history is there, too.
    pub(crate) fn put_record(&mut self, rec: &[u8]) -> Result<u64> {
        let (head, payload) = rec.split_first_chunk::<HEADER>().ok_or_else(|| VcsError::Invalid("half an object".into()))?;
        let (id, flags) = (ObjectId(head[..32].try_into().expect("32 bytes")), head[HEADER - 1]);
        if self.store.dedup_hit(&id) {
            return Ok(0);
        }
        let size = raw_len(flags, payload);
        let (what, max) = match ObjectKind::from_u8(flags >> 4) {
            Some(ObjectKind::Changeset) => ("changeset", MAX_CHANGESET),
            Some(ObjectKind::FileVersion) => ("file version", MAX_CHANGESET),
            Some(ObjectKind::Tree) => ("directory", MAX_TREE),
            _ => ("file", MAX_OBJECT),
        };
        if size > max {
            return Err(VcsError::TooLarge(format!("a {what} of more than {} MiB", max >> 20)));
        }
        let kind = ObjectKind::from_u8(flags >> 4).filter(|_| is_plain(flags, payload));
        let kind = kind.ok_or_else(|| VcsError::Invalid(format!("object {id} is not packed as it should be")))?;
        let body = if flags & FLAG_ZSTD == 0 { Some(Cow::from(payload)) } else { decode_payload(&id, flags, payload).ok().map(Cow::from) };
        let body = body.filter(|body| body.len() == size).ok_or_else(|| VcsError::Invalid(format!("object {id} is damaged")))?;
        if ObjectId::compute(kind, &body) != id {
            return Err(VcsError::Invalid(format!("object {id} does not match its id")));
        }
        validate(kind, &body)?;
        if kind == ObjectKind::FileVersion {
            self.check_history(&FileVersion::decode(&body)?)?;
        }
        if self.w.is_none() {
            self.w = Some(self.store.take_writer()?);
        }
        self.store.append(self.w.as_mut().expect("just taken"), id, rec)?;
        Ok(size as u64)
    }

    /// Is all here that this version comes from?
    fn check_history(&self, version: &FileVersion) -> Result<()> {
        if !self.store.has(&version.fingerprint, ObjectKind::Blob) {
            return Err(VcsError::Incomplete("the content of a file version is missing".into()));
        }
        let mut generation = 0;
        for parent in &version.parents {
            if !self.store.has(parent, ObjectKind::FileVersion) {
                return Err(VcsError::Incomplete("an earlier version of a file is missing".into()));
            }
            let parent = FileVersion::decode(&self.store.get_kind(parent, ObjectKind::FileVersion)?)?;
            generation = generation.max(parent.generation);
        }
        // The search for a common ancestor relies on that.
        if generation.checked_add(1) != Some(version.generation) {
            return Err(VcsError::Invalid("a file version has a wrong generation".into()));
        }
        Ok(())
    }
}

/// Is there nothing in this payload but its body? zstd also reads several frames,
/// skips others and knows older formats: megabytes could hide behind a few bytes
/// of content, and everybody who gets the object later would get them too. And
/// [`ObjectStore::open_blob`] must have the memory to read it.
fn is_plain(flags: u8, payload: &[u8]) -> bool {
    let raw = raw_len(flags, payload);
    let one_frame = |f: &[u8]| f.starts_with(&MAGICNUMBER.to_le_bytes()) && find_frame_compressed_size(f) == Ok(f.len());
    match flags & 0xf {
        0 => true,
        FLAG_ZSTD => payload.len() < raw && one_frame(&payload[4..]) && window(&payload[4..], raw) <= 1 << WINDOW_LOG,
        _ => false,
    }
}

/// How much of its content a reader of this zstd frame has to remember (RFC 8878,
/// 3.1.1.1): all `raw` bytes of it, or as much as the byte behind the flags says.
fn window(frame: &[u8], raw: usize) -> u64 {
    let (flags, size) = (frame[4], frame[5]);
    if flags & 0x20 != 0 { raw as u64 } else { (8 + u64::from(size & 7)) << (7 + (size >> 3)) }
}

/// Size of the body of a stored payload, as the payload itself states it.
fn raw_len(flags: u8, payload: &[u8]) -> usize {
    match payload.first_chunk::<4>() {
        Some(n) if flags & FLAG_ZSTD != 0 => u32::from_le_bytes(*n) as usize,
        _ => payload.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_is_read_piece_by_piece() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let big: Vec<u8> = (0..5_000_000u32).flat_map(u32::to_le_bytes).collect();
        for body in [&b""[..], b"as it is", &[b'x'; 5000], &big] {
            let (size, mut content) = s.open_blob(&s.put(ObjectKind::Blob, body).unwrap()).unwrap();
            let mut read = Vec::new();
            content.read_to_end(&mut read).unwrap();
            assert!(size == body.len() as u64 && read == body, "{size} bytes");
        }
        let tree = s.put(ObjectKind::Tree, b"tree-ish").unwrap();
        for id in [tree, ObjectId([7; 32])] {
            assert!(s.open_blob(&id).err().unwrap().is_not_found());
        }

        // Packed by somebody else, so that reading it takes more memory. It is
        // refused, and would not be read if it was here all the same.
        let mut packer = zstd::bulk::Compressor::new(3).unwrap();
        for (body, window_log, fits) in [(&big[1..], 23, true), (&big[2..], 24, false), (&big[3..9 << 20], 24, false)] {
            packer.set_parameter(zstd::zstd_safe::CParameter::WindowLog(window_log)).unwrap();
            let (id, frame) = (ObjectId::compute(ObjectKind::Blob, body), packer.compress(body).unwrap());
            let len = (frame.len() as u32 + 4).to_le_bytes();
            let rec = [&id.0[..], &len, &[0x11], &(body.len() as u32).to_le_bytes(), &frame].concat();
            assert_eq!(s.writer().put_record(&rec).is_ok(), fits, "{} bytes, window of 2^{window_log}", body.len());
            s.append(&mut s.take_writer().unwrap(), id, &rec).unwrap();
            let (_, mut content) = s.open_blob(&id).unwrap();
            assert_eq!(std::io::copy(&mut content, &mut std::io::sink()).is_ok(), fits);
        }
    }

    /// The record of a version, as a pack has it.
    fn record(v: &FileVersion) -> Vec<u8> {
        let body = v.encode();
        let id = ObjectId::compute(ObjectKind::FileVersion, &body);
        [&id.0[..], &(body.len() as u32).to_le_bytes(), &[0x40], &body].concat()
    }

    #[test]
    fn a_file_version_comes_after_all_that_it_needs() {
        let d = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(d.path()).unwrap();
        let content = s.put(ObjectKind::Blob, b"one").unwrap();
        let first = FileVersion { fingerprint: content, parents: vec![], change: ObjectId([9; 32]), generation: 1 };
        let second = FileVersion { parents: vec![first.id()], generation: 2, ..first.clone() };
        let put = |v: &FileVersion| s.writer().put_record(&record(v));
        assert!(matches!(put(&second), Err(VcsError::Incomplete(_))), "its parent is missing");
        put(&first).unwrap();
        put(&second).unwrap();
        assert!(matches!(put(&FileVersion { fingerprint: ObjectId([1; 32]), ..first.clone() }), Err(VcsError::Incomplete(_))));
        for generation in [0, 1, 3, u64::MAX] {
            let lie = FileVersion { parents: vec![first.id()], generation, ..first.clone() };
            assert!(matches!(put(&lie), Err(VcsError::Invalid(_))), "{generation}");
        }
        // A file is no version, even if somebody says so.
        let parents = vec![content];
        assert!(matches!(put(&FileVersion { parents, generation: 2, ..first }), Err(VcsError::Incomplete(_))));
    }
}
