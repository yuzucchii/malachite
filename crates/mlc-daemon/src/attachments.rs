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
//!
//! Agents (docs/specs/capabilities.md §5) reach an attachment by its handle
//! (`attachment:att_<12 hex>`, [`by_handle`]), only when it was attached or
//! posted in their own category: `<dir>/categories/<category>/<id>` notes
//! where an id was attached, and a category's messages are searched for the
//! ones noted nowhere (files the agents made themselves). [`materialize`]
//! copies an attachment into the agent's inbox
//! (`<category>/inbox/<agent>/<12 hex>-<name>`), outside its working copy, so
//! it is never committed.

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
            Ok(Response::Attachment(
                blocking(move || {
                    let a = add(&dir, source, max)?;
                    // Its handle works for the agents of this category (capabilities §5).
                    remember(&dir, category, &a.id);
                    Ok(a)
                })
                .await?,
            ))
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

// ───────────────────── handles, categories and inboxes (capabilities §5) ─────────────────────

/// Messages of a category searched for an attachment noted nowhere, newest first.
const SCAN_MESSAGES: usize = 20_000;
/// Messages read per page while searching.
const SCAN_PAGE: u32 = 500;
/// A file in an inbox unused for this long is removed (it is copied again when it is needed).
const INBOX_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// The note that `id` was attached or posted in `category`.
fn category_mark(dir: &Path, category: CategoryId, id: &AttachmentId) -> PathBuf {
    dir.join("categories").join(category.to_string()).join(id.as_str())
}

/// Note that `id` was attached or posted in `category`, so its handle works for the category's agents. Best effort:
/// without the note, the category's messages are searched instead.
pub(crate) fn remember(dir: &Path, category: CategoryId, id: &AttachmentId) {
    let mark = category_mark(dir, category, id);
    if mark.exists() {
        return;
    }
    let res = mark.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&mark).map(drop));
    if let Err(e) = res {
        tracing::debug!("attachment {:?} not noted for its category: {e}", id);
    }
}

/// The stored attachments whose id starts with `hex` (lowercase hex, at least two digits).
fn with_prefix(dir: &Path, hex: &str) -> Vec<AttachmentId> {
    let Ok(entries) = std::fs::read_dir(dir.join(&hex[..2])) else { return Vec::new() };
    let mut out: Vec<AttachmentId> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (name.len() == 64 && name.starts_with(hex)).then(|| AttachmentId::parse(&name)).flatten()
        })
        .collect();
    out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    out
}

/// The hex digits of a handle: `attachment:att_3f9a12bc45de`, `att_3f9a12bc45de` or the bare digits (6 to 64).
fn handle_hex(handle: &str) -> RpcResult<String> {
    let lower = handle.trim().to_ascii_lowercase();
    let h = lower.strip_prefix("attachment:").unwrap_or(&lower).trim();
    let hex = h.strip_prefix("att_").unwrap_or(h);
    if (6..=64).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(hex.to_string());
    }
    let shown: String = att::sanitize_text(handle.trim()).chars().take(80).collect();
    Err(RpcError::bad_request(format!("`{shown}` is not an attachment handle; handles look like attachment:att_3f9a12bc45de (the note of the message names it)")))
}

/// The attachment behind a handle, with its bytes: only one attached or posted in `category` (another category's
/// is not found, the same as one that does not exist). Blocking.
pub(crate) fn by_handle(core: &Core, category: CategoryId, handle: &str) -> RpcResult<(Attachment, Vec<u8>)> {
    let hex = handle_hex(handle)?;
    let dir = dir(core);
    let found = with_prefix(&dir, &hex);
    let mut mine: Vec<AttachmentId> = found.iter().filter(|id| category_mark(&dir, category, id).exists()).cloned().collect();
    let unnoted: Vec<AttachmentId> = found.iter().filter(|id| !mine.contains(id)).cloned().collect();
    if mine.is_empty() && !unnoted.is_empty() {
        for id in posted_in(core, category, &unnoted) {
            remember(&dir, category, &id);
            mine.push(id);
        }
    }
    match mine.len() {
        0 => Err(RpcError::new(ErrorCode::NotFound, format!("there is no attachment att_{hex} in this category"))),
        1 => read(&dir, &mine[0]),
        n => Err(RpcError::bad_request(format!("att_{hex} matches {n} attachments of this category; give more of its id"))),
    }
}

