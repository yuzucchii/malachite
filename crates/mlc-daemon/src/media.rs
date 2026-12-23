//! Media out (docs/specs/skills.md section 11; capability `media.v1`): `send_media`, `convert_media`, converter
//! detection, storing what models generate, and posting an agent's media parts on the Claude Code route.
//!
//! Everything lands in the attachment store ([`crate::attachments`]) and travels as `Part::Attachment`.
//!
//! * `send_media`: the path must resolve (symlinks followed first) to a regular file inside the agent's working copy;
//!   `.git`, the skill shelves and credential locations are refused. The file is opened with `O_NOFOLLOW`, and after
//!   the open the descriptor's own path is checked again, so a link swapped in after the check does not help. The
//!   mime type comes from the content, never from the name; a name that claims an image, audio, video or PDF the
//!   content is not is renamed to what it really is.
//! * `convert_media`: the planner of `mlc_policy::media` (pure, hardened argument building) and the sandbox. Candidates
//!   run in engine order; one counts as done only when it exits 0 **and** wrote a new, sane output file (ffmpeg exits 0
//!   without a file when `at_seconds` is past the end).
//! * `media_tools()`: detection at run time, cached for ten minutes.

use crate::attachments;
use crate::core::Core;
use mlc_agent::fs::real_path;
use mlc_agent::{AgentCtx, GeneratedMedia, ToolInvocation, ToolReply};
use mlc_policy::media as pm;
use mlc_protocol::attachment::{self as att, Attachment, AttachmentSource};
use mlc_protocol::media::{classify, extension_for_mime, sniff_media, ConvertInput, MediaClass, MediaTools, HARD_MAX_BYTES, MAX_ITEMS_PER_REPLY, MAX_ITEM_BYTES};
use mlc_protocol::{AgentId, Author, CategoryId, Event, Message, MessageId, MessageStatus, Part, PermissionMode, PolicyDecision, SendMediaInput, ToolOutput};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a detection result is reused.
const TOOLS_TTL: Duration = Duration::from_secs(600);
/// Files one agent may post through the Claude Code route per [`POST_WINDOW`] (the chat loop has its own per-turn cap).
const POST_MAX: usize = MAX_ITEMS_PER_REPLY;
const POST_WINDOW: Duration = Duration::from_secs(300);

// ───────────────────────────────── detection ─────────────────────────────────

fn tools_cache() -> &'static Mutex<Option<(Instant, MediaTools)>> {
    static C: OnceLock<Mutex<Option<(Instant, MediaTools)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// Which converters this machine has: detected on first use, reused for ten minutes. Never fails (nothing found is
/// an empty list).
pub(crate) async fn media_tools() -> MediaTools {
    if let Some((at, t)) = tools_cache().lock().unwrap_or_else(|e| e.into_inner()).clone()
        && at.elapsed() < TOOLS_TTL
    {
        return t;
    }
    let found = tokio::task::spawn_blocking(pm::detect_tools).await.unwrap_or_default();
    *tools_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), found.clone()));
    found
}

// ────────────────────────────── mime and names ───────────────────────────────

/// What the content says it is: images (including heic, bmp, tiff, ico), audio and video, then archives, then
/// pdf / html / png-like signatures and plain text. `None` when the bytes say nothing (the name decides then).
fn content_mime(head: &[u8]) -> Option<String> {
    if head.is_empty() {
        return None;
    }
    let head = &head[..head.len().min(att::SNIFF_BYTES)];
    if let Ok(s) = pm::sniff_input(head) {
        return Some(s.mime.to_string());
    }
    if let Some(m) = sniff_media(head) {
        return Some(m.to_string());
    }
    att::sniff_mime(head).map(str::to_string)
}

fn ext_of(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_ascii_lowercase();
    match base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() => e.to_string(),
        _ => String::new(),
    }
}

/// The mime type to store for `name` with these first bytes, and the name to show: a name whose extension claims an
/// image, audio, video or PDF that the content is not (a text file called `x.png`) is renamed to the real type, so
/// no card tries to draw it as the claimed type. Returns `(mime, name, renamed_from)`.
fn decide(name: &str, head: &[u8]) -> (String, String, Option<String>) {
    let by_name = att::mime_from_name(name);
    let claimed = classify("", name);
    let svg = ext_of(name) == "svg";
    let Some(sniffed) = content_mime(head) else {
        // Nothing telling in the bytes: the name decides, and no rename.
        return (by_name.to_string(), name.to_string(), None);
    };
    let textish = svg || matches!(classify(by_name, ""), MediaClass::Markdown | MediaClass::Csv | MediaClass::Json | MediaClass::Code | MediaClass::Text);
    // Text defers to a text-ish name (main.rs, notes.md, logo.svg), as `attachment::describe` does.
    let mime = if sniffed == "text/plain" && textish { by_name.to_string() } else { sniffed };
    let real = classify(&mime, "");
    let claim_binary = matches!(claimed, MediaClass::Image | MediaClass::Audio | MediaClass::Video | MediaClass::Pdf);
    if claim_binary && !svg && real != claimed {
        let ext = match mime.as_str() {
            "text/plain" => Some("txt"),
            "text/html" => Some("html"),
            m => extension_for_mime(m),
        }
        .unwrap_or("bin");
        let stem = name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name);
        return (mime, format!("{stem}.{ext}"), Some(name.to_string()));
    }
    (mime, name.to_string(), None)
}

// ───────────────────────────── safe file reading ─────────────────────────────

/// Where an open descriptor really points (macOS `F_GETPATH`, Linux `/proc/self/fd`).
fn fd_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
        // SAFETY: `buf` is PATH_MAX + 1 bytes, which F_GETPATH requires; the descriptor is open.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if r == -1 {
            return None;
        }
        let n = buf.iter().position(|b| *b == 0)?;
        buf.truncate(n);
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
    }
}

fn home_dir() -> Option<PathBuf> { std::env::var_os("HOME").map(PathBuf::from).map(|h| real_path(&h)) }

/// The real working copy root, or why it can not be used.
pub(crate) fn work_root(ctx: &AgentCtx) -> Result<PathBuf, String> {
    if !ctx.workdir.is_absolute() {
        return Err("your working copy path is not absolute".into());
    }
    let w = real_path(&ctx.workdir);
    if w == Path::new("/") || home_dir().is_some_and(|h| w == h) {
        return Err("your working copy is not a safe place to read files from".into());
    }
    Ok(w)
}

/// Is `p` (symlink-resolved) inside the skill shelves, whether the data dir is named by its real path or a link to it?
fn in_shelves(core: &Core, p: &Path) -> bool {
    mlc_skills::shelf::is_in_shelves(&core.cfg.data_dir, p) || mlc_skills::shelf::is_in_shelves(&real_path(&core.cfg.data_dir), p)
}

