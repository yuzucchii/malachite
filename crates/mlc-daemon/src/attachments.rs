//! Attachments (docs/specs/agentic-ui.md, Part 5): `AddAttachment` and
//! `ReadAttachment`.
//!
//! Files are stored once per content hash under `<data dir>/attachments/<2>/<id>`
//! (the layout of `mlc_protocol::paths::attachment_path`, rooted at the daemon's
//! configured data dir). Next to each file, `<id>.json` keeps the
//! [`Attachment`] of its latest upload (name, size, mime type, kind), so a
//! message can be posted with ids only ([`resolve`]).
//!
//! * The size limit is the setting `attachments.max_bytes` (default 25 MiB);
//!   anything larger is refused with [`mlc_protocol::attachment::too_large`],
//!   before the content is read when the size is known up front.
//! * A path must be an absolute path to a regular file; credential locations
//!   and the daemon's own database are refused.
//! * The kind comes from the content's first bytes, the file name and its
//!   extension ([`describe`]); HTML by any signal is download-only.

use crate::core::{Core, RpcResult, blocking};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentId, AttachmentKind, AttachmentSource};
use mlc_protocol::*;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How many leading bytes are looked at to tell the type.
const SNIFF_BYTES: usize = 4096;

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
            let path = file_path(&dir(core), &id);
            let size = std::fs::metadata(&path).map_err(|_| RpcError::not_found(format!("attachment {}", &id.as_str()[..12])))?.len();
            Ok(Response::AttachmentFile { path, size })
        }
        other => Err(RpcError::internal(format!("not an attachment request: {other:?}"))),
    }
}

/// The attachments of a message posted with `ids` (`Request::PostMessage`), as
/// parts in the given order. Unknown ids are refused.
#[allow(dead_code)] // C1's `PostMessage` handler calls this.
pub(crate) fn resolve(core: &Core, ids: &[AttachmentId]) -> RpcResult<Vec<Part>> {
    let dir = dir(core);
    ids.iter().map(|id| load(&dir, id).map(|attachment| Part::Attachment { attachment })).collect()
}

/// The setting `attachments.max_bytes`, or its default.
fn max_bytes(core: &Core) -> u64 {
    core.store
        .get_setting(att::MAX_BYTES_SETTING)
        .ok()
        .flatten()
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .unwrap_or(att::DEFAULT_MAX_BYTES)
}

fn dir(core: &Core) -> PathBuf { core.cfg.data_dir.join("attachments") }

fn file_path(dir: &Path, id: &AttachmentId) -> PathBuf { dir.join(&id.as_str()[..2]).join(id.as_str()) }

fn meta_path(dir: &Path, id: &AttachmentId) -> PathBuf { dir.join(&id.as_str()[..2]).join(format!("{}.json", id.as_str())) }

fn io_err(what: &str, e: std::io::Error) -> RpcError { RpcError::internal(format!("{what}: {e}")) }

/// The stored [`Attachment`] of `id`.
pub(crate) fn load(dir: &Path, id: &AttachmentId) -> RpcResult<Attachment> {
    let missing = || RpcError::not_found(format!("attachment {}", &id.as_str()[..12]));
    let bytes = std::fs::read(meta_path(dir, id)).map_err(|_| missing())?;
    let a: Attachment = serde_json::from_slice(&bytes).map_err(|_| missing())?;
    if !file_path(dir, id).is_file() {
        return Err(missing());
    }
    Ok(a)
}

/// The name shown for an attachment: the last path component, without control
/// or bidirectional-override characters; `fallback` if nothing is left.
pub(crate) fn clean_name(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = att::sanitize_text(base).replace(['\n', '\t'], " ").trim().chars().take(255).collect();
    if clean.is_empty() || clean == "." || clean == ".." { fallback.to_string() } else { clean }
}

/// Mime type, kind and language of content whose first bytes are `head`.
/// A telling signature in the content wins; plain text defers to the name
/// (`logo.svg`, `main.rs`); an unknown name falls back to what the content looks like.
pub(crate) fn describe(name: &str, head: &[u8]) -> (String, AttachmentKind, Option<String>) {
    let sniffed = att::sniff_mime(head);
    let by_name = att::mime_from_name(name);
    let mime = match sniffed {
        Some(m) if m != "text/plain" => m,
        _ if by_name != "application/octet-stream" => by_name,
        Some(m) => m,
        None => by_name,
    };
    let kind = att::detect(Some(mime), name);
    let language = (kind == AttachmentKind::Text).then(|| att::language_for(name)).flatten().map(str::to_string);
    (mime.to_string(), kind, language)
}

