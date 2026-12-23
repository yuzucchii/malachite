//! The `remove_background` tool (capability `media.cutout`): cut the subjects of an image of the agent's working copy
//! out onto transparency with Apple Vision ([`crate::perceive::cutout`]), run by the daemon in its narrow sandbox,
//! never in the agent's (which refuses `osascript`).
//!
//! 1. Read-only agents are refused (it writes a file).
//! 2. The input must resolve (links followed first) to a regular file inside the working copy: not `.git`, not the
//!    skill shelves, not a credential location. It is opened with `O_NOFOLLOW` and the descriptor checked again.
//! 3. The bytes are cut from memory: `cutout::cut` copies them into its own scratch folder, so the script never
//!    opens the working copy and the file cannot change between the checks and the cut.
//! 4. Each PNG is written into the working copy under the write rule of any other write (`check_write_resolved`),
//!    never through a link; it may replace an existing file (the VCS keeps the old one), and the report says so.
//!    `each` writes `<stem>-<n>.png` per subject; every place is checked before the first is written, and files of
//!    an earlier `each` this run did not write are named in the report.
//! 5. The PNGs are stored as attachments (at most [`MAX_ITEMS_PER_REPLY`]) for the chat and the model to see.
//!
//! [`cut_saved`] is the same cut for a file an image child just saved into its parent's working copy
//! (`ask_child` / `spawn_agent` with `remove_background`): the original stays as `<stem>-raw.<ext>`, the cut is
//! `<stem>.png`; a cut that kept almost all or almost nothing comes back as a note for the parent's report.

use crate::attachments;
use crate::core::Core;
use crate::media::{read_regular, refuse_location, work_root};
use crate::perceive::cutout::{self, CutOptions, CutPiece, Cutout};
use crate::perceive::Runner;
use mlc_agent::fs::real_path;
use mlc_agent::AgentCtx;
use mlc_protocol::attachment::{self as att, Attachment, AttachmentSource};
use mlc_protocol::media::{CutFile, Region, SubjectPick, HARD_MAX_BYTES, MAX_ITEMS_PER_REPLY};
use mlc_protocol::subzero::ProcOwner;
use mlc_protocol::tuning::SavedFile;
use mlc_protocol::{AgentInfo, PermissionMode, PolicyDecision, RemoveBackgroundInput, RemoveBackgroundReport};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Above this part of the pixels kept, the whole picture may have been taken for one subject.
const KEPT_HIGH: f32 = 0.9;
/// Below this part, almost nothing was kept.
const KEPT_LOW: f32 = 0.005;

fn runner(core: &Core, owner: ProcOwner) -> Runner { Runner::for_daemon(&core.cfg).owner(owner) }

/// `remove_background` for an agent. Errors are sentences for the agent ("not available on this Mac" when it is not).
pub(crate) async fn remove_background(core: &Arc<Core>, ctx: &AgentCtx, req: RemoveBackgroundInput) -> anyhow::Result<RemoveBackgroundReport> {
    let run = runner(core, ProcOwner::Agent(ctx.agent));
    remove_background_with(core, ctx, req, &run).await
}

