//! `send_files` (docs/specs/agentic-ui.md, "Files between agents"): an agent hands files and folders to any agent of its
//! project.
//!
//! * They are copied into a new folder of the receiver's inbox (`from-<sender>-<n>`), outside every working copy, so
//!   nothing is committed or merged for it. The copy shares its blocks with the original where the disk can (APFS).
//! * Only files of the sender's own working copy or inbox go. Links are followed first: what lies outside, in `.git`,
//!   in the skill shelves or in a credential location is refused, or left out when it is inside a folder (and said so).
//! * The receiver is told where they are and who sent them, as with any message to it: one that is busy or waits for a
//!   limit reads it then, one in error is brought back, one that is off finds it when it is turned on.
//! * Both chats show one line (`Part::FilesSent`).

use crate::core::Core;
use crate::routing::at_name;
use mlc_agent::fs::real_path;
use mlc_agent::{AgentCtx, ToolReply};
use mlc_protocol::files_sent::{MAX_FILES, MAX_NAMES, MAX_PATHS, MAX_TEXT, SendFilesInput, SentFiles};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::{self, MentionRole};
use mlc_protocol::*;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A regular file to copy, checked and open: what its path names later does not matter.
struct Source {
    file: File,
    bytes: u64,
    /// Where it goes, relative to the folder of the transfer.
    rel: PathBuf,
}

#[derive(Default)]
struct Found {
    /// Relative path and where the file really is; opened when it is copied (a folder may hold thousands).
    files: Vec<(PathBuf, PathBuf)>,
    /// Entries of folders that are not sent, with the reason.
    left_out: Vec<String>,
}

pub(crate) async fn send(core: &Arc<Core>, ctx: &AgentCtx, req: SendFilesInput) -> ToolReply {
    match try_send(core, ctx, req).await {
        Ok(r) => r,
        Err(e) => ToolReply::error(e),
    }
}

async fn try_send(core: &Arc<Core>, ctx: &AgentCtx, req: SendFilesInput) -> Result<ToolReply, String> {
    let text = req.text.trim().to_string();
    if text.chars().count() > MAX_TEXT {
        return Err(format!("text is too long ({} characters, at most {MAX_TEXT}): put the rest into a file", text.chars().count()));
    }
    if req.paths.is_empty() || req.paths.len() > MAX_PATHS {
        return Err(format!("paths names 1 to {MAX_PATHS} files or folders ({} given); a folder goes whole", req.paths.len()));
    }
    let me = core.agent_info(ctx.agent).map_err(|e| e.message)?;
    let to = receiver(core, &me, &req.to)?;
    let at = at_name(&to.spec.name);
    let blind = opens_no_paths(core, &to).await;
    for p in &req.paths {
        crate::builds::reach_all(core, ctx, &ctx.workdir.join(p.trim())).await.map_err(|e| format!("{e:#}"))?;
    }
    let (c, x) = (core.clone(), ctx.clone());
    let found = tokio::task::spawn_blocking(move || collect(&c, &x, &req.paths)).await.map_err(|e| format!("the files could not be read: {e}"))??;
    if blind && found.files.len() > mlc_protocol::tuning::MAX_REQUEST_FILES {
        return Err(format!("{at} cannot open folders: it takes at most {} files at once ({} given)", mlc_protocol::tuning::MAX_REQUEST_FILES, found.files.len()));
    }
    // Asked once everything is known to be right: both count what is sent.
    let wakes = crate::workflow::may_post(core, ctx, &text).map_err(|e| format!("{e:#}"))?;
    if !core.may_forward(me.id, to.id) {
        return Err(format!("too many messages to {at} in a short time: wait for it, or send everything at once (a folder goes whole)"));
    }
    let (c, x, from, receiver) = (core.clone(), ctx.clone(), me.clone(), to.clone());
    let (sent, left_out) = tokio::task::spawn_blocking(move || copy_all(&c, &x, &from, &receiver, found, blind)).await.map_err(|e| format!("the files could not be copied: {e}"))??;

    let mut msg = crate::agents::text_message(to.category, to.room, Author::Agent(me.id), &text);
    if text.is_empty() {
        msg.parts.clear();
    }
    msg.parts.push(Part::FilesSent { sent: sent.clone() });
    core.publish(Event::MessageCreated(msg.clone()));
    let then = if !wakes {
        "It is not woken for them: it sees them when it reads its room."
    } else {
        // It may have changed while the files were copied.
        let to = core.agent_info(to.id).map_err(|e| e.message)?;
        let off = core.effective_state(&to).lifecycle() == Lifecycle::Offline;
        if off || !core.deliver_existing(&to, &msg) {
            crate::usage::keep(core, to.id, &msg, &text, &MentionRole::Routed, &[], &[]);
        }
        if off { "It is off, and finds them when it is turned on." } else { "It is told where they are. What it answers is in its room (read_channel)." }
    };
    let mut out = format!("Sent {} to {at} ({}). {then}", if sent.files == 1 { "1 file".to_string() } else { format!("{} files", sent.files) }, attachment::human_size(sent.bytes));
    if !left_out.is_empty() {
        let more = left_out.len().saturating_sub(MAX_NAMES);
        out.push_str(&format!("\nNot sent:\n- {}", left_out[..left_out.len().min(MAX_NAMES)].join("\n- ")));
        if more > 0 {
            out.push_str(&format!("\n- and {more} more"));
        }
    }
    // The sender's own chat has the line only.
    Ok(ToolReply::done(out).with_parts(vec![Part::FilesSent { sent: SentFiles { attachments: vec![], ..sent } }]))
}