/// Store `source` under `dir` (size-checked against `max`) and describe it.
pub(crate) fn add(dir: &Path, source: AttachmentSource, max: u64) -> RpcResult<Attachment> {
    let (name, data) = match source {
        AttachmentSource::Bytes { name, data } => {
            let name = clean_name(&name, "pasted");
            if data.len() as u64 > max {
                return Err(RpcError::bad_request(att::too_large(&name, data.len() as u64, max)));
            }
            (name, data)
        }
        AttachmentSource::Path { path } => {
            if !path.is_absolute() {
                return Err(RpcError::bad_request(format!("{} is not an absolute path", path.display())));
            }
            let name = clean_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "file");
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
    let id = AttachmentId::parse(blake3::hash(&data).to_hex().as_str()).ok_or_else(|| RpcError::internal("bad content hash"))?;
    let (mime, kind, language) = describe(&name, &data[..data.len().min(SNIFF_BYTES)]);
    let attachment = Attachment { id: id.clone(), name, size: data.len() as u64, mime, kind, language };
    let file = file_path(dir, &id);
    let shard = file.parent().expect("sharded path").to_path_buf();
    std::fs::create_dir_all(&shard).map_err(|e| io_err("can't create the attachments folder", e))?;
    // Same content is stored once; a damaged copy (wrong size) is replaced.
    if std::fs::metadata(&file).map(|m| m.len()).ok() != Some(attachment.size) {
        write_atomic(&shard, &file, &data)?;
    }
    let meta = serde_json::to_vec_pretty(&attachment).map_err(RpcError::internal)?;
    write_atomic(&shard, &meta_path(dir, &id), &meta)?;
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
    fn stores_once_per_content() {
        let dir = tempfile::tempdir().unwrap();
        let a = add(dir.path(), bytes("shot.png", PNG), 1024).unwrap();
        assert_eq!((a.kind, a.mime.as_str(), a.size), (AttachmentKind::Image, "image/png", PNG.len() as u64));
        let stored = file_path(dir.path(), &a.id);
        assert_eq!(std::fs::read(&stored).unwrap(), PNG);
        // Same bytes under another name: same file, latest name kept.
        let b = add(dir.path(), bytes("again.png", PNG), 1024).unwrap();
        assert_eq!(b.id, a.id);
        assert_eq!(load(dir.path(), &a.id).unwrap().name, "again.png");
        let shard = stored.parent().unwrap();
        let names: Vec<String> = std::fs::read_dir(shard).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "the file and its description, no temporary files: {names:?}");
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
    fn kinds_from_content_and_name() {
        let d = |name: &str, head: &[u8]| describe(name, head).1;
        assert_eq!(d("pasted", PNG), AttachmentKind::Image);
        assert_eq!(d("notes.txt", PNG), AttachmentKind::Image, "the content's signature wins");
        assert_eq!(d("logo.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>"), AttachmentKind::Image);
        assert_eq!(d("page.txt", b"<!doctype html><script>alert(1)</script>"), AttachmentKind::Html);
        assert_eq!(d("page.html", b"just words"), AttachmentKind::Html);
        assert_eq!(d("paper.pdf", b"%PDF-1.7"), AttachmentKind::Pdf);
        assert_eq!(d("README", b"plain words\n"), AttachmentKind::Text);
        assert_eq!(d("blob", b"\0\x01\x02\x03"), AttachmentKind::Binary);
        assert_eq!(d("app.exe", b"MZ\x90\0"), AttachmentKind::Binary);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("../../etc/passwd", "f"), "passwd");
        assert_eq!(clean_name("a\u{202E}gpj.exe", "f"), "agpj.exe");
        assert_eq!(clean_name("  ", "pasted"), "pasted");
        assert_eq!(clean_name("..", "pasted"), "pasted");
        assert_eq!(clean_name("C:\\Users\\x\\shot.png", "f"), "shot.png");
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