/// [`remove_background`] with a given runner (tests).
pub(crate) async fn remove_background_with(core: &Arc<Core>, ctx: &AgentCtx, req: RemoveBackgroundInput, run: &Runner) -> anyhow::Result<RemoveBackgroundReport> {
    if ctx.mode == PermissionMode::ReadOnly {
        anyhow::bail!("you are in read-only mode: remove_background writes a new file");
    }
    let pick = req.validate().map_err(anyhow::Error::msg)?;
    for path in [&req.input, &req.output] {
        crate::builds::reach(core, ctx, &ctx.workdir.join(path.trim())).await?;
    }
    let (c, x, input, output) = (core.clone(), ctx.clone(), req.input.trim().to_string(), req.output.trim().to_string());
    let (bytes, out_rel) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, String), String> {
        let wreal = work_root(&x)?;
        let (_, real) = locate(&c, &x, &wreal, &input, "input")?;
        let bytes = read_regular(&c, &wreal, &real, &input, cutout::MAX_CUTOUT_BYTES)?;
        // The output's place is checked before the cut, so a refusal costs no Vision run.
        let (cand, _) = locate(&c, &x, &wreal, &output, "output")?;
        writable(&c, &x, &cand, &output)?;
        let rel = cand.strip_prefix(real_path(&x.workdir)).map(|p| p.to_string_lossy().into_owned()).unwrap_or(output);
        Ok((bytes, rel))
    })
    .await
    .map_err(|e| anyhow::anyhow!("remove_background failed: {e}"))?
    .map_err(anyhow::Error::msg)?;
    let opts = CutOptions { pick: pick.clone(), crop: req.crop.unwrap_or(false), region: req.region, ..Default::default() };
    let cut = cutout::cut(run, &bytes, &req.input, &opts).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(bytes);
    let (c, x) = (core.clone(), ctx.clone());
    let region = req.region;
    let report = tokio::task::spawn_blocking(move || store(&c, &x, &out_rel, &pick, region, cut))
        .await
        .map_err(|e| anyhow::anyhow!("remove_background failed: {e}"))?
        .map_err(anyhow::Error::msg)?;
    core.touch_agent_index(ctx.agent);
    Ok(report)
}

/// `path` of the working copy as given (joined) and symlink-resolved, refused when it leaves the working copy or is
/// protected.
fn locate(core: &Core, ctx: &AgentCtx, wreal: &Path, path: &str, what: &str) -> Result<(PathBuf, PathBuf), String> {
    if path.is_empty() || path.contains('\0') {
        return Err(format!("`{what}` must be a file of your working copy"));
    }
    let cand = if Path::new(path).is_absolute() { PathBuf::from(path) } else { ctx.workdir.join(path) };
    if what == "output" && std::fs::symlink_metadata(&cand).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{path} is a symbolic link; give a plain file name"));
    }
    let real = real_path(&cand);
    if let Some(why) = refuse_location(core, wreal, &real).or_else(|| core.is_secret(&cand).then_some("a credential location")) {
        return Err(format!("{path} is {why}; remove_background works only on files of your own working copy"));
    }
    // Judged by its real place, written through the working copy's real path (no link on the way).
    let joined = real_path(&ctx.workdir).join(real.strip_prefix(wreal).unwrap_or(&real));
    Ok((joined, real))
}

/// May the output be (re)written at `path` (real, inside the working copy)? Not a link, not a folder, and allowed by
/// the write rule.
fn writable(core: &Core, ctx: &AgentCtx, path: &Path, shown: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => return Err(format!("{shown} is a symbolic link; give a plain file name")),
        Ok(m) if !m.file_type().is_file() => return Err(format!("{shown} exists and is not a file")),
        _ => {}
    }
    match crate::env::check_write_resolved(core, ctx, path) {
        PolicyDecision::Allow => Ok(()),
        PolicyDecision::Ask { reason, .. } | PolicyDecision::Deny { reason } => Err(format!("not allowed to write {shown}: {reason}")),
    }
}

/// Write `data` at `path` (inside `wreal`): folders made as needed (never through a link that leaves the working
/// copy), a temporary file next to it renamed over the old one, so a link swapped in is replaced, never followed.
fn put(wreal: &Path, path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path.parent().ok_or("no folder for the output")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("can't make the folder: {e}"))?;
    let preal = real_path(parent);
    if !preal.starts_with(wreal) || preal.components().any(|c| c.as_os_str() == ".git") {
        return Err("the output's folder leads out of your working copy".into());
    }
    let name = path.file_name().ok_or("no file name")?.to_string_lossy().into_owned();
    let tmp = preal.join(format!(".{name}.cut-{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .map_err(|e| format!("can't write {name}: {e}"))?;
    if let Err(e) = f.write_all(data).and_then(|_| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("can't write {name}: {e}"));
    }
    std::fs::rename(&tmp, preal.join(&name)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("can't write {name}: {e}")
    })
}

