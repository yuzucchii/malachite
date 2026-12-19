//! Attachments (docs/specs/agentic-ui.md, Part 5): `AddAttachment` and
//! `ReadAttachment`.
//!
//! Files are stored under `<data dir>/attachments/<2>/<id>` (the layout of
//! `mlc_protocol::paths::attachment_path`, rooted at the daemon's configured
//! data dir). The id hashes the name and the content together ([`content_id`]),
//! so an id always stands for one name and one content: uploading the same
//! bytes under another name is another attachment, and an earlier id never
//! changes what it resolves to. Next to each file, `<id>.json` keeps its
//! [`Attachment`] (name, size, mime type, kind), so a message can be posted
//! with ids only ([`resolve`]).
//!
//! * The same name and content uploaded again is stored once. A stored copy
//!   whose bytes differ is replaced; reading or resolving a damaged one is
//!   refused (the hash is checked every time).
//! * The size limit is the setting `attachments.max_bytes` (default 25 MiB);
//!   anything larger is refused with [`mlc_protocol::attachment::too_large`],
//!   before the content is read when the size is known up front.
//! * A path must be an absolute path to a regular file; credential locations
//!   and the daemon's own database are refused.
//! * The kind comes from the content's first bytes, the file name and its
//!   extension (`attachment::describe`); HTML by any signal is download-only.

use crate::core::{Core, RpcResult, blocking};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentId, AttachmentSource};
use mlc_protocol::*;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::AddAttachment { category, source } => {
            core.category(category)?;
            let max = max_bytes(core);
            if let AttachmentSource::Path { path } = &source
                && core.is_secret(path)
            {
                return Err(RpcError::new(ErrorCode::PermissionDenied, format!("{} can't be attached", path.display())));
            }
            let dir = dir(core);
            Ok(Response::Attachment(blocking(move || add(&dir, source, max)).await?))
        }
        Request::ReadAttachment { id } => {
            let dir = dir(core);
            let a = blocking(move || load(&dir, &id).map(|a| (file_path(&dir, &a.id), a.size))).await?;
            Ok(Response::AttachmentFile { path: a.0, size: a.1 })
        }
        other => Err(RpcError::internal(format!("not an attachment request: {other:?}"))),
    }
}

/// The attachments of a message posted with `ids` (`Request::PostMessage`), as
/// parts in the given order. Unknown or damaged ids are refused. Each stored
/// file is hashed again (up to `attachments.max_bytes` each): call it off the
/// async runtime (`spawn_blocking`).
#[allow(dead_code)] // C1's `PostMessage` handler calls this.
pub(crate) fn resolve(core: &Core, ids: &[AttachmentId]) -> RpcResult<Vec<Part>> {
    let dir = dir(core);
    ids.iter().map(|id| load(&dir, id).map(|attachment| Part::Attachment { attachment })).collect()
}

/// The setting `attachments.max_bytes`, or its default.
pub(crate) fn max_bytes(core: &Core) -> u64 {
    core.store
        .get_setting(att::MAX_BYTES_SETTING)
        .ok()
        .flatten()
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .unwrap_or(att::DEFAULT_MAX_BYTES)
}

pub(crate) fn dir(core: &Core) -> PathBuf { core.cfg.data_dir.join("attachments") }

fn file_path(dir: &Path, id: &AttachmentId) -> PathBuf { dir.join(&id.as_str()[..2]).join(id.as_str()) }

fn meta_path(dir: &Path, id: &AttachmentId) -> PathBuf { dir.join(&id.as_str()[..2]).join(format!("{}.json", id.as_str())) }

fn io_err(what: &str, e: std::io::Error) -> RpcError { RpcError::internal(format!("{what}: {e}")) }

/// The id of `data` attached as `name`: BLAKE3 (in its key-derivation mode,
/// so it is no plain content hash) of the name's length, the name and the data.
pub(crate) fn content_id(name: &str, data: &[u8]) -> AttachmentId {
    let mut h = id_hasher(name);
    h.update(data);
    id_of(h)
}

fn id_hasher(name: &str) -> blake3::Hasher {
    let mut h = blake3::Hasher::new_derive_key("malachite 2026-12-17 attachment id (name + content) v1");
    h.update(&(name.len() as u64).to_le_bytes());
    h.update(name.as_bytes());
    h
}

fn id_of(h: blake3::Hasher) -> AttachmentId { AttachmentId::parse(h.finalize().to_hex().as_str()).expect("64 lowercase hex chars") }

/// [`content_id`] of the file at `path` (streamed), or `None` if it can't be read.
fn file_id(name: &str, path: &Path) -> Option<AttachmentId> {
    let mut h = id_hasher(name);
    h.update_reader(std::fs::File::open(path).ok()?).ok()?;
    Some(id_of(h))
}