/// The agent `name` of the project of `me`.
fn receiver(core: &Core, me: &AgentInfo, name: &str) -> Result<AgentInfo, String> {
    let token = name.trim().trim_start_matches('@');
    let all = core.list_agents(Some(me.category)).map_err(|e| e.message)?;
    let hits: Vec<&AgentInfo> = all.iter().filter(|a| mention::matches(&a.spec.name, token)).collect();
    let to = match hits.as_slice() {
        [one] => (*one).clone(),
        [] => return Err(format!("there is no agent @{} in your project (list_channels shows who is there)", mention::handle(token))),
        many => return Err(format!("{} agents are called @{}: ask the owner to rename one", many.len(), mention::handle(token))),
    };
    if to.id == me.id {
        return Err("that is you: your files are in your workspace already".into());
    }
    if to.meta.fired.is_some() {
        return Err(format!("{} was let go and takes nothing any more", at_name(&to.spec.name)));
    }
    Ok(to)
}

/// The receiver cannot open a path: its model only makes media or calls no tools, or it is the Chordinator, which has
/// no file tools. It gets the files with the message.
async fn opens_no_paths(core: &Core, to: &AgentInfo) -> bool {
    crate::lifecycle::is_builtin(to)
        || crate::spawn::makes_media(core, &to.spec.provider, &to.spec.model).await
        || crate::tuning::model_info(core, &to.spec.provider, &to.spec.model).await.is_some_and(|m| crate::capabilities::tools_fact(&m) == Some(false))
}

// ───────────────────────────── what is sent ─────────────────────────────

/// The files behind `paths`, each checked. A path the agent names that may not be sent is an error; what a folder holds
/// beside is left out.
fn collect(core: &Core, ctx: &AgentCtx, paths: &[String]) -> Result<Found, String> {
    let mut roots = vec![crate::media::work_root(ctx)?];
    roots.push(real_path(&crate::attachments::inbox(core, ctx.category, ctx.agent)));
    let mut out = Found::default();
    let mut tops: Vec<String> = Vec::new();
    for path in paths {
        let path = path.trim();
        if path.is_empty() || path.contains('\0') {
            return Err("a path is empty".into());
        }
        let cand = if Path::new(path).is_absolute() { PathBuf::from(path) } else { ctx.workdir.join(path) };
        // Links first, then the place they lead to is judged.
        let real = real_path(&cand);
        let root = roots.iter().find(|r| real.starts_with(r)).unwrap_or(&roots[0]);
        if let Some(why) = refuse(core, root, &real).or_else(|| core.is_secret(&cand).then_some("a credential location")) {
            return Err(format!("{path} is {why}; only files of your own workspace can be sent"));
        }
        let name = free_name(&tops, &real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into()));
        tops.push(name.clone());
        let meta = std::fs::symlink_metadata(&real).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{path} does not exist in your workspace"),
            _ => format!("can't read {path}: {e}"),
        })?;
        if meta.is_dir() {
            walk(core, root, &real, Path::new(&name), &mut out)?;
        } else if meta.is_file() {
            add(&mut out, name.into(), real)?;
        } else {
            return Err(format!("{path} is not a regular file"));
        }
    }
    if out.files.is_empty() {
        return Err(format!("there is no file to send in {}", paths.join(", ")));
    }
    Ok(out)
}

/// Why the file or folder at `real` may not be sent, if so.
fn refuse(core: &Core, root: &Path, real: &Path) -> Option<&'static str> {
    crate::media::refuse_location(core, root, real).or_else(|| crate::files::agent_rule(real).then_some("a credential location"))
}

/// `name`, or `name-2` and so on when two of the paths end the same (the disk may not tell capitals from small letters).
fn free_name(taken: &[String], name: &str) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut out = name.to_string();
    for n in 2.. {
        if !taken.iter().any(|t| t.to_lowercase() == out.to_lowercase()) {
            break;
        }
        out = format!("{stem}-{n}{ext}");
    }
    out
}

fn add(out: &mut Found, rel: PathBuf, real: PathBuf) -> Result<(), String> {
    if out.files.len() >= MAX_FILES {
        return Err(format!("more than {MAX_FILES} files: send the ones that matter (not build output or dependencies)"));
    }
    out.files.push((rel, real));
    Ok(())
}