/// Why `real` (already symlink-resolved, absolute) may not be read, if so.
pub(crate) fn refuse_location(core: &Core, wreal: &Path, real: &Path) -> Option<&'static str> {
    let Ok(rel) = real.strip_prefix(wreal) else { return Some("outside your working copy (links that leave it are refused)") };
    if rel.as_os_str().is_empty() {
        return Some("the working copy itself is not a file");
    }
    if rel.components().any(|c| c.as_os_str() == ".git") {
        return Some("inside .git");
    }
    if in_shelves(core, real) {
        return Some("in the skill shelves");
    }
    if core.is_secret(real) {
        return Some("a credential location");
    }
    None
}

/// Open the regular file at `real` for reading without following a link at the end, then check what the descriptor
/// really is: a regular file whose own path is still inside the working copy. Reads at most `max` bytes.
pub(crate) fn read_regular(core: &Core, wreal: &Path, real: &Path, shown: &str, max: u64) -> Result<Vec<u8>, String> {
    let (f, meta) = open_regular(core, wreal, real, shown)?;
    if meta.len() > max {
        return Err(too_big(shown, meta.len(), max));
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    f.take(max + 1).read_to_end(&mut data).map_err(|e| format!("can't read {shown}: {e}"))?;
    if data.len() as u64 > max {
        return Err(too_big(shown, data.len() as u64, max));
    }
    Ok(data)
}

/// The file of [`read_regular`], open and checked, with its metadata.
pub(crate) fn open_regular(core: &Core, wreal: &Path, real: &Path, shown: &str) -> Result<(std::fs::File, std::fs::Metadata), String> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK keeps a fifo from hanging the open; it is a no-op for a regular file.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(real)
        .map_err(|e| match e.raw_os_error() {
            Some(code) if code == libc::ELOOP => format!("{shown} is a symbolic link; send the real file"),
            _ => match e.kind() {
                std::io::ErrorKind::NotFound => format!("{shown} does not exist in your working copy"),
                std::io::ErrorKind::PermissionDenied => format!("{shown} can't be read (permission denied)"),
                _ => format!("can't read {shown}: {e}"),
            },
        })?;
    let meta = f.metadata().map_err(|e| format!("can't read {shown}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("{shown} is a folder; send files one by one"));
    }
    if !meta.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    // The path was checked before the open: check where the open really landed (a directory swapped for a link in
    // between would show here).
    if let Some(actual) = fd_path(&f) {
        let actual = real_path(&actual);
        if let Some(why) = refuse_location(core, wreal, &actual) {
            return Err(format!("{shown} is {why}"));
        }
    }
    Ok((f, meta))
}

fn too_big(name: &str, size: u64, max: u64) -> String {
    format!("{name} is {}, the limit is {}; convert or shrink it (convert_media)", att::human_size(size), att::human_size(max))
}

fn size_cap(core: &Core) -> u64 { attachments::max_bytes(core).min(HARD_MAX_BYTES) }

// ───────────────────────────────── send_media ────────────────────────────────

/// `send_media`: validate, sniff and store a file of the working copy. The tool layer posts the part.
pub(crate) async fn send_media(core: &Arc<Core>, ctx: &AgentCtx, req: SendMediaInput) -> ToolReply {
    if let Err(e) = crate::builds::reach(core, ctx, &ctx.workdir.join(req.path.trim())).await {
        return ToolReply::error(format!("{e:#}"));
    }
    let (core, ctx) = (core.clone(), ctx.clone());
    match tokio::task::spawn_blocking(move || send_media_blocking(&core, &ctx, &req)).await {
        Ok(r) => r,
        Err(e) => ToolReply::error(format!("send_media failed: {e}")),
    }
}

pub(crate) fn send_media_blocking(core: &Core, ctx: &AgentCtx, req: &SendMediaInput) -> ToolReply {
    let (a, renamed) = match store_workspace_file(core, ctx, &req.path, req.name.as_deref()) {
        Ok(r) => r,
        Err(e) => return ToolReply::error(e),
    };
    let mut text = format!("Sent {} ({}, {}) to the chat.", a.name, a.mime, att::human_size(a.size));
    if let Some(from) = renamed {
        text.push_str(&format!(" Note: the content of {from} is {}, not what its extension says; it is shown as {}.", a.mime, a.name));
    }
    ToolReply::done(text).with_attachments(vec![a])
}

/// Read a file of the agent's working copy with every check of `send_media` (links resolved first, `.git`, the
/// skill shelves and credential locations refused, `O_NOFOLLOW` and a descriptor re-check, the size cap, the mime
/// type from the bytes) and store it as an attachment of the agent's category. `name` overrides the shown name.
/// Returns the attachment and, when the extension lied about the content, the name it had. Errors are sentences for
/// the agent. Blocking.
pub(crate) fn store_workspace_file(core: &Core, ctx: &AgentCtx, path: &str, name: Option<&str>) -> Result<(Attachment, Option<String>), String> {
    let path = path.trim();
    if path.is_empty() || path.contains('\0') {
        return Err("`path` must be a file of your workspace".into());
    }
    let wreal = work_root(ctx)?;
    let cand = if Path::new(path).is_absolute() { PathBuf::from(path) } else { ctx.workdir.join(path) };
    // Symlinks are resolved first, then the resolved path is judged (a `..` after a link is applied physically).
    let real = real_path(&cand);
    if let Some(why) = refuse_location(core, &wreal, &real).or_else(|| core.is_secret(&cand).then_some("a credential location")) {
        return Err(format!("{path} is {why}; only files of your own working copy can be sent"));
    }
    let data = read_regular(core, &wreal, &real, path, size_cap(core))?;
    if data.is_empty() {
        return Err(format!("{path} is empty"));
    }
    let want = name.map(|n| att::clean_name(n, "")).filter(|n| !n.is_empty());
    let own = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    store_bytes(core, ctx.category, want.as_deref().unwrap_or(&own), data)
}

/// Store the content of a file as an attachment of `category`; answers as [`store_workspace_file`] does. Blocking.
pub(crate) fn store_bytes(core: &Core, category: CategoryId, name: &str, data: Vec<u8>) -> Result<(Attachment, Option<String>), String> {
    let name = att::clean_name(name, "file");
    let (mime, name, renamed) = decide(&name, &data[..data.len().min(att::SNIFF_BYTES)]);
    let a = attachments::add_as(&attachments::dir(core), AttachmentSource::Bytes { name, data }, size_cap(core), Some(&mime)).map_err(|e| e.message)?;
    // Its handle works for the category's agents at once, without a search of the messages.
    attachments::remember(&attachments::dir(core), category, &a.id);
    Ok((a, renamed))
}

/// Width, height and transparency of a PNG or JPEG (other formats: their size when known, transparency unknown).
/// `alpha` is `Some(true)` when a PNG can hold transparent pixels (an alpha channel or a `tRNS` chunk), `Some(false)`
/// for a PNG that cannot and for every JPEG. `None` when the bytes are not an image this can read.
pub(crate) fn image_facts(data: &[u8]) -> Option<(u32, u32, Option<bool>)> {
    let (w, h) = crate::perceive::image::dims(data)?;
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        // IHDR colour type: 4 grey + alpha, 6 RGBA; a palette or grey/RGB image is transparent only with tRNS.
        let color = *data.get(25)?;
        let mut alpha = matches!(color, 4 | 6);
        let mut i = 8usize;
        while !alpha && i + 8 <= data.len() {
            let len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
            match &data[i + 4..i + 8] {
                b"tRNS" => alpha = true,
                b"IDAT" | b"IEND" => break,
                _ => {}
            }
            i = i.saturating_add(12).saturating_add(len);
        }
        return Some((w, h, Some(alpha)));
    }
    if data.starts_with(&[0xFF, 0xD8]) {
        return Some((w, h, Some(false)));
    }
    Some((w, h, None))
}