/// The stored [`Attachment`] of `id`, after checking that the stored file is
/// still the one the id names (size and hash).
pub(crate) fn load(dir: &Path, id: &AttachmentId) -> RpcResult<Attachment> {
    let short = &id.as_str()[..12];
    let missing = || RpcError::not_found(format!("attachment {short}"));
    let bytes = std::fs::read(meta_path(dir, id)).map_err(|_| missing())?;
    let a: Attachment = serde_json::from_slice(&bytes).map_err(|_| missing())?;
    let file = file_path(dir, id);
    let size = std::fs::metadata(&file).map_err(|_| missing())?.len();
    if a.id != *id || size != a.size || file_id(&a.name, &file).as_ref() != Some(id) {
        return Err(RpcError::not_found(format!("attachment {short} is damaged; attach the file again")));
    }
    Ok(a)
}

/// The bytes of a stored attachment, after the same check as [`load`] (the file is still the one the id names).
pub(crate) fn read(dir: &Path, id: &AttachmentId) -> RpcResult<(Attachment, Vec<u8>)> {
    let a = load(dir, id)?;
    let data = std::fs::read(file_path(dir, id)).map_err(|e| io_err("read attachment", e))?;
    if data.len() as u64 != a.size {
        return Err(RpcError::not_found(format!("attachment {} changed while it was read", &id.as_str()[..12])));
    }
    Ok((a, data))
}

/// Store `source` under `dir` (size-checked against `max`) and describe it.
pub(crate) fn add(dir: &Path, source: AttachmentSource, max: u64) -> RpcResult<Attachment> { add_as(dir, source, max, None) }

/// [`add`] with the mime type already decided by the caller (the media tools sniff content themselves, including
/// audio and video, which `describe` does not know). The kind follows the mime type; the id is unchanged.
pub(crate) fn add_as(dir: &Path, source: AttachmentSource, max: u64, mime: Option<&str>) -> RpcResult<Attachment> {
    let (name, data) = match source {
        AttachmentSource::Bytes { name, data } => {
            let name = att::clean_name(&name, "pasted");
            if data.len() as u64 > max {
                return Err(RpcError::bad_request(att::too_large(&name, data.len() as u64, max)));
            }
            (name, data)
        }
        AttachmentSource::Path { path } => {
            if !path.is_absolute() {
                return Err(RpcError::bad_request(format!("{} is not an absolute path", path.display())));
            }
            let name = att::clean_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "file");
            let meta = std::fs::metadata(&path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => RpcError::not_found(format!("file {}", path.display())),
                std::io::ErrorKind::PermissionDenied => {
                    RpcError::new(ErrorCode::PermissionDenied, format!("{} can't be read (permission denied)", path.display()))
                }
                _ => io_err(&format!("can't read {}", path.display()), e),
            })?;
            if meta.is_dir() {
                return Err(RpcError::bad_request(format!("{name} is a folder; attach files one by one")));
            }
            if !meta.is_file() {
                return Err(RpcError::bad_request(format!("{name} is not a regular file")));
            }
            if meta.len() > max {
                return Err(RpcError::bad_request(att::too_large(&name, meta.len(), max)));
            }
            // Read at most one byte more than allowed: the file may have grown.
            let f = std::fs::File::open(&path).map_err(|e| io_err(&format!("can't read {}", path.display()), e))?;
            let mut data = Vec::with_capacity(meta.len() as usize);
            f.take(max + 1).read_to_end(&mut data).map_err(|e| io_err(&format!("can't read {}", path.display()), e))?;
            if data.len() as u64 > max {
                return Err(RpcError::bad_request(att::too_large(&name, data.len() as u64, max)));
            }
            (name, data)
        }
    };
    let id = content_id(&name, &data);
    let (mime, kind, language) = match mime {
        Some(m) => {
            let kind = att::detect(Some(m), &name);
            let language = (kind == AttachmentKind::Text).then(|| att::language_for(&name)).flatten().map(str::to_string);
            (m.to_string(), kind, language)
        }
        None => att::describe(&name, &data[..data.len().min(att::SNIFF_BYTES)]),
    };
    let attachment = Attachment { id: id.clone(), name, size: data.len() as u64, mime, kind, language };
    let file = file_path(dir, &id);
    let shard = file.parent().expect("sharded path").to_path_buf();
    std::fs::create_dir_all(&shard).map_err(|e| io_err("can't create the attachments folder", e))?;
    // The same name and content is stored once; a copy whose bytes differ
    // (damaged, even at the same size) is replaced.
    let intact = std::fs::metadata(&file).is_ok_and(|m| m.len() == attachment.size)
        && std::fs::read(&file).is_ok_and(|stored| stored == data);
    if !intact {
        write_atomic(&shard, &file, &data)?;
    }
    // The description only changes if `describe` learned something new about
    // this very name and content; the name an id stands for never changes.
    let meta = serde_json::to_vec_pretty(&attachment).map_err(RpcError::internal)?;
    let meta_file = meta_path(dir, &id);
    if std::fs::read(&meta_file).ok().as_deref() != Some(&meta[..]) {
        write_atomic(&shard, &meta_file, &meta)?;
    }
    Ok(attachment)
}