/// Which of `ids` the messages of `category` carry (its channels and forum threads, the newest [`SCAN_MESSAGES`]
/// messages at most).
fn posted_in(core: &Core, category: CategoryId, ids: &[AttachmentId]) -> Vec<AttachmentId> {
    let mut rooms: Vec<Room> = Vec::new();
    for ch in core.store.list_channels(category).unwrap_or_default() {
        if ch.kind == ChannelKind::Forum {
            rooms.extend(core.store.list_threads(ch.id).unwrap_or_default().into_iter().map(|t| Room::thread(ch.id, t.id)));
        } else {
            rooms.push(Room::channel(ch.id));
        }
    }
    let mut found: Vec<AttachmentId> = Vec::new();
    let mut budget = SCAN_MESSAGES;
    for room in rooms {
        let mut before: Option<MessageId> = None;
        while budget > 0 {
            let limit = SCAN_PAGE.min(budget as u32);
            let Ok(page) = core.history(room, before, limit) else { break };
            budget = budget.saturating_sub(page.len());
            for m in &page {
                for a in m.parts.iter().flat_map(Part::files) {
                    if ids.contains(&a.id) && !found.contains(&a.id) {
                        found.push(a.id.clone());
                    }
                }
            }
            if found.len() == ids.len() {
                return found;
            }
            if (page.len() as u32) < limit {
                break;
            }
            before = page.first().map(|m| m.id);
        }
    }
    found
}

/// An agent's inbox: the files it was sent, where its backend can open them, outside its working copy. Copies of
/// attachments lie in it, and one folder for each time another agent sent it files ([`crate::send_files`]).
pub(crate) fn inbox(core: &Core, category: CategoryId, agent: AgentId) -> PathBuf {
    core.cfg.category_dir(category).join("inbox").join(agent.to_string())
}

/// Make the inbox (private to the owner's user) and answer it.
pub(crate) fn ensure_inbox(core: &Core, category: CategoryId, agent: AgentId) -> RpcResult<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = inbox(core, category, agent);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| io_err("can't create the agent's inbox", e))?;
    Ok(dir)
}

/// The name of an attachment's copy in an inbox: `<12 hex>-<name>`, the name made safe for a file system and a
/// command line, with the extension of its content when the name has another (so Read knows what it opens).
pub(crate) fn inbox_name(a: &Attachment) -> String {
    let clean = att::clean_name(&a.name, "file");
    let mut name: String = clean.chars().map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')' | '+' | ',') { c } else { '_' }).collect();
    name = name.trim().trim_start_matches(['.', '-']).to_string();
    if name.is_empty() {
        name = "file".into();
    }
    let class = mlc_protocol::media::classify(&a.mime, "");
    if matches!(class, MediaClass::Image | MediaClass::Pdf | MediaClass::Audio)
        && mlc_protocol::media::classify("", &name) != class
        && let Some(ext) = mlc_protocol::media::extension_for_mime(&a.mime)
    {
        name = format!("{name}.{ext}");
    }
    // At most 120 characters, the extension kept.
    if name.chars().count() > 120 {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if e.len() <= 8 && !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        name = stem.chars().take(120 - ext.chars().count()).collect::<String>() + &ext;
    }
    format!("{}-{name}", &a.id.as_str()[..12])
}

/// A copy of the attachment in the agent's inbox (checked against its id first), for a backend that opens files
/// itself (Claude Code's Read). The same attachment is copied once. Blocking.
pub(crate) fn materialize(core: &Core, category: CategoryId, agent: AgentId, a: &Attachment) -> RpcResult<PathBuf> {
    let dir = dir(core);
    let inbox = ensure_inbox(core, category, agent)?;
    sweep_inbox(&inbox);
    let file = inbox.join(inbox_name(a));
    let (stored, data) = read(&dir, &a.id)?;
    let same = std::fs::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_file() && m.len() == stored.size) && std::fs::read(&file).is_ok_and(|d| d == data);
    if same {
        // Used now: the sweep keeps it.
        if let Ok(f) = std::fs::File::options().write(true).open(&file) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    } else {
        if std::fs::symlink_metadata(&file).is_ok_and(|m| !m.file_type().is_file()) {
            return Err(RpcError::internal(format!("{} is in the way in the agent's inbox", file.display())));
        }
        write_atomic(&inbox, &file, &data)?;
    }
    remember(&dir, category, &a.id);
    Ok(file)
}

/// Remove copies of attachments unused for [`INBOX_MAX_AGE`] (once per inbox and process). The folders other agents sent
/// stay as long as the agent: nothing would copy them again.
fn sweep_inbox(inbox: &Path) {
    static SWEPT: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    {
        let mut done = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        if done.iter().any(|d| d == inbox) {
            return;
        }
        done.push(inbox.to_path_buf());
    }
    let Ok(entries) = std::fs::read_dir(inbox) else { return };
    for e in entries.flatten() {
        let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age > INBOX_MAX_AGE);
        if old && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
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