// ──────────────────────────────── store_media ────────────────────────────────

/// Store a file a model produced. The mime type is read from the bytes again (the provider's claim is only used when
/// the bytes say nothing and it names an image, audio or video type); SVG and anything else is stored as it sniffs.
pub(crate) async fn store_media(core: &Arc<Core>, ctx: &AgentCtx, media: GeneratedMedia) -> anyhow::Result<Attachment> {
    let (core, category) = (core.clone(), ctx.category);
    tokio::task::spawn_blocking(move || {
        let a = store_media_blocking(&core, media)?;
        attachments::remember(&attachments::dir(&core), category, &a.id);
        Ok(a)
    })
    .await
    .map_err(|e| anyhow::anyhow!("task failed: {e}"))?
}

pub(crate) fn store_media_blocking(core: &Core, media: GeneratedMedia) -> anyhow::Result<Attachment> {
    if media.data.is_empty() {
        anyhow::bail!("the model sent an empty file");
    }
    if media.data.len() > MAX_ITEM_BYTES {
        anyhow::bail!("generated file is {}, the limit for generated files is {}", att::human_size(media.data.len() as u64), att::human_size(MAX_ITEM_BYTES as u64));
    }
    let claimed = media.mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let mime = match content_mime(&media.data) {
        Some(m) => m,
        None if matches!(classify(&claimed, ""), MediaClass::Image | MediaClass::Audio | MediaClass::Video) && claimed != "image/svg+xml" => claimed.clone(),
        None => "application/octet-stream".to_string(),
    };
    let ext = extension_for_mime(&mime).unwrap_or("bin");
    let digest = blake3::hash(&media.data).to_hex();
    let base = match media.name.as_deref().map(|n| att::clean_name(n, "")).filter(|n| !n.is_empty()) {
        Some(n) => n,
        None => format!("generated-{}.{ext}", &digest.as_str()[..8]),
    };
    // A name that claims another type than the bytes are is renamed, like `send_media` does.
    let (mime, name, _) = decide(&base, &media.data[..media.data.len().min(att::SNIFF_BYTES)]);
    let max = size_cap(core);
    attachments::add_as(&attachments::dir(core), AttachmentSource::Bytes { name, data: media.data }, max, Some(&mime)).map_err(|e| anyhow::anyhow!(e.message))
}

// ──────────────────────────────── convert_media ──────────────────────────────

/// `convert_media`: plan (pure, hardened), run in the sandbox, verify, store.
pub(crate) async fn convert_media(core: &Arc<Core>, ctx: &AgentCtx, req: ConvertInput) -> ToolReply {
    let tools = media_tools().await;
    convert_with(core, ctx, req, tools).await
}

/// [`convert_media`] against a given converter list (tests pass their own).
pub(crate) async fn convert_with(core: &Arc<Core>, ctx: &AgentCtx, req: ConvertInput, tools: MediaTools) -> ToolReply {
    if ctx.mode == PermissionMode::ReadOnly {
        return ToolReply::error("you are in read-only mode: convert_media writes a new file");
    }
    for path in [&req.input, &req.output] {
        if let Err(e) = crate::builds::reach(core, ctx, &ctx.workdir.join(path.trim())).await {
            return ToolReply::error(format!("{e:#}"));
        }
    }
    let (c, x) = (core.clone(), ctx.clone());
    let prep = match tokio::task::spawn_blocking(move || prepare(&c, &x, &req, &tools)).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return ToolReply::error(e),
        Err(e) => return ToolReply::error(format!("convert_media failed: {e}")),
    };
    // The output is a new file of the working copy: the same write rule as any other write.
    match crate::env::check_write_resolved(core, ctx, &prep.prepared.output) {
        PolicyDecision::Allow => {}
        PolicyDecision::Ask { reason, .. } | PolicyDecision::Deny { reason } => return ToolReply::error(format!("not allowed to write the output: {reason}")),
    }
    let mut failures: Vec<String> = Vec::new();
    for cmd in &prep.prepared.cmds {
        match run_candidate(core, ctx, &prep, cmd).await {
            Ok(done) => {
                core.touch_agent_index(ctx.agent);
                return finish(core, ctx.category, &prep, cmd, done, &failures);
            }
            Err(why) => failures.push(format!("{} failed: {why}", cmd.engine.label())),
        }
    }
    core.touch_agent_index(ctx.agent);
    ToolReply::error(format!("the conversion failed. {}", failures.join(" ")))
}

struct Prep {
    prepared: pm::Prepared,
    wreal: PathBuf,
    dirs: pm::RunDirs,
    input_rel: String,
    output_rel: String,
}

fn prepare(core: &Core, ctx: &AgentCtx, req: &ConvertInput, tools: &MediaTools) -> Result<Prep, String> {
    let wreal = work_root(ctx)?;
    let c = req.validate()?;
    let prepared = pm::prepare(&ctx.workdir, &c, tools)?;
    // The checks of `prepare` leave the secret and shelf rules to the daemon, which knows its own directories.
    for p in [&prepared.input, &prepared.output] {
        if core.is_secret(p) || in_shelves(core, p) {
            return Err("that location is protected".into());
        }
    }
    let magick = prepared.cmds.iter().any(|c| c.needs_magick_policy);
    let policy_dir = core.cfg.data_dir.join("media").join("magick-policy");
    let tmp_dir = crate::env::sandbox_tmp(&core.cfg, ctx);
    if magick {
        pm::write_magick_policy(&policy_dir).map_err(|e| format!("can't write the ImageMagick policy: {e}"))?;
        std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("can't create the converter's temp folder: {e}"))?;
    }
    Ok(Prep { prepared, wreal, dirs: pm::RunDirs { magick_policy_dir: policy_dir, tmp_dir }, input_rel: c.input, output_rel: c.output })
}