/// `out` for one piece: the output itself, or `<stem>-<n>.png` for `each`.
fn piece_path(out: &str, pick: &SubjectPick, piece: &CutPiece) -> String {
    if matches!(pick, SubjectPick::Each) {
        let stem = &out[..out.len() - 4];
        format!("{stem}-{}.png", piece.subject)
    } else {
        out.to_string()
    }
}

/// The box of what a piece holds: its subject, or every kept subject together.
fn held(cut: &Cutout, piece: &CutPiece) -> Region {
    let kept: Vec<_> = cut.subjects.iter().filter(|s| if piece.subject == 0 { cut.kept_subjects.contains(&s.n) } else { s.n == piece.subject }).collect();
    let Some(first) = kept.first() else { return Region { x: piece.x, y: piece.y, w: piece.w, h: piece.h } };
    let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.x + first.w, first.y + first.h);
    for s in &kept[1..] {
        x0 = x0.min(s.x);
        y0 = y0.min(s.y);
        x1 = x1.max(s.x + s.w);
        y1 = y1.max(s.y + s.h);
    }
    Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
}

/// What a piece's place held before the cut wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Before {
    Nothing,
    AFile,
}

/// Every piece's place, checked before anything is written: one refusal and nothing is written at all.
fn places(core: &Core, ctx: &AgentCtx, wreal: &Path, out_rel: &str, pick: &SubjectPick, pieces: &[CutPiece]) -> Result<Vec<(String, PathBuf, Before)>, String> {
    pieces
        .iter()
        .map(|piece| {
            let rel = piece_path(out_rel, pick, piece);
            let (cand, _) = locate(core, ctx, wreal, &rel, "output")?;
            writable(core, ctx, &cand, &rel)?;
            let before = if std::fs::symlink_metadata(&cand).is_ok() { Before::AFile } else { Before::Nothing };
            Ok((rel, cand, before))
        })
        .collect()
}

/// `<stem>-<n>.png` files next to an `each` output that this run did not write (left from an earlier cut), sorted.
fn stale_pieces(out_rel: &str, out_path: &Path, written: &[String]) -> Vec<String> {
    let (Some(dir), Some(name)) = (out_path.parent(), Path::new(out_rel).file_name()) else { return Vec::new() };
    let name = name.to_string_lossy();
    let Some(stem) = name.get(..name.len().saturating_sub(4)).filter(|s| !s.is_empty()) else { return Vec::new() };
    let folder = out_rel.rsplit_once('/').map(|(f, _)| format!("{f}/")).unwrap_or_default();
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(u64, String)> = entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let rest = file.strip_prefix(stem)?.strip_prefix('-')?;
            let num = rest.strip_suffix(".png").or_else(|| rest.strip_suffix(".PNG"))?;
            let n: u64 = num.parse().ok().filter(|_| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))?;
            let rel = format!("{folder}{file}");
            (!written.contains(&rel)).then_some((n, rel))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, r)| r).collect()
}