/// Write `data` to a temporary file in `shard`, flush it and rename it over `to`.
fn write_atomic(shard: &Path, to: &Path, data: &[u8]) -> RpcResult<()> {
    let tmp = shard.join(format!(".tmp-{}-{}", std::process::id(), uniq()));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, to)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_err("can't store the attachment", e));
    }
    Ok(())
}

fn uniq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn bytes(name: &str, data: &[u8]) -> AttachmentSource { AttachmentSource::Bytes { name: name.into(), data: data.to_vec() } }

    #[test]
    fn stores_once_per_name_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let a = add(dir.path(), bytes("shot.png", PNG), 1024).unwrap();
        assert_eq!((a.kind, a.mime.as_str(), a.size), (AttachmentKind::Image, "image/png", PNG.len() as u64));
        let stored = file_path(dir.path(), &a.id);
        assert_eq!(std::fs::read(&stored).unwrap(), PNG);
        // Same name and bytes again: the same attachment, stored once.
        let b = add(dir.path(), bytes("shot.png", PNG), 1024).unwrap();
        assert_eq!(b, a);
        let shard = stored.parent().unwrap();
        let names: Vec<String> = std::fs::read_dir(shard).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "the file and its description, no temporary files: {names:?}");
    }

    #[test]
    fn an_id_keeps_its_name_and_kind_when_the_content_comes_again_under_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let page = add(dir.path(), bytes("report.html", b"<p>quarterly</p>"), 1024).unwrap();
        assert_eq!(page.kind, AttachmentKind::Html);
        let notes = add(dir.path(), bytes("notes.txt", b"<p>quarterly</p>"), 1024).unwrap();
        assert_ne!(notes.id, page.id, "another name is another attachment");
        // Each id resolves to what was attached under it.
        let first = load(dir.path(), &page.id).unwrap();
        assert_eq!((first.name.as_str(), first.kind), ("report.html", AttachmentKind::Html));
        assert_eq!(load(dir.path(), &notes.id).unwrap().name, "notes.txt");
    }

    #[test]
    fn damage_is_repaired_on_upload_and_refused_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let a = add(dir.path(), bytes("x.txt", b"hello"), 1024).unwrap();
        let file = file_path(dir.path(), &a.id);
        // Same size, other bytes: refused when read or resolved …
        std::fs::write(&file, b"HELLO").unwrap();
        let e = load(dir.path(), &a.id).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert!(e.message.contains("damaged"), "{}", e.message);
        // … and repaired by uploading the file again.
        assert_eq!(add(dir.path(), bytes("x.txt", b"hello"), 1024).unwrap(), a);
        assert_eq!(std::fs::read(&file).unwrap(), b"hello");
        assert_eq!(load(dir.path(), &a.id).unwrap(), a);
        // A description that names another id is refused too.
        let other = add(dir.path(), bytes("y.txt", b"bye"), 1024).unwrap();
        std::fs::copy(meta_path(dir.path(), &other.id), meta_path(dir.path(), &a.id)).unwrap();
        assert!(load(dir.path(), &a.id).unwrap_err().message.contains("damaged"));
    }

    #[test]
    fn oversize_is_refused_with_a_clear_message() {
        let dir = tempfile::tempdir().unwrap();
        let e = add(dir.path(), bytes("big.bin", &[7u8; 2048]), 1024).unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
        assert_eq!(e.message, "big.bin is 2.0 KB; attachments can be at most 1.0 KB (setting `attachments.max_bytes`)");
        let path = dir.path().join("big.log");
        std::fs::write(&path, vec![b'x'; 2048]).unwrap();
        let e = add(&dir.path().join("store"), AttachmentSource::Path { path }, 1024).unwrap_err();
        assert!(e.message.starts_with("big.log is 2.0 KB"), "{}", e.message);
        assert!(!dir.path().join("store").exists(), "nothing stored");
    }

    #[test]
    fn paths_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let e = add(&store, AttachmentSource::Path { path: "relative.txt".into() }, 1024).unwrap_err();
        assert!(e.message.contains("not an absolute path"));
        let e = add(&store, AttachmentSource::Path { path: dir.path().join("missing.txt") }, 1024).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        let e = add(&store, AttachmentSource::Path { path: dir.path().to_path_buf() }, 1024).unwrap_err();
        assert!(e.message.contains("is a folder"), "{}", e.message);
        let src = dir.path().join("main.rs");
        std::fs::write(&src, "fn main() {}\n").unwrap();
        let a = add(&store, AttachmentSource::Path { path: src }, 1024).unwrap();
        assert_eq!((a.name.as_str(), a.kind, a.language.as_deref()), ("main.rs", AttachmentKind::Text, Some("rust")));
    }

    #[test]
    fn missing_or_damaged_entries_are_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let id = AttachmentId::parse(&"ab".repeat(32)).unwrap();
        assert_eq!(load(dir.path(), &id).unwrap_err().code, ErrorCode::NotFound);
        let a = add(dir.path(), bytes("x.txt", b"hello"), 1024).unwrap();
        std::fs::remove_file(file_path(dir.path(), &a.id)).unwrap();
        assert_eq!(load(dir.path(), &a.id).unwrap_err().code, ErrorCode::NotFound);
    }
}