/// What a candidate left behind.
struct Done {
    data: Vec<u8>,
    mime: String,
    in_size: u64,
}

fn stamp(p: &Path) -> Option<(u64, i64, i64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
}

async fn run_candidate(core: &Arc<Core>, ctx: &AgentCtx, prep: &Prep, cmd: &pm::Cmd) -> Result<Done, String> {
    let out = &prep.prepared.output;
    let before = stamp(out);
    let mut req = cmd.exec_request(&ctx.workdir, Some(&prep.dirs))?;
    let cfg = &core.cfg;
    req.sandboxed = cfg.sandbox;
    req.allow_network = false;
    req.deny_unix_sockets = vec![cfg.socket.clone()];
    req.secret_paths = vec![cfg.auth_dir(), cfg.db_path()];
    req.state_dir = Some(cfg.sandbox_state_dir());
    let res = mlc_policy::exec(req).await;
    let exec = match res {
        Ok(o) => o,
        Err(e) => return Err(format!("could not run: {e}")),
    };
    let after = stamp(out);
    let wrote = after.is_some() && after != before;
    let cleanup = |wrote: bool| {
        // Only a file this candidate created is removed (never one that was there before).
        if wrote && before.is_none() {
            let _ = std::fs::remove_file(out);
        }
    };
    if exec.timed_out {
        cleanup(wrote);
        return Err("it ran out of time".into());
    }
    if exec.exit_code != 0 {
        cleanup(wrote);
        return Err(format!("exit {}{}", exec.exit_code, tail(&exec.stderr)));
    }
    if !wrote {
        return Err(format!("it exited 0 but wrote no output (is `at_seconds` past the end?){}", tail(&exec.stderr)));
    }
    let meta = std::fs::symlink_metadata(out).map_err(|e| format!("no output: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("the output is not a regular file".into());
    }
    if meta.len() == 0 {
        cleanup(true);
        return Err("it wrote an empty file".into());
    }
    if meta.len() > cmd.max_output_bytes {
        cleanup(before.is_none());
        return Err(format!("the result is {}, over the {} limit for this type; use resize or quality", att::human_size(meta.len()), att::human_size(cmd.max_output_bytes)));
    }
    let shown = prep.output_rel.as_str();
    let data = read_regular(core, &prep.wreal, out, shown, cmd.max_output_bytes.min(HARD_MAX_BYTES))?;
    // The output must be what its extension says (an engine that wrote an error page or text is not trusted).
    let want = classify("", &prep.output_rel);
    let got = content_mime(&data);
    let ok = match (&got, want) {
        (Some(m), w) => {
            let g = classify(m, "");
            g == w || (w == MediaClass::Video && g == MediaClass::Audio) || (w == MediaClass::Audio && g == MediaClass::Video)
        }
        (None, _) => false,
    };
    if !ok {
        cleanup(before.is_none());
        return Err(format!("the output is not a valid {} file", want.label().to_lowercase()));
    }
    Ok(Done { data, mime: got.unwrap_or_default(), in_size: std::fs::metadata(&prep.prepared.input).map(|m| m.len()).unwrap_or(0) })
}

/// The last words of a converter's stderr, one line, for an error text.
fn tail(stderr: &str) -> String {
    let line = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    let clean: String = att::sanitize_text(line).chars().take(200).collect();
    if clean.trim().is_empty() { String::new() } else { format!(": {}", clean.trim()) }
}

fn finish(core: &Core, category: CategoryId, prep: &Prep, cmd: &pm::Cmd, done: Done, failures: &[String]) -> ToolReply {
    let max = size_cap(core);
    let size = done.data.len() as u64;
    let name = att::clean_name(&prep.output_rel, "converted");
    if size > max {
        return ToolReply::error(format!(
            "converted {} to {} with {}, but the result is {}, over the chat limit of {}; the file is kept in your workspace. Try resize or quality.",
            prep.input_rel,
            prep.output_rel,
            cmd.engine.label(),
            att::human_size(size),
            att::human_size(max)
        ));
    }
    let a = match attachments::add_as(&attachments::dir(core), AttachmentSource::Bytes { name, data: done.data }, max, Some(&done.mime)) {
        Ok(a) => a,
        Err(e) => return ToolReply::error(format!("converted, but storing the result failed: {}", e.message)),
    };
    attachments::remember(&attachments::dir(core), category, &a.id);
    let mut text = format!(
        "Converted {} ({}, {}) to {} ({}, {}) with {} and showed it in the chat. Used {}.",
        prep.input_rel,
        prep.prepared.sniffed_mime,
        att::human_size(done.in_size),
        prep.output_rel,
        a.mime,
        att::human_size(size),
        cmd.engine.label(),
        cmd.display()
    );
    for n in &cmd.notes {
        text.push_str(&format!(" Note: {n}."));
    }
    if prep.prepared.overwrites {
        text.push_str(" The existing output file was replaced.");
    }
    for f in failures {
        text.push_str(&format!(" ({f}; the next converter was used.)"));
    }
    ToolReply::done(text).with_attachments(vec![a])
}

// ─────────────────────────── the Claude Code route ───────────────────────────

fn posted() -> &'static Mutex<HashMap<AgentId, VecDeque<Instant>>> {
    static P: OnceLock<Mutex<HashMap<AgentId, VecDeque<Instant>>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Reserve `n` files for `agent`; false when it already posted [`POST_MAX`] in the window.
fn reserve(agent: AgentId, n: usize) -> bool {
    let mut m = posted().lock().unwrap_or_else(|e| e.into_inner());
    let q = m.entry(agent).or_default();
    while q.front().is_some_and(|t| t.elapsed() > POST_WINDOW) {
        q.pop_front();
    }
    if q.len() + n > POST_MAX {
        return false;
    }
    let now = Instant::now();
    q.extend(std::iter::repeat_n(now, n));
    true
}

/// An `InvokeTool` result of a Claude Code agent: no writer of `mlc-agent` owns a message there, so the parts of the
/// call (caption, files, a decision card) are posted here as one complete message of the agent. At most 8 files
/// per agent per five minutes; over that the files stay stored and the tool answer says they were not shown.
pub(crate) fn finish_invocation(core: &Core, ctx: &AgentCtx, inv: ToolInvocation) -> ToolOutput {
    let ToolInvocation { mut output, state: _, attachments: _, mut parts } = inv;
    if parts.is_empty() {
        return output;
    }
    let files = parts.iter().filter(|p| matches!(p, Part::Attachment { .. })).count();
    if files > 0 && !reserve(ctx.agent, files) {
        // Keep everything that is not a file or its caption (a decision card must still be shown).
        parts.retain(|p| !matches!(p, Part::Attachment { .. } | Part::Text { .. }));
        output.output.push_str(&format!("\n(Not shown in the chat: at most {POST_MAX} files per {} minutes.)", POST_WINDOW.as_secs() / 60));
        if parts.is_empty() {
            return output;
        }
    }
    post_parts(core, ctx, parts);
    output
}

/// Post `parts` as one complete message of the agent in its own room (not forwarded to other agents).
pub(crate) fn post_parts(core: &Core, ctx: &AgentCtx, parts: Vec<Part>) -> Message {
    let msg = Message {
        id: MessageId::new(),
        category: ctx.category,
        room: ctx.room,
        author: Author::Agent(ctx.agent),
        created_ms: mlc_protocol::now_ms(),
        parts,
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    core.publish(Event::MessageCreated(msg.clone()));
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_auth::{AuthManager, MemoryTokenStore};
    use mlc_protocol::media::{MediaEngine, MediaTool};
    use mlc_protocol::{CategoryId, ChannelId, Room};
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn image_facts_read_size_and_transparency_from_the_header() {
        let png = |color: u8, extra: &[u8]| {
            let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x03\x60\0\0\x04\x80\x08".to_vec();
            b.extend([color, 0, 0, 0, 0, 0, 0, 0]);
            b.extend_from_slice(extra);
            b
        };
        assert_eq!(image_facts(&png(2, b"")), Some((864, 1152, Some(false))));
        assert_eq!(image_facts(&png(6, b"")), Some((864, 1152, Some(true))));
        assert_eq!(image_facts(&png(4, b"")), Some((864, 1152, Some(true))));
        // A palette image is transparent only with a tRNS chunk before the pixels.
        assert_eq!(image_facts(&png(3, b"\0\0\0\x01tRNS\0\0\0\0\0")), Some((864, 1152, Some(true))));
        assert_eq!(image_facts(&png(3, b"\0\0\0\x01IDAT\0\0\0\0\0\0\0\0\x01tRNS\0")), Some((864, 1152, Some(false))));
        let jpeg = b"\xff\xd8\xff\xc0\0\x11\x08\0\x10\0\x20\x03\x01\x22\0\x02\x11\x01\x03\x11\x01\xff\xd9";
        assert_eq!(image_facts(jpeg), Some((32, 16, Some(false))));
        assert_eq!(image_facts(b"not an image at all"), None);
        assert_eq!(image_facts(&png(6, b"")[..20]), None, "a cut header");
    }

    // ── fixtures ──

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for b in data {
            c ^= *b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }

    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32).to_be_bytes().to_vec();
        let mut crc_in = kind.to_vec();
        crc_in.extend_from_slice(body);
        v.extend_from_slice(&crc_in);
        v.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        v
    }

    /// A valid RGB PNG (uncompressed deflate blocks), `w` x `h`, one flat colour.
    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut raw = Vec::new();
        for _ in 0..h {
            let filter_none = 0u8;
            raw.push(filter_none);
            for _ in 0..w {
                raw.extend_from_slice(&[200, 40, 40]);
            }
        }
        let mut z = vec![0x78, 0x01];
        let mut chunks = raw.chunks(65535).peekable();
        while let Some(c) = chunks.next() {
            z.push(u8::from(chunks.peek().is_none()));
            z.extend_from_slice(&(c.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            z.extend_from_slice(c);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for x in &raw {
            a = (a + *x as u32) % 65521;
            b = (b + a) % 65521;
        }
        z.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend(chunk(b"IHDR", &ihdr));
        out.extend(chunk(b"IDAT", &z));
        out.extend(chunk(b"IEND", &[]));
        out
    }

    struct Fx {
        _home: tempfile::TempDir,
        core: Arc<Core>,
        ctx: AgentCtx,
    }

    fn fx() -> Fx {
        let home = tempfile::Builder::new().prefix("mlcmedia").tempdir().unwrap();
        let mut cfg = crate::config::DaemonConfig::with_data_dir(home.path().join("data"));
        cfg.sandbox = false;
        cfg.allow_network = false;
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let store = mlc_store::Store::open(cfg.db_path()).unwrap();
        let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        let core = Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default()));
        let workdir = home.path().join("work");
        std::fs::create_dir_all(&workdir).unwrap();
        let ctx = AgentCtx {
            agent: AgentId::new(),
            name: "Ann".into(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            branch: "agent/ann".into(),
            workdir,
            mode: PermissionMode::WorkspaceWrite,
        };
        Fx { _home: home, core, ctx }
    }

    impl Fx {
        fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
            let p = self.ctx.workdir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, data).unwrap();
            p
        }
        fn send(&self, path: &str) -> ToolReply { send_media_blocking(&self.core, &self.ctx, &SendMediaInput { path: path.into(), caption: None, name: None }) }
        fn stored(&self, a: &Attachment) -> Vec<u8> { std::fs::read(attachments::dir(&self.core).join(&a.id.as_str()[..2]).join(a.id.as_str())).unwrap() }
    }

    fn only_sips() -> MediaTools {
        MediaTools { tools: vec![MediaTool { engine: MediaEngine::Sips, path: "/usr/bin/sips".into(), version: None }] }
    }
    fn have(path: &str) -> bool { Path::new(path).exists() }

    fn convert_req(input: &str, output: &str) -> ConvertInput {
        ConvertInput { input: input.into(), output: output.into(), resize: None, quality: None, at_seconds: None, max_seconds: None }
    }

    // ── name and content ──

    #[test]
    fn a_name_that_claims_more_than_the_content_is_renamed() {
        // Text called x.png: shown as text, never as an image.
        let (mime, name, from) = decide("x.png", b"just some words\n");
        assert_eq!((mime.as_str(), name.as_str(), from.as_deref()), ("text/plain", "x.txt", Some("x.png")));
        // A web page called x.png stays download-only.
        let (mime, name, _) = decide("x.png", b"<!DOCTYPE html><p>hi");
        assert_eq!((mime.as_str(), name.as_str()), ("text/html", "x.html"));
        // An mp3 called x.png is audio.
        let (mime, name, _) = decide("x.png", b"ID3\x04\0\0\0\0\0\0rest");
        assert_eq!((mime.as_str(), name.as_str()), ("audio/mpeg", "x.mp3"));
        // A real png under a wrong or no extension keeps its name and gets its real type.
        let p = png(2, 2);
        let (mime, name, from) = decide("shot.dat", &p);
        assert_eq!((mime.as_str(), name.as_str(), from), ("image/png", "shot.dat", None));
        // Plain text keeps text names, SVG stays an image, and unknown binary defers to the name.
        assert_eq!(decide("main.rs", b"fn main() {}").0, "text/plain");
        assert_eq!(decide("notes.md", b"# hi").0, "text/markdown");
        assert_eq!(decide("logo.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>").0, "image/svg+xml");
        let (mime, name, from) = decide("dump.bz2", &[0x80, 0x81, 0x00, 0xff, 0x10]);
        assert_eq!((mime.as_str(), name.as_str(), from), ("application/octet-stream", "dump.bz2", None));
    }

    // ── send_media ──

    #[test]
    fn send_media_stores_the_file_and_trusts_the_bytes() {
        let f = fx();
        let p = png(4, 3);
        f.write("out/shot.png", &p);
        let r = f.send("out/shot.png");
        assert_eq!(r.state, mlc_agent::ReplyState::Done, "{}", r.text);
        assert!(r.text.starts_with("Sent shot.png (image/png, "), "{}", r.text);
        let a = &r.attachments[0];
        assert_eq!((a.mime.as_str(), a.name.as_str(), a.size), ("image/png", "shot.png", p.len() as u64));
        assert_eq!(f.stored(a), p);
        // An absolute path inside the working copy works too (as the model sees it after `pwd`).
        let abs = f.ctx.workdir.join("out/shot.png");
        assert_eq!(f.send(abs.to_str().unwrap()).attachments[0], *a);

        // A wav and an mp3 get their real types; a text file called x.png is renamed.
        let wav = pcm16_wav();
        f.write("sound.bin", &wav);
        assert_eq!(f.send("sound.bin").attachments[0].mime, "audio/wav");
        f.write("fake.png", b"MSL script, not a picture\n");
        let r = f.send("fake.png");
        assert_eq!((r.attachments[0].name.as_str(), r.attachments[0].mime.as_str()), ("fake.txt", "text/plain"));
        assert!(r.text.contains("not what its extension says"), "{}", r.text);
        // The shown name can be chosen, and is cleaned.
        let r = send_media_blocking(&f.core, &f.ctx, &SendMediaInput { path: "out/shot.png".into(), caption: Some("hi".into()), name: Some("../../evil/pic.png".into()) });
        assert_eq!(r.attachments[0].name, "pic.png");
    }

    fn pcm16_wav() -> Vec<u8> { mlc_protocol::media::pcm16_to_wav(&[0u8; 480], 24000, 1) }

    #[test]
    fn send_media_refuses_what_is_not_the_agents_own_file() {
        let f = fx();
        let outside = f.ctx.workdir.parent().unwrap().join("secret.txt");
        std::fs::write(&outside, b"top secret").unwrap();
        f.write("ok.txt", b"fine");
        f.write(".git/config", b"[core]");
        f.write("dir/inner.txt", b"x");

        let refused = |r: ToolReply, needle: &str| {
            assert_eq!(r.state, mlc_agent::ReplyState::Error, "{}", r.text);
            assert!(r.text.contains(needle), "{needle} not in {}", r.text);
            assert!(r.attachments.is_empty());
        };
        // ../ and absolute paths out of the working copy.
        refused(f.send("../secret.txt"), "outside your working copy");
        refused(f.send(outside.to_str().unwrap()), "outside your working copy");
        refused(f.send("dir/../../secret.txt"), "outside your working copy");
        // A link to a file outside, and a folder link that leads out.
        symlink(&outside, f.ctx.workdir.join("link.txt")).unwrap();
        refused(f.send("link.txt"), "outside your working copy");
        symlink(outside.parent().unwrap(), f.ctx.workdir.join("up")).unwrap();
        refused(f.send("up/secret.txt"), "outside your working copy");
        // A link inside the working copy to a file inside it resolves (it is the agent's own file) but is still sent as that file.
        symlink(f.ctx.workdir.join("ok.txt"), f.ctx.workdir.join("inner-link.txt")).unwrap();
        assert_eq!(f.send("inner-link.txt").state, mlc_agent::ReplyState::Done);
        // .git, folders, the working copy itself, missing files, empty files, NUL in the path.
        refused(f.send(".git/config"), "inside .git");
        refused(f.send("dir"), "folder");
        refused(f.send("."), "working copy itself");
        refused(f.send("missing.png"), "does not exist");
        f.write("empty.txt", b"");
        refused(f.send("empty.txt"), "empty");
        refused(f.send("a\0b"), "must be a file");
        refused(f.send("   "), "must be a file");
    }

    #[test]
    fn send_media_refuses_credentials_special_files_and_the_shelf() {
        let f = fx();
        // A working copy that contains daemon-private places: the database and the auth dir stay refused.
        let mut ctx = f.ctx.clone();
        ctx.workdir = f.core.cfg.data_dir.clone();
        let rel_db = f.core.cfg.db_path().strip_prefix(&f.core.cfg.data_dir).unwrap().to_path_buf();
        let r = send_media_blocking(&f.core, &ctx, &SendMediaInput { path: rel_db.to_string_lossy().into_owned(), caption: None, name: None });
        assert!(r.text.contains("credential location"), "{}", r.text);
        let auth = f.core.cfg.auth_dir();
        std::fs::create_dir_all(&auth).unwrap();
        std::fs::write(auth.join("token.json"), b"{}").unwrap();
        let rel = auth.join("token.json").strip_prefix(&f.core.cfg.data_dir).unwrap().to_path_buf();
        let r = send_media_blocking(&f.core, &ctx, &SendMediaInput { path: rel.to_string_lossy().into_owned(), caption: None, name: None });
        assert!(r.text.contains("credential location"), "{}", r.text);
        // The skill shelves.
        let shelf = mlc_skills::shelf::shelf_root(&f.core.cfg.data_dir, ctx.agent);
        std::fs::create_dir_all(shelf.join("s")).unwrap();
        std::fs::write(shelf.join("s/SKILL.md"), b"x").unwrap();
        let rel = shelf.join("s/SKILL.md").strip_prefix(&f.core.cfg.data_dir).unwrap().to_path_buf();
        let r = send_media_blocking(&f.core, &ctx, &SendMediaInput { path: rel.to_string_lossy().into_owned(), caption: None, name: None });
        assert!(r.text.contains("skill shelves"), "{}", r.text);

        // A fifo does not hang the call and is not a regular file.
        let fifo = f.ctx.workdir.join("pipe");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let r = f.send("pipe");
        assert!(r.text.contains("not a regular file"), "{}", r.text);
    }

    #[test]
    fn send_media_enforces_the_size_setting_and_says_how_to_shrink() {
        let f = fx();
        f.core.store.set_setting(att::MAX_BYTES_SETTING, &serde_json::json!(2048)).unwrap();
        f.write("big.png", &vec![b'x'; 4096]);
        let r = f.send("big.png");
        assert_eq!(r.state, mlc_agent::ReplyState::Error);
        assert_eq!(r.text, "big.png is 4.0 KB, the limit is 2.0 KB; convert or shrink it (convert_media)");
        f.write("small.png", &png(2, 2));
        assert_eq!(f.send("small.png").state, mlc_agent::ReplyState::Done);
        // A hard ceiling no setting lifts.
        f.core.store.set_setting(att::MAX_BYTES_SETTING, &serde_json::json!(u64::MAX / 2)).unwrap();
        assert_eq!(size_cap(&f.core), HARD_MAX_BYTES);
    }

    #[test]
    fn a_file_that_grows_while_it_is_read_is_still_capped() {
        // read_regular reads at most max + 1 bytes however big the file became after the size check.
        let f = fx();
        let p = f.write("grow.bin", &vec![1u8; 10_000]);
        let wreal = real_path(&f.ctx.workdir);
        let e = read_regular(&f.core, &wreal, &real_path(&p), "grow.bin", 100).unwrap_err();
        assert!(e.contains("limit"), "{e}");
    }

    // ── generated media ──

    #[test]
    fn generated_media_is_sniffed_named_and_capped() {
        let f = fx();
        let p = png(3, 3);
        // The provider claims jpeg; the bytes are a png.
        let a = store_media_blocking(&f.core, GeneratedMedia { mime: "image/jpeg".into(), name: None, data: p.clone() }).unwrap();
        assert_eq!(a.mime, "image/png");
        assert!(a.name.starts_with("generated-") && a.name.ends_with(".png"), "{}", a.name);
        assert_eq!(f.stored(&a), p);
        // Audio from a model (wav) and a hostile name.
        let a = store_media_blocking(&f.core, GeneratedMedia { mime: "audio/wav".into(), name: Some("../../etc/voice.wav".into()), data: pcm16_wav() }).unwrap();
        assert_eq!((a.mime.as_str(), a.name.as_str()), ("audio/wav", "voice.wav"));
        // HTML claimed as an image is download-only html.
        let a = store_media_blocking(&f.core, GeneratedMedia { mime: "image/png".into(), name: Some("cat.png".into()), data: b"<html><script>x</script>".to_vec() }).unwrap();
        assert_eq!((a.mime.as_str(), a.name.as_str(), a.kind), ("text/html", "cat.html", mlc_protocol::AttachmentKind::Html));
        // Empty and oversize are refused.
        assert!(store_media_blocking(&f.core, GeneratedMedia { mime: "image/png".into(), name: None, data: vec![] }).is_err());
        let e = store_media_blocking(&f.core, GeneratedMedia { mime: "image/png".into(), name: None, data: vec![0; MAX_ITEM_BYTES + 1] }).unwrap_err();
        assert!(e.to_string().contains("limit for generated files"), "{e}");
    }

    // ── convert_media ──

    #[tokio::test]
    async fn with_only_sips_a_png_becomes_a_jpeg_and_says_so() {
        if !have("/usr/bin/sips") {
            return;
        }
        let f = fx();
        f.write("in/photo.png", &png(32, 24));
        let r = convert_with(&f.core, &f.ctx, convert_req("in/photo.png", "out/photo.jpg"), only_sips()).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Done, "{}", r.text);
        assert!(r.text.contains("with sips") && r.text.contains("Used sips "), "{}", r.text);
        let a = &r.attachments[0];
        assert_eq!((a.mime.as_str(), a.name.as_str()), ("image/jpeg", "photo.jpg"));
        assert!(f.stored(a).starts_with(&[0xFF, 0xD8, 0xFF]));
        assert!(f.ctx.workdir.join("out/photo.jpg").is_file(), "the file stays in the working copy");
        // A resize through sips (fit by max edge is not offered; width x height is rewritten by the planner or refused cleanly).
        let r = convert_with(&f.core, &f.ctx, ConvertInput { resize: Some("50%".into()), ..convert_req("in/photo.png", "out/half.jpg") }, only_sips()).await;
        assert!(matches!(r.state, mlc_agent::ReplyState::Done | mlc_agent::ReplyState::Error), "{}", r.text);
    }

    #[tokio::test]
    async fn nothing_installed_lists_what_exists_and_bad_requests_never_run() {
        let f = fx();
        f.write("a.png", &png(8, 8));
        let r = convert_with(&f.core, &f.ctx, convert_req("a.png", "b.jpg"), MediaTools::default()).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Error);
        assert!(r.text.contains("no converters found"), "{}", r.text);
        assert!(r.attachments.is_empty());
        // Refused before any engine: output outside, dashes, coders, a text file named png, read-only mode, missing input.
        for (inp, out, needle) in [
            ("a.png", "../b.jpg", ""),
            ("a.png", "/tmp/b.jpg", ""),
            ("a.png", "-b.jpg", "converter options"),
            ("msl:a.png", "b.jpg", ""),
            ("a.png", "b.jpg@x", ""),
            ("a.png", "b.xyz", "not an output format"),
            ("gone.png", "b.jpg", "does not exist"),
        ] {
            let r = convert_with(&f.core, &f.ctx, convert_req(inp, out), only_sips()).await;
            assert_eq!(r.state, mlc_agent::ReplyState::Error, "{inp} -> {out}: {}", r.text);
            assert!(r.text.contains(needle), "{inp} -> {out}: {}", r.text);
            assert!(!f.ctx.workdir.join("b.jpg").exists());
        }
        f.write("script.png", b"push graphic-context\nviewbox 0 0 1 1\n");
        let r = convert_with(&f.core, &f.ctx, convert_req("script.png", "s.jpg"), only_sips()).await;
        assert!(r.text.contains("not an image"), "{}", r.text);
        let mut ro = f.ctx.clone();
        ro.mode = PermissionMode::ReadOnly;
        let r = convert_with(&f.core, &ro, convert_req("a.png", "b.jpg"), only_sips()).await;
        assert!(r.text.contains("read-only"), "{}", r.text);
        // A link as the output is never written through.
        let outside = f.ctx.workdir.parent().unwrap().join("victim.jpg");
        std::fs::write(&outside, b"mine").unwrap();
        symlink(&outside, f.ctx.workdir.join("trap.jpg")).unwrap();
        let r = convert_with(&f.core, &f.ctx, convert_req("a.png", "trap.jpg"), only_sips()).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Error, "{}", r.text);
        assert_eq!(std::fs::read(&outside).unwrap(), b"mine");
    }

    /// A stand-in for ImageMagick that can be told what to do.
    fn fake_magick(dir: &Path, body: &str) -> MediaTool {
        let p = dir.join("magick");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        MediaTool { engine: MediaEngine::Magick, path: p.to_string_lossy().into_owned(), version: None }
    }

    #[tokio::test]
    async fn a_failing_first_engine_falls_back_and_a_silent_success_is_not_trusted() {
        if !have("/usr/bin/sips") {
            return;
        }
        let f = fx();
        f.write("a.png", &png(16, 16));
        let bin = f.ctx.workdir.parent().unwrap().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // magick fails, sips takes over, the answer reports the failure.
        let mut t = only_sips();
        t.tools.insert(0, fake_magick(&bin, "echo 'magick: delegate failed' >&2; exit 1"));
        let r = convert_with(&f.core, &f.ctx, convert_req("a.png", "b.jpg"), t).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Done, "{}", r.text);
        assert!(r.text.contains("ImageMagick failed") && r.text.contains("delegate failed") && r.text.contains("with sips"), "{}", r.text);
        // magick exits 0 and writes nothing: that is not a conversion, and an old output file is not taken for the result.
        f.write("old.jpg", b"\xFF\xD8\xFFold");
        let silent = MediaTools { tools: vec![fake_magick(&bin, "exit 0")] };
        let r = convert_with(&f.core, &f.ctx, convert_req("a.png", "old.jpg"), silent.clone()).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Error, "{}", r.text);
        assert!(r.text.contains("wrote no output"), "{}", r.text);
        assert_eq!(std::fs::read(f.ctx.workdir.join("old.jpg")).unwrap(), b"\xFF\xD8\xFFold", "the old file is untouched");
        // An engine that writes text under a .jpg name is refused and its output removed.
        let liar = MediaTools { tools: vec![fake_magick(&bin, "for last; do :; done; printf 'not an image' > \"${last#*:}\"")] };
        let r = convert_with(&f.core, &f.ctx, convert_req("a.png", "liar.jpg"), liar).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Error, "{}", r.text);
        assert!(!f.ctx.workdir.join("liar.jpg").exists(), "{}", r.text);
        // The ImageMagick policy directory was written for the fake engine runs.
        assert!(f.core.cfg.data_dir.join("media/magick-policy/policy.xml").is_file());
    }

    #[tokio::test]
    async fn a_poster_frame_past_the_end_of_a_video_fails_cleanly() {
        let ffmpeg = "/opt/homebrew/bin/ffmpeg";
        if !have(ffmpeg) {
            return;
        }
        let f = fx();
        let video = f.ctx.workdir.join("clip.mp4");
        let ok = std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc=duration=1:size=64x48:rate=5", "-pix_fmt", "yuv420p", "-y"])
            .arg(&video)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let ff = MediaTools { tools: vec![MediaTool { engine: MediaEngine::Ffmpeg, path: ffmpeg.into(), version: None }] };
        let r = convert_with(&f.core, &f.ctx, ConvertInput { at_seconds: Some(0.2), ..convert_req("clip.mp4", "poster.png") }, ff.clone()).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Done, "{}", r.text);
        assert_eq!(r.attachments[0].mime, "image/png");
        let r = convert_with(&f.core, &f.ctx, ConvertInput { at_seconds: Some(60.0), ..convert_req("clip.mp4", "late.png") }, ff).await;
        assert_eq!(r.state, mlc_agent::ReplyState::Error, "{}", r.text);
        assert!(r.text.contains("no output"), "{}", r.text);
        assert!(!f.ctx.workdir.join("late.png").exists());
    }

    // ── detection and the Claude Code route ──

    #[tokio::test]
    async fn detection_reports_what_is_installed_and_is_cached() {
        let a = media_tools().await;
        let b = media_tools().await;
        assert_eq!(a, b, "the second answer comes from the cache");
        for t in &a.tools {
            assert!(Path::new(&t.path).is_absolute());
        }
        assert_eq!(a.find(MediaEngine::Sips).is_some(), have("/usr/bin/sips"));
    }

    #[test]
    fn files_posted_on_the_claude_route_are_capped_and_cards_still_show() {
        let f = fx();
        let mut rx = f.core.bus.subscribe();
        let att = |n: usize| Part::Attachment {
            attachment: Attachment {
                id: mlc_protocol::attachment::AttachmentId::parse(&format!("{n:064x}")).unwrap(),
                name: format!("f{n}.png"),
                size: 1,
                mime: "image/png".into(),
                kind: mlc_protocol::AttachmentKind::Image,
                language: None,
            },
        };
        let inv = |parts: Vec<Part>| ToolInvocation { output: ToolOutput { output: "Sent.".into(), is_error: false }, state: mlc_agent::ReplyState::Done, attachments: vec![], parts };
        // A caption and a file are one message of the agent.
        let out = finish_invocation(&f.core, &f.ctx, inv(vec![Part::Text { text: "look".into() }, att(1)]));
        assert_eq!(out.output, "Sent.");
        let Event::MessageCreated(m) = rx.try_recv().unwrap() else { panic!("a message") };
        assert_eq!((m.author, m.room, m.parts.len(), m.status), (Author::Agent(f.ctx.agent), f.ctx.room, 2, MessageStatus::Complete));
        // 7 more fit, the next ones do not, and the tool answer says so.
        for n in 2..=8 {
            finish_invocation(&f.core, &f.ctx, inv(vec![att(n)]));
            assert!(matches!(rx.try_recv().unwrap(), Event::MessageCreated(_)));
        }
        let out = finish_invocation(&f.core, &f.ctx, inv(vec![Part::Text { text: "again".into() }, att(9)]));
        assert!(out.output.contains("Not shown in the chat"), "{}", out.output);
        assert!(rx.try_recv().is_err(), "nothing was posted");
        // Another agent has its own allowance; a call without parts posts nothing.
        let mut other = f.ctx.clone();
        other.agent = AgentId::new();
        finish_invocation(&f.core, &other, inv(vec![att(10)]));
        assert!(matches!(rx.try_recv().unwrap(), Event::MessageCreated(_)));
        assert_eq!(finish_invocation(&f.core, &other, inv(vec![])).output, "Sent.");
        assert!(rx.try_recv().is_err());
    }
}