/// Write the pieces, store them as attachments and say what was done. Blocking. Each piece's bytes are dropped once
/// written and stored, so a large `each` never holds two copies of all of them.
fn store(core: &Core, ctx: &AgentCtx, out_rel: &str, pick: &SubjectPick, region: Option<Region>, cut: Cutout) -> Result<RemoveBackgroundReport, String> {
    let wreal = work_root(ctx)?;
    let mut files = Vec::new();
    let mut attachments_out: Vec<Attachment> = Vec::new();
    let mut warnings = Vec::new();
    let max = attachments::max_bytes(core).min(HARD_MAX_BYTES);
    let kept = cut.kept(region);
    let places = places(core, ctx, &wreal, out_rel, pick, &cut.pieces)?;
    let holds: Vec<Region> = cut.pieces.iter().map(|p| held(&cut, p)).collect();
    let Cutout { subjects, pieces, .. } = cut;
    let mut replaced = Vec::new();
    for ((piece, (rel, cand, before)), h) in pieces.into_iter().zip(places).zip(holds) {
        if let Err(e) = put(&wreal, &cand, &piece.png) {
            if files.is_empty() {
                return Err(e);
            }
            let done: Vec<&str> = files.iter().map(|f: &CutFile| f.path.as_str()).collect();
            warnings.push(format!("{rel} could not be written ({e}); stopped there. Already written: {}.", done.join(", ")));
            break;
        }
        if before == Before::AFile {
            replaced.push(rel.clone());
        }
        files.push(CutFile { path: rel.clone(), subject: piece.subject, x: h.x, y: h.y, w: h.w, h: h.h, offset_x: piece.x, offset_y: piece.y });
        if attachments_out.len() < MAX_ITEMS_PER_REPLY {
            let name = att::clean_name(&rel, "cutout.png");
            match attachments::add_as(&attachments::dir(core), AttachmentSource::Bytes { name, data: piece.png }, max, Some("image/png")) {
                Ok(a) => {
                    attachments::remember(&attachments::dir(core), ctx.category, &a.id);
                    attachments_out.push(a);
                }
                Err(e) => warnings.push(format!("{rel} was written but cannot be shown in the chat: {}", e.message)),
            }
        }
    }
    match replaced.len() {
        0 => {}
        1 => warnings.push(format!("{} replaced an existing file (the old one is in your history).", replaced[0])),
        _ => warnings.push(format!("{} replaced existing files (the old ones are in your history).", replaced.join(", "))),
    }
    if matches!(pick, SubjectPick::Each)
        && let Ok((out_path, _)) = locate(core, ctx, &wreal, out_rel, "output")
    {
        let written: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let stale = stale_pieces(out_rel, &out_path, &written);
        if !stale.is_empty() {
            warnings.push(format!("left from an earlier cut, not written now: {}. Delete them if they are out of date.", stale.join(", ")));
        }
    }
    if files.len() > MAX_ITEMS_PER_REPLY {
        warnings.push(format!("{} files were written; only the first {MAX_ITEMS_PER_REPLY} are shown in the chat.", files.len()));
    }
    if let Some(w) = kept_warning(kept) {
        warnings.push(w.into());
    }
    Ok(RemoveBackgroundReport { files, subjects, kept, warnings, attachments: attachments_out })
}

/// A warning when a cut kept almost the whole picture or almost nothing.
fn kept_warning(kept: f32) -> Option<&'static str> {
    if kept > KEPT_HIGH {
        Some("almost the whole picture was kept: it may have been taken as one subject. Give a region around the figure.")
    } else if kept < KEPT_LOW {
        Some("very little was kept; look at the result, and try a region or other subjects if parts are missing.")
    } else {
        None
    }
}

/// The background of a file an image child just saved into `parent`'s working copy, removed: the original is kept as
/// `<stem>-raw.<ext>` (a free name), the cut written as `<stem>.png` (never over another file: `<stem>-2.png` ...), and
/// `file` updated (path, mime, size, pixels, transparency, `raw_path`). On an error nothing has changed. A note comes
/// back when the cut kept almost the whole picture or almost nothing, so the parent knows to look.
pub(crate) async fn cut_saved(core: &Arc<Core>, parent: &AgentInfo, file: &mut SavedFile) -> Result<Option<String>, String> {
    cut_saved_with(core, parent, file, &runner(core, ProcOwner::Agent(parent.id))).await
}