fn walk(core: &Core, root: &Path, dir: &Path, rel: &Path, out: &mut Found) -> Result<(), String> {
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(dir).and_then(Iterator::collect).map_err(|e| format!("can't read {}: {e}", rel.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let (path, rel) = (e.path(), rel.join(e.file_name()));
        if e.file_name() == ".git" {
            continue;
        }
        let kind = e.file_type().map_err(|err| format!("can't read {}: {err}", rel.display()))?;
        let real = if kind.is_symlink() { real_path(&path) } else { path };
        let why = match refuse(core, root, &real) {
            Some(why) => why,
            None if kind.is_dir() => {
                walk(core, root, &real, &rel, out)?;
                continue;
            }
            None if std::fs::symlink_metadata(&real).is_ok_and(|m| m.is_file()) => {
                add(out, rel, real)?;
                continue;
            }
            // (A folder it leads to may hold the link itself.)
            None if kind.is_symlink() => "a link to a folder, or to nothing",
            None => "not a regular file",
        };
        out.left_out.push(format!("{} ({why})", rel.display()));
    }
    Ok(())
}

// ───────────────────────────── the copy ─────────────────────────────

/// Copy what was found into a new folder of the receiver's inbox. All of it, or nothing is left behind.
fn copy_all(core: &Core, ctx: &AgentCtx, me: &AgentInfo, to: &AgentInfo, found: Found, blind: bool) -> Result<(SentFiles, Vec<String>), String> {
    let inbox = crate::attachments::ensure_inbox(core, to.category, to.id).map_err(|e| e.message)?;
    let dir = new_folder(&inbox, &format!("from-{}", mention::handle(&me.spec.name))).map_err(|e| format!("the inbox of {} can't be written: {e}", at_name(&to.spec.name)))?;
    let mut sent = SentFiles {
        from: me.id,
        from_name: me.spec.name.clone(),
        to: to.id,
        to_name: to.spec.name.clone(),
        dir: dir.clone(),
        files: 0,
        bytes: 0,
        names: Vec::new(),
        attachments: Vec::new(),
    };
    let copied = found.files.into_iter().try_for_each(|(rel, real)| -> Result<(), String> {
        let shown = rel.display().to_string();
        let src = open(core, ctx, rel, &real)?;
        place(&src, &dir).map_err(|e| format!("{shown} could not be copied: {e}"))?;
        sent.files += 1;
        sent.bytes += src.bytes;
        if sent.names.len() < MAX_NAMES {
            sent.names.push(shown.clone());
        }
        if blind {
            sent.attachments.push(attach(core, to.category, &dir.join(&src.rel)).map_err(|e| format!("{shown}: {e}"))?);
        }
        Ok(())
    });
    if let Err(why) = copied {
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("a transfer that failed is left at {}: {e}", dir.display());
        }
        return Err(why);
    }
    Ok((sent, found.left_out))
}

/// Open the file at `real` and make sure the open one is still a file this agent may send.
fn open(core: &Core, ctx: &AgentCtx, rel: PathBuf, real: &Path) -> Result<Source, String> {
    let inbox = real_path(&crate::attachments::inbox(core, ctx.category, ctx.agent));
    let root = if real.starts_with(&inbox) { inbox } else { crate::media::work_root(ctx)? };
    let (file, meta) = crate::media::open_regular(core, &root, real, &rel.display().to_string())?;
    Ok(Source { file, bytes: meta.len(), rel })
}

/// `<inbox>/<name>-<n>` with the first free number, made now.
fn new_folder(inbox: &Path, name: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for n in 1u32.. {
        let dir = inbox.join(format!("{name}-{n}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("a folder has fewer entries than there are numbers")
}

fn place(src: &Source, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dst = dir.join(&src.rel);
    let parent = dst.parent().unwrap_or(dir);
    std::fs::create_dir_all(parent)?;
    if !clone(&src.file, parent, &dst)? {
        let mut out = File::options().write(true).create_new(true).open(&dst)?;
        std::io::copy(&mut &src.file, &mut out)?;
    }
    // The receiver's own: it may change and delete it, whatever the original allowed. A program stays one.
    let mode = src.file.metadata()?.permissions().mode();
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600 | (mode & 0o100)))
}

/// `dst` (in `parent`) becomes a copy of the open file that shares its blocks. False: this disk cannot do that.
#[cfg(target_os = "macos")]
fn clone(file: &File, parent: &Path, dst: &Path) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let folder = File::open(parent)?;
    let name = std::ffi::CString::new(dst.file_name().unwrap_or_default().as_bytes())?;
    // SAFETY: both descriptors are open and `name` is a NUL-terminated string.
    if unsafe { libc::fclonefileat(file.as_raw_fd(), folder.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) { Ok(false) } else { Err(e) }
}

#[cfg(not(target_os = "macos"))]
fn clone(_: &File, _: &Path, _: &Path) -> std::io::Result<bool> { Ok(false) }

/// The copy at `path` as an attachment of the project.
fn attach(core: &Core, category: CategoryId, path: &Path) -> Result<Attachment, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    crate::media::store_bytes(core, category, &name, data).map(|(a, _)| a)
}