pub(crate) async fn cut_saved_with(core: &Arc<Core>, parent: &AgentInfo, file: &mut SavedFile, run: &Runner) -> Result<Option<String>, String> {
    if parent.spec.permission_mode == PermissionMode::ReadOnly {
        return Err("you are read-only".into());
    }
    let ctx = AgentCtx::from_info(parent);
    let (c, x, rel) = (core.clone(), ctx.clone(), file.path.clone());
    let (wreal, real, bytes) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let wreal = work_root(&x)?;
        let (_, real) = locate(&c, &x, &wreal, &rel, "file")?;
        let bytes = read_regular(&c, &wreal, &real, &rel, cutout::MAX_CUTOUT_BYTES)?;
        Ok((wreal, real, bytes))
    })
    .await
    .map_err(|e| e.to_string())??;
    let cut = cutout::cut(run, &bytes, &file.path, &CutOptions::default()).await.map_err(|e| e.to_string())?;
    let kept = cut.kept(None);
    let png = cut.pieces.into_iter().next().ok_or("Vision wrote no cut PNG")?.png;
    let rel = file.path.clone();
    let (raw_rel, cut_rel) = tokio::task::spawn_blocking(move || -> Result<(String, String), String> {
        let dir = real.parent().ok_or("no folder")?.to_path_buf();
        let name = real.file_name().ok_or("no file name")?.to_string_lossy().into_owned();
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        let raw = free_name(&dir, &format!("{stem}-raw"), &ext);
        // A rename keeps the bytes as they are; the original name is then free for the cut when it was a PNG.
        std::fs::rename(&real, dir.join(&raw)).map_err(|e| format!("can't keep the original: {e}"))?;
        let cut = free_name(&dir, &stem, ".png");
        if let Err(e) = put(&wreal, &dir.join(&cut), &png) {
            let _ = std::fs::rename(dir.join(&raw), &real);
            return Err(e);
        }
        let folder = rel.rsplit_once('/').map(|(f, _)| format!("{f}/")).unwrap_or_default();
        Ok((format!("{folder}{raw}"), format!("{folder}{cut}")))
    })
    .await
    .map_err(|e| e.to_string())??;
    let data = std::fs::read(ctx.workdir.join(&cut_rel)).map_err(|e| e.to_string())?;
    let (width, height, alpha) = crate::media::image_facts(&data).unwrap_or((file.width, file.height, Some(true)));
    let note = saved_note(kept, &cut_rel, &raw_rel);
    *file = SavedFile { path: cut_rel, mime: "image/png".into(), size: data.len() as u64, width, height, alpha, raw_path: Some(raw_rel) };
    core.touch_agent_index(parent.id);
    Ok(note)
}

/// The parent's note on a cut of a saved file that kept almost all or almost nothing.
fn saved_note(kept: f32, cut_rel: &str, raw_rel: &str) -> Option<String> {
    let what = if kept > KEPT_HIGH {
        "kept almost the whole picture, so the background is probably still there"
    } else if kept < KEPT_LOW {
        "kept almost nothing"
    } else {
        return None;
    };
    Some(format!("{cut_rel}: the background cut {what}; look at it before using it. The original is {raw_rel}."))
}

/// `<stem><ext>` in `dir`, or `<stem>-2<ext>`, `-3` ... when taken (by anything, links included).
fn free_name(dir: &Path, stem: &str, ext: &str) -> String {
    (1..=500u32)
        .map(|n| if n == 1 { format!("{stem}{ext}") } else { format!("{stem}-{n}{ext}") })
        .find(|c| std::fs::symlink_metadata(dir.join(c)).is_err())
        .unwrap_or_else(|| format!("{stem}-{}{ext}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::media::Subject;

    fn piece(subject: u32) -> CutPiece { CutPiece { subject, x: 10, y: 20, w: 30, h: 40, kept: 0.1, png: Vec::new() } }

    #[test]
    fn each_names_its_files_after_the_subject() {
        assert_eq!(piece_path("art/fox.png", &SubjectPick::Each, &piece(2)), "art/fox-2.png");
        assert_eq!(piece_path("art/fox.PNG", &SubjectPick::Each, &piece(1)), "art/fox-1.png");
        assert_eq!(piece_path("art/fox.png", &SubjectPick::All, &piece(0)), "art/fox.png");
    }

    #[test]
    fn a_piece_holds_its_subject_or_all_kept_ones() {
        let s = |n, x, y, w, h| Subject { n, x, y, w, h, share: 0.5 };
        let cut = Cutout { width: 100, height: 100, subjects: vec![s(1, 0, 0, 10, 10), s(2, 50, 60, 20, 30), s(3, 5, 5, 1, 1)], kept_subjects: vec![1, 2], pieces: vec![] };
        assert_eq!(held(&cut, &piece(0)), Region { x: 0, y: 0, w: 70, h: 90 });
        assert_eq!(held(&cut, &piece(2)), Region { x: 50, y: 60, w: 20, h: 30 });
        let none = Cutout { subjects: vec![], ..cut };
        assert_eq!(held(&none, &piece(0)), Region { x: 10, y: 20, w: 30, h: 40 });
    }

    #[test]
    fn kept_shares_far_from_the_middle_warn() {
        assert!(kept_warning(0.95).unwrap().starts_with("almost the whole picture"));
        assert!(kept_warning(0.001).unwrap().starts_with("very little was kept"));
        assert_eq!(kept_warning(0.3), None);
        assert_eq!(saved_note(0.97, "art/a.png", "art/a-raw.png").unwrap(), "art/a.png: the background cut kept almost the whole picture, so the background is probably still there; look at it before using it. The original is art/a-raw.png.");
        assert!(saved_note(0.0, "a.png", "a-raw.png").unwrap().contains("kept almost nothing"));
        assert_eq!(saved_note(0.4, "a.png", "a-raw.png"), None);
    }

    #[test]
    fn stale_pieces_are_the_numbered_files_this_run_did_not_write() {
        let d = tempfile::tempdir().unwrap();
        for f in ["fox.png", "fox-1.png", "fox-2.png", "fox-3.png", "fox-12.png", "fox-raw.png", "fox-2b.png", "foxy-4.png", "fox-.png"] {
            std::fs::write(d.path().join(f), b"x").unwrap();
        }
        let written = vec!["art/fox-1.png".to_string(), "art/fox-2.png".to_string()];
        assert_eq!(stale_pieces("art/fox.png", &d.path().join("fox.png"), &written), vec!["art/fox-3.png", "art/fox-12.png"]);
        assert_eq!(stale_pieces("fox.png", &d.path().join("fox.png"), &[]), vec!["fox-1.png", "fox-2.png", "fox-3.png", "fox-12.png"]);
    }

    #[test]
    fn free_names_never_take_an_existing_file_or_link() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(free_name(d.path(), "a-raw", ".png"), "a-raw.png");
        std::fs::write(d.path().join("a-raw.png"), b"x").unwrap();
        std::os::unix::fs::symlink("/nowhere", d.path().join("a-raw-2.png")).unwrap();
        assert_eq!(free_name(d.path(), "a-raw", ".png"), "a-raw-3.png");
    }

    #[test]
    fn put_replaces_a_link_instead_of_following_it() {
        let d = tempfile::tempdir().unwrap();
        let w = real_path(d.path());
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("t.png"), b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path().join("t.png"), w.join("o.png")).unwrap();
        put(&w, &w.join("o.png"), b"new").unwrap();
        assert_eq!(std::fs::read(outside.path().join("t.png")).unwrap(), b"keep");
        assert_eq!(std::fs::read(w.join("o.png")).unwrap(), b"new");
        std::os::unix::fs::symlink(outside.path(), w.join("away")).unwrap();
        assert!(put(&w, &w.join("away/x.png"), b"no").is_err());
        assert!(!outside.path().join("x.png").exists());
    }
}
