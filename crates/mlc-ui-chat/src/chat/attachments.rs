//! Attachment rows of the timeline and saving attachments (docs/specs/agentic-ui.md
//! Part 5, docs/specs/skills.md section 15.4). What to draw is decided by
//! [`crate::attachment`] (class by mime and name, previews of text); this file
//! fetches what that needs and draws it.
//!
//! * The stored file's path is asked from mlcd (`ReadAttachment`) only for
//!   classes that render content (images, text, markdown, CSV, JSON), for
//!   audio, video, PDF and zip cards when a media backend is installed
//!   ([`super::media::install_media_backend`]; posters, durations), or when
//!   the person saves, opens or reveals one. HTML and unknown files are never
//!   read to render.
//! * Images are decoded here, in the background, from the stored file's bytes
//!   ([`decode_image`]), shrunk to a thumbnail ([`super::media::shrink_image`])
//!   and drawn from the decoded image. The full image is decoded only for the
//!   lightbox (`chat/lightbox.rs`). The stored file's path is never handed to
//!   GPUI's image loader: for bytes it can't decode it falls back to SVG and
//!   reads the files the SVG references (any path), and it keeps every image
//!   decoded for the life of the app. An SVG is drawn from its own bytes
//!   only. Thumbnails belong to the widget; the least recently drawn go when
//!   [`super::media::THUMB_BUDGET`] is passed, and all when the widget shows
//!   another room or goes away.
//! * Text: sanitized, highlighted, collapsed past [`COLLAPSE_LINES`] lines (or
//!   [`crate::attachment::COLLAPSE_BYTES`]) with "Show all". Markdown is
//!   rendered, CSV is a table, JSON is re-indented. Audio has a player bar,
//!   video and the rest are cards. Every kind can be saved ("Save…" asks
//!   where); Open and Reveal go through a named copy (the store has no
//!   extensions) and are never offered for anything the system would run.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, ClipboardItem, Context, ElementId, ImageDecodeLimits, ImageDecoder, ImageSource, ObjectFit, RenderImage, SvgRenderer,
    WeakEntity, Window, div, img, prelude::*, px,
};
use mlc_protocol::attachment::{Attachment, AttachmentId, AttachmentKind, human_size};
use mlc_protocol::media::MediaClass;
use mlc_protocol::*;
use mlc_ui_kit::{AudioBar, Badge, Button, ButtonSize, Checkerboard, CodeBlock, Label, LabelColor, MediaCard, Spinner, icons};
use mlc_ui_state::agentic::error_text;
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;
use super::lightbox::Lightbox;
use super::media::{self, MediaMeta, MetaState, RichBody};
use crate::attachment::{self as view, COLLAPSE_LINES, FileType, TextPreview};
use crate::gallery::{Alpha, alpha_of};
use crate::model::{PartRow, RowKind};
use crate::parts::{content_row, part_id, with_copy};

/// Debug selectors (`VisualTestContext::debug_bounds`; no-ops in release builds).
pub const IMAGE_SELECTOR: &str = "attachment-image";
/// The checkerboard behind a preview whose image has transparent pixels.
pub const IMAGE_CHECKER_SELECTOR: &str = "attachment-checker";
/// The alpha badge on a preview's caption line: `"{IMAGE_ALPHA_SELECTOR}-transparent"` or `-opaque`.
pub const IMAGE_ALPHA_SELECTOR: &str = "attachment-alpha";
/// A row of two or more images of one message, laid out as a wrapped grid; its cells are `"{IMAGE_GRID_SELECTOR}-{n}"`.
pub const IMAGE_GRID_SELECTOR: &str = "attachment-grid";
pub const TEXT_SELECTOR: &str = "attachment-text";
pub const TEXT_TOGGLE_SELECTOR: &str = "attachment-text-toggle";
/// Rendered markdown, a CSV table or pretty JSON.
pub const RICH_SELECTOR: &str = "attachment-rich";
pub const AUDIO_SELECTOR: &str = "attachment-audio";
pub const VIDEO_SELECTOR: &str = "attachment-video";

/// Debug selector of the download link of a download-only kind.
pub fn download_selector(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Pdf => "attachment-download-pdf",
        AttachmentKind::Html => "attachment-download-html",
        AttachmentKind::Binary => "attachment-download-binary",
        AttachmentKind::Image => "attachment-download-image",
        AttachmentKind::Text => "attachment-download-text",
    }
}

/// Preview box of an image (logical px).
const IMAGE_BOX: (f32, f32) = (360., 240.);
/// Picture area of one cell of an image grid (logical px).
pub const GRID_TILE: f32 = 168.;
/// Space between the cells of an image grid.
const GRID_GAP: f32 = 8.;
/// Height of an expanded markdown preview before it scrolls; collapsed it is clipped to the first part.
const MARKDOWN_COLLAPSED_H: f32 = 320.;
const MARKDOWN_EXPANDED_H: f32 = 640.;
/// The decoded-size limit of a poster.
const POSTER_LIMITS: ImageDecodeLimits = ImageDecodeLimits { max_image_bytes: 32 << 20, max_frame_bytes: 32 << 20 };

/// A thumbnail drawn this recently is never dropped for the budget.
const EVICT_GRACE: Duration = Duration::from_secs(5);

/// "Copy" of an image reads at most this much.
const MAX_COPY_IMAGE_BYTES: u64 = 32 << 20;

/// Stored images larger than this are not decoded for a preview.
pub const MAX_IMAGE_FILE_BYTES: u64 = 64 << 20;
/// Decoding limits of a preview: decoded (BGRA) bytes of a still image and of
/// each frame of an animation.
const IMAGE_LIMITS: ImageDecodeLimits = ImageDecodeLimits { max_image_bytes: 128 << 20, max_frame_bytes: 32 << 20 };

/// What is known about an attachment's stored file.
#[derive(Clone, Debug, PartialEq)]
pub enum FileState {
    Loading,
    Ready {
        path: PathBuf,
        /// The decoded thumbnail (images only); owned by the widget, released with it.
        image: Option<Arc<RenderImage>>,
        /// The rendered part of a text attachment.
        preview: Option<Arc<TextPreview>>,
        /// Markdown, a CSV table or pretty JSON, for the text files that have one.
        rich: Option<RichBody>,
        /// The image's pixel size before it was shrunk to a thumbnail.
        dims: Option<(u32, u32)>,
    },
    Failed(String),
}

/// A "Save…" in progress or done.
#[derive(Clone, Debug, PartialEq)]
pub enum SaveState {
    /// Asking mlcd for the file, the person for a place, then copying.
    Saving,
    Saved(PathBuf),
    Failed(String),
}

/// How an attachment row is drawn right now (what the tests check).
#[derive(Clone, Debug, PartialEq)]
pub enum AttachmentRender {
    /// The file is being fetched.
    Loading,
    /// It could not be fetched; the row offers the download instead.
    Failed(String),
    /// Inline thumbnail of the decoded image; a click opens the lightbox.
    /// `expanded` is always false (kept for callers of the old inline expansion).
    Image { image: Arc<RenderImage>, size: (f32, f32), expanded: bool },
    /// Highlighted text; `collapsed` while only the first lines show.
    Text { preview: Arc<TextPreview>, collapsed: bool },
    /// Rendered markdown, a CSV table or pretty JSON (`class` says which); `collapsed` while it is cut short.
    Rich { class: MediaClass, body: RichBody, preview: Arc<TextPreview>, collapsed: bool },
    /// A player bar.
    Audio { playing: bool },
    /// A poster card with Open.
    Video,
    /// A download link with a file-type icon (PDF, HTML, everything else).
    Download { kind: AttachmentKind, file_type: FileType },
}

impl AttachmentRender {
    /// Lines of text shown (text attachments only).
    pub fn shown_lines(&self) -> Option<usize> {
        match self {
            AttachmentRender::Text { preview, collapsed } => Some(preview.shown(*collapsed).0.lines().count()),
            _ => None,
        }
    }
}

/// A line under a row about the last Open / Reveal / Copy.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionNote {
    pub text: String,
    pub problem: bool,
}

/// The audio being played by this widget.
#[derive(Clone, Debug)]
pub(super) struct Playing {
    pub id: AttachmentId,
    pub token: u64,
    pub started: Instant,
    pub offset: f64,
}

/// Per-widget attachment state.
#[derive(Default)]
pub(super) struct AttachmentUi {
    pub(super) files: HashMap<AttachmentId, FileState>,
    saves: HashMap<AttachmentId, SaveState>,
    /// Durations, posters and entry counts of media cards.
    meta: HashMap<AttachmentId, MetaState>,
    /// The last Open / Reveal / Copy of each file.
    notes: HashMap<AttachmentId, ActionNote>,
    /// Bytes of the decoded thumbnails in `files`.
    thumb_bytes: usize,
    /// When each file was last drawn (a counter and the time), for dropping the least recently drawn thumbnails.
    seen: HashMap<AttachmentId, (u64, Instant)>,
    tick: u64,
    pub(super) play: Option<Playing>,
    play_token: u64,
    /// Thumbnail byte budget (0 = [`media::THUMB_BUDGET`]); tests lower it.
    budget: usize,
    /// Thumbnails drawn within this long are never dropped (what is on screen stays; otherwise a room with more
    /// visible images than the budget would reload them forever). `None` = [`EVICT_GRACE`].
    grace: Option<Duration>,
    pub(super) lightbox: Option<Lightbox>,
    /// Whether each decoded image has transparent pixels (scanned once, from the thumbnail).
    alpha: HashMap<AttachmentId, Alpha>,
}

impl AttachmentUi {
    /// Forget every file, and release the decoded images (also from the
    /// windows' sprite atlases). Stops the audio this widget plays and
    /// closes the lightbox.
    pub(super) fn clear(&mut self, cx: &mut App) {
        let was_playing = self.play.is_some();
        let mut old = std::mem::take(self);
        if was_playing && let Some(b) = media::media_backend(cx) {
            b.stop();
        }
        if let Some(lb) = old.lightbox.take() {
            lb.release(cx);
        }
        for state in old.files.into_values() {
            if let FileState::Ready { image: Some(image), .. } = state {
                cx.drop_image(image, None);
            }
        }
        for state in old.meta.into_values() {
            if let MetaState::Ready(m) = state && let Some(p) = m.poster.clone() {
                cx.drop_image(p, None);
            }
        }
    }

    /// Drop the thumbnails drawn least recently until the rest fit the budget. `keep` is never dropped.
    fn evict(&mut self, keep: &AttachmentId, cx: &mut App) {
        let budget = if self.budget > 0 { self.budget } else { media::THUMB_BUDGET };
        if self.thumb_bytes <= budget {
            return;
        }
        let grace = self.grace.unwrap_or(EVICT_GRACE);
        let now = Instant::now();
        let mut ids: Vec<(u64, AttachmentId)> = self
            .files
            .iter()
            .filter(|(id, st)| *id != keep && matches!(st, FileState::Ready { image: Some(_), .. }))
            .filter(|(id, _)| self.seen.get(*id).is_none_or(|(_, at)| now.duration_since(*at) >= grace))
            .map(|(id, _)| (self.seen.get(id).map_or(0, |(n, _)| *n), id.clone()))
            .collect();
        ids.sort();
        for (_, id) in ids {
            if self.thumb_bytes <= budget {
                break;
            }
            if let Some(FileState::Ready { image: Some(image), .. }) = self.files.remove(&id) {
                self.thumb_bytes = self.thumb_bytes.saturating_sub(media::image_bytes(&image));
                cx.drop_image(image, None);
            }
        }
    }
}

/// Decode the image stored at `path` for a preview. Raster formats go through
/// GPUI's decoder (with [`IMAGE_LIMITS`]); anything it doesn't recognize is
/// tried as an SVG drawn from these bytes alone ([`SvgRenderer::parse_svg`]
/// semantics: images it references by path or URL are left out, nothing else
/// is read).
pub fn decode_image(path: &std::path::Path, decoder: &dyn ImageDecoder, svg: &SvgRenderer) -> Result<Arc<RenderImage>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("can't read the file: {e}"))?;
    let size = file.metadata().map_err(|e| format!("can't read the file: {e}"))?.len();
    if size > MAX_IMAGE_FILE_BYTES {
        return Err(format!("{} is too large to preview; save it to open it", human_size(size)));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("can't read the file: {e}"))?;
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err("too large to preview; save it to open it".into());
    }
    decode_image_bytes(&bytes, decoder, svg)
}

/// [`decode_image`] for bytes already in memory (a pasted image): the same
/// size bound and decoding limits, and an SVG is drawn from these bytes alone.
pub fn decode_image_bytes(bytes: &[u8], decoder: &dyn ImageDecoder, svg: &SvgRenderer) -> Result<Arc<RenderImage>, String> {
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err(format!("{} is too large to preview; save it to open it", human_size(bytes.len() as u64)));
    }
    match decoder.decode(bytes, None, IMAGE_LIMITS) {
        Ok(Some(image)) if image.frame_count() > 0 => Ok(Arc::new(image)),
        Ok(_) => svg.render_single_frame(bytes, 1.0).map_err(|_| "can't show this image; save it to open it".to_string()),
        Err(e) => Err(format!("can't show this image ({e}); save it to open it")),
    }
}

fn downloads_dir() -> PathBuf {
    dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(std::env::temp_dir)
}

impl ChatWidget {
    /// The attachment of a message part in the room shown.
    fn attachment_at(&self, msg: MessageId, part: usize, cx: &App) -> Option<Attachment> {
        let room = self.room?;
        let s = self.store.read(cx);
        match s.messages(room).iter().rev().find(|m| m.id == msg)?.parts.get(part)? {
            Part::Attachment { attachment } => Some(attachment.clone()),
            _ => None,
        }
    }

    /// How the attachment in part `part` of message `msg` is drawn now.
    pub fn attachment_render(&self, msg: MessageId, part: usize, cx: &App) -> Option<AttachmentRender> {
        let a = self.attachment_at(msg, part, cx)?;
        Some(self.render_state(&a, self.open_parts.contains(&(msg, part))))
    }

    /// What is known about an attachment's stored file (`None` = never fetched).
    pub fn attachment_file(&self, id: &AttachmentId) -> Option<&FileState> { self.attachments.files.get(id) }

    /// The state of saving an attachment.
    pub fn attachment_save(&self, id: &AttachmentId) -> Option<&SaveState> { self.attachments.saves.get(id) }

    /// What probing a media card found (`None` = not asked).
    pub fn attachment_meta(&self, id: &AttachmentId) -> Option<&MetaState> { self.attachments.meta.get(id) }

    /// Whether an image attachment has transparent pixels (`None` until it is decoded; scanned on the thumbnail).
    pub fn attachment_alpha(&self, id: &AttachmentId) -> Option<Alpha> { self.attachments.alpha.get(id).copied() }

    /// The note under an attachment row (the last Open, Reveal or Copy).
    pub fn attachment_note(&self, id: &AttachmentId) -> Option<&ActionNote> { self.attachments.notes.get(id) }

    /// Lower (or with 0 restore) the byte budget of decoded thumbnails, and how long a drawn one is safe.
    pub fn set_thumbnail_budget(&mut self, bytes: usize, grace: Option<Duration>) {
        self.attachments.budget = bytes;
        self.attachments.grace = grace;
    }

    /// The audio this widget is playing.
    pub fn playing_attachment(&self) -> Option<&AttachmentId> { self.attachments.play.as_ref().map(|p| &p.id) }

    fn render_state(&self, a: &Attachment, open: bool) -> AttachmentRender {
        let class = view::media_class(a);
        let kind = view::effective_kind(a);
        match class {
            MediaClass::Audio => return AttachmentRender::Audio { playing: self.attachments.play.as_ref().is_some_and(|p| p.id == a.id) },
            MediaClass::Video => return AttachmentRender::Video,
            c if !view::reads_content(c) => return AttachmentRender::Download { kind, file_type: view::file_type(a) },
            _ => {}
        }
        match self.attachments.files.get(&a.id) {
            None | Some(FileState::Loading) => AttachmentRender::Loading,
            Some(FileState::Failed(e)) => AttachmentRender::Failed(e.clone()),
            Some(FileState::Ready { image, preview, rich, .. }) => match (class, preview, image) {
                (MediaClass::Image, _, Some(image)) => {
                    let px = image.size(0);
                    let natural = (px.width.0 > 0 && px.height.0 > 0).then_some((px.width.0 as u32, px.height.0 as u32));
                    AttachmentRender::Image { image: image.clone(), size: view::fit_image(natural, IMAGE_BOX), expanded: false }
                }
                (_, Some(p), _) => match rich {
                    Some(body) => AttachmentRender::Rich { class, body: body.clone(), preview: p.clone(), collapsed: !open },
                    None => AttachmentRender::Text { preview: p.clone(), collapsed: !open },
                },
                _ => AttachmentRender::Failed("can't read this file".into()),
            },
        }
    }

    /// Fetch what an image or text attachment needs to render (once), and probe media cards.
    fn ensure_attachment(&mut self, a: &Attachment, cx: &mut Context<Self>) {
        let class = view::media_class(a);
        self.attachments.tick += 1;
        let tick = self.attachments.tick;
        self.attachments.seen.insert(a.id.clone(), (tick, Instant::now()));
        if view::wants_meta(class, &a.name) {
            self.ensure_meta(a, class, cx);
        }
        if !view::reads_content(class) || self.attachments.files.contains_key(&a.id) {
            return;
        }
        self.attachments.files.insert(a.id.clone(), FileState::Loading);
        let id = a.id.clone();
        let language = a.language.clone();
        let name = a.name.clone();
        let is_image = class == MediaClass::Image;
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let (state, alpha) = match task.await {
                Err(e) => (FileState::Failed(error_text(&e).to_string()), None),
                Ok((path, _)) => {
                    let p = path.clone();
                    let read = cx
                        .background_spawn(async move {
                            if is_image {
                                decode_image(&p, &*decoder, &svg).map(|image| {
                                    // On the full decode, as the gallery does, so both say the same share.
                                    let alpha = image.as_bytes(0).map(alpha_of);
                                    let (thumb, dims) = media::shrink_image(image);
                                    (Some(thumb), None, None, Some(dims), alpha)
                                })
                            } else {
                                view::read_text_preview(&p, language.as_deref())
                                    .map(|t| {
                                        let rich = media::build_rich(class, &name, &t);
                                        (None, Some(Arc::new(t)), rich, None, None)
                                    })
                                    .map_err(|e| format!("can't read the file: {e}"))
                            }
                        })
                        .await;
                    match read {
                        Ok((image, preview, rich, dims, alpha)) => (FileState::Ready { path, image, preview, rich, dims }, alpha),
                        Err(e) => (FileState::Failed(e), None),
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                // Shown elsewhere by now (the files were cleared): don't keep it.
                if this.attachments.files.get(&id) != Some(&FileState::Loading) {
                    if let FileState::Ready { image: Some(image), .. } = state {
                        cx.drop_image(image, None);
                    }
                    return;
                }
                if let FileState::Ready { image: Some(image), .. } = &state {
                    this.attachments.thumb_bytes += media::image_bytes(image);
                }
                if let Some(alpha) = alpha {
                    this.attachments.alpha.insert(id.clone(), alpha);
                }
                this.attachments.files.insert(id.clone(), state);
                this.attachments.evict(&id, cx);
                this.remeasure_attachment_rows();
                cx.notify();
            });
        })
        .detach();
    }

    /// Probe an audio, video, PDF or zip card once (a duration, a poster, entry count) when a backend is installed.
    fn ensure_meta(&mut self, a: &Attachment, class: MediaClass, cx: &mut Context<Self>) {
        if self.attachments.meta.contains_key(&a.id) {
            return;
        }
        let Some(backend) = media::media_backend(cx) else { return };
        self.attachments.meta.insert(a.id.clone(), MetaState::Loading);
        let id = a.id.clone();
        let name = a.name.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let state = match task.await {
                Err(e) => MetaState::Failed(error_text(&e).to_string()),
                Ok((path, _)) => {
                    let id2 = id.clone();
                    let result = cx
                        .background_spawn(async move {
                            let named = media::named_copy(&path, &id2, &name).map_err(|e| format!("can't prepare the file: {e}"))?;
                            let mut meta = if class == MediaClass::Archive {
                                MediaMeta { path: named.clone(), probe: Default::default(), poster: None, entries: zip_entries(&path) }
                            } else {
                                let probe = backend.probe(&named, class);
                                let poster = probe.poster.as_ref().and_then(|p| decode_poster(p, &*decoder, &svg));
                                MediaMeta { path: named.clone(), probe, poster, entries: None }
                            };
                            meta.path = named;
                            Ok::<_, String>(meta)
                        })
                        .await;
                    match result {
                        Ok(meta) => MetaState::Ready(Arc::new(meta)),
                        Err(e) => MetaState::Failed(e),
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                if this.attachments.meta.get(&id) != Some(&MetaState::Loading) {
                    if let MetaState::Ready(m) = state && let Some(p) = m.poster.clone() {
                        cx.drop_image(p, None);
                    }
                    return;
                }
                this.attachments.meta.insert(id, state);
                this.remeasure_attachment_rows();
                cx.notify();
            });
        })
        .detach();
    }

    fn remeasure_attachment_rows(&mut self) {
        let ixs: Vec<usize> =
            self.rows
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r.kind, RowKind::Part { row: PartRow::Attachment | PartRow::ImageGrid { .. }, .. }))
                .map(|(i, _)| i)
                .collect();
        for i in ixs {
            self.list.remeasure_items(i..i + 1);
        }
    }

    /// Try again after "Could not open this file".
    pub fn retry_attachment(&mut self, id: &AttachmentId, cx: &mut Context<Self>) {
        if let Some(FileState::Ready { image: Some(image), .. }) = self.attachments.files.remove(id) {
            self.attachments.thumb_bytes = self.attachments.thumb_bytes.saturating_sub(media::image_bytes(&image));
            cx.drop_image(image, None);
        }
        if let Some(MetaState::Ready(m)) = self.attachments.meta.remove(id) && let Some(p) = m.poster.clone() {
            cx.drop_image(p, None);
        }
        self.attachments.meta.remove(id);
        self.attachments.notes.remove(id);
        self.remeasure_attachment_rows();
        cx.notify();
    }

    fn set_note(&mut self, id: &AttachmentId, text: impl Into<String>, problem: bool, cx: &mut Context<Self>) {
        self.attachments.notes.insert(id.clone(), ActionNote { text: text.into(), problem });
        self.remeasure_attachment_rows();
        cx.notify();
        if !problem {
            // A confirmation fades; a problem stays until the next try.
            let id = id.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let _ = this.update(cx, |this, cx| {
                    if this.attachments.notes.get(&id).is_some_and(|n| !n.problem) {
                        this.attachments.notes.remove(&id);
                        this.remeasure_attachment_rows();
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// "Save…": ask where, then copy the stored file there.
    pub fn save_attachment(&mut self, a: Attachment, cx: &mut Context<Self>) {
        if self.attachments.saves.get(&a.id) == Some(&SaveState::Saving) {
            return;
        }
        let id = a.id.clone();
        self.attachments.saves.insert(id.clone(), SaveState::Saving);
        self.remeasure_attachment_rows();
        cx.notify();
        let name = media::safe_name(&view::display_name(&a));
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        cx.spawn(async move |this, cx| {
            let result: Result<Option<PathBuf>, String> = async {
                let (src, _) = task.await.map_err(|e| error_text(&e).to_string())?;
                let dir = downloads_dir();
                let rx = cx.update(|cx| cx.prompt_for_new_path(&dir, Some(&name)));
                let dest = match rx.await {
                    Ok(Ok(Some(dest))) => dest,
                    Ok(Ok(None)) | Err(_) => return Ok(None),
                    Ok(Err(e)) => return Err(format!("can't ask where to save: {e}")),
                };
                let to = dest.clone();
                cx.background_spawn(async move { std::fs::copy(&src, &to) })
                    .await
                    .map_err(|e| format!("can't save to {}: {e}", dest.display()))?;
                Ok(Some(dest))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Some(dest)) => {
                        this.attachments.saves.insert(id, SaveState::Saved(dest));
                    }
                    Ok(None) => {
                        this.attachments.saves.remove(&id);
                    }
                    Err(e) => {
                        this.attachments.saves.insert(id, SaveState::Failed(e));
                    }
                }
                this.remeasure_attachment_rows();
                cx.notify();
            });
        })
        .detach();
    }

    /// "Open" (the system's default app) or "Reveal" (Finder), from a named copy of the stored file.
    /// Open is refused for anything the system would run ([`view::can_open`]).
    pub fn open_attachment(&mut self, a: Attachment, reveal: bool, cx: &mut Context<Self>) {
        let class = view::media_class(&a);
        if (!reveal && !view::can_open(class, &a.name)) || class == MediaClass::Html {
            self.set_note(&a.id, "This kind of file is never opened from the chat; save it or show it in Finder", true, cx);
            return;
        }
        let id = a.id.clone();
        let name = a.name.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        cx.spawn(async move |this, cx| {
            let result: Result<PathBuf, String> = async {
                let (src, _) = task.await.map_err(|e| error_text(&e).to_string())?;
                let id2 = id.clone();
                cx.background_spawn(async move { media::named_copy(&src, &id2, &name) }).await.map_err(|e| format!("can't prepare the file: {e}"))
            }
            .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(path) => {
                    if reveal {
                        cx.reveal_path(&path);
                    } else {
                        cx.open_with_system(&path);
                    }
                    this.attachments.notes.remove(&id);
                    cx.notify();
                }
                Err(e) => this.set_note(&id, format!("Could not {}: {e}", if reveal { "show it" } else { "open it" }), true, cx),
            });
        })
        .detach();
    }

    /// Copy text to the clipboard with a short "Copied" note.
    pub fn copy_attachment_text(&mut self, id: &AttachmentId, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_note(id, "Copied", false, cx);
    }

    /// Copy an image attachment's pixels (as the file's own encoded bytes) to the clipboard.
    pub fn copy_attachment_image(&mut self, a: Attachment, cx: &mut Context<Self>) {
        let Some(format) = media::clipboard_format(&a) else {
            self.set_note(&a.id, "This image format can't be copied; save it instead", true, cx);
            return;
        };
        let id = a.id.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        cx.spawn(async move |this, cx| {
            let result: Result<Vec<u8>, String> = async {
                let (src, _) = task.await.map_err(|e| error_text(&e).to_string())?;
                cx.background_spawn(async move {
                    let f = std::fs::File::open(&src).map_err(|e| e.to_string())?;
                    let mut bytes = Vec::new();
                    f.take(MAX_COPY_IMAGE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                    if bytes.len() as u64 > MAX_COPY_IMAGE_BYTES {
                        return Err("too large to copy; save it instead".to_string());
                    }
                    Ok(bytes)
                })
                .await
            }
            .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(bytes) => {
                    cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image::from_bytes(format, bytes)));
                    this.set_note(&id, "Copied", false, cx);
                }
                Err(e) => this.set_note(&id, format!("Could not copy: {e}"), true, cx),
            });
        })
        .detach();
    }

    /// Copy the text of a text-like attachment (its whole preview text) to the clipboard.
    fn copy_attachment_content(&mut self, a: Attachment, cx: &mut Context<Self>) {
        let text = match self.attachments.files.get(&a.id) {
            Some(FileState::Ready { preview: Some(p), .. }) => p.copy.to_string(),
            _ => return,
        };
        self.copy_attachment_text(&a.id, text, cx);
    }

    // ───────────────────────────── audio ─────────────────────────────

    /// Play or pause the audio of `a` (from `start` seconds), through the installed backend.
    pub fn toggle_audio(&mut self, a: Attachment, start: Option<f64>, cx: &mut Context<Self>) {
        let Some(backend) = media::media_backend(cx) else { return };
        if start.is_none() && self.attachments.play.as_ref().is_some_and(|p| p.id == a.id) {
            backend.stop();
            self.attachments.play = None;
            cx.notify();
            return;
        }
        self.attachments.play_token += 1;
        let token = self.attachments.play_token;
        let id = a.id.clone();
        let name = a.name.clone();
        let offset = start.unwrap_or(0.).max(0.);
        let known = match self.attachments.meta.get(&a.id) {
            Some(MetaState::Ready(m)) => Some(m.path.clone()),
            _ => None,
        };
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        cx.spawn(async move |this, cx| {
            let started: Result<futures::channel::oneshot::Receiver<bool>, String> = async {
                let path = match known {
                    Some(p) => p,
                    None => {
                        let (src, _) = task.await.map_err(|e| error_text(&e).to_string())?;
                        let id2 = id.clone();
                        cx.background_spawn(async move { media::named_copy(&src, &id2, &name) })
                            .await
                            .map_err(|e| format!("can't prepare the file: {e}"))?
                    }
                };
                // A newer click took over while the file was being prepared.
                let current = this.update(cx, |this, _| this.attachments.play_token == token).unwrap_or(false);
                if !current {
                    return Err(String::new());
                }
                let (tx, rx) = futures::channel::oneshot::channel::<bool>();
                let b = backend.clone();
                cx.background_spawn(async move {
                    b.play(&path, offset, Box::new(move |ok| {
                        let _ = tx.send(ok);
                    }))
                })
                .await?;
                Ok(rx)
            }
            .await;
            match started {
                Err(e) => {
                    if !e.is_empty() {
                        let _ = this.update(cx, |this, cx| this.set_note(&id, format!("Could not play it: {e}"), true, cx));
                    }
                }
                Ok(rx) => {
                    let ok = this.update(cx, |this, cx| {
                        if this.attachments.play_token != token {
                            return false;
                        }
                        this.attachments.play = Some(Playing { id: id.clone(), token, started: Instant::now(), offset });
                        this.attachments.notes.remove(&id);
                        cx.notify();
                        true
                    });
                    if !ok.unwrap_or(false) {
                        return;
                    }
                    // The clock: redraw while this play is the current one.
                    let ticker = this.clone();
                    cx.spawn(async move |cx| {
                        loop {
                            cx.background_executor().timer(Duration::from_millis(250)).await;
                            let live = ticker
                                .update(cx, |this, cx| {
                                    let live = this.attachments.play.as_ref().is_some_and(|p| p.token == token);
                                    if live {
                                        cx.notify();
                                    }
                                    live
                                })
                                .unwrap_or(false);
                            if !live {
                                break;
                            }
                        }
                    })
                    .detach();
                    let _ = rx.await;
                    let _ = this.update(cx, |this, cx| {
                        if this.attachments.play.as_ref().is_some_and(|p| p.token == token) {
                            this.attachments.play = None;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }

    // ───────────────────────────── drawing ─────────────────────────────

    /// The row of one attachment part (same path for agents' and people's).
    /// `copy`: the hover "Copy message" button of a message without text.
    pub(super) fn render_attachment(
        &mut self,
        a: Attachment,
        key: (MessageId, usize),
        copy: Option<(ElementId, gpui::SharedString)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_attachment(&a, cx);
        let class = view::media_class(&a);
        let state = self.render_state(&a, self.open_parts.contains(&key));
        let save = self.attachments.saves.get(&a.id).cloned();
        let note = self.attachments.notes.get(&a.id).cloned();
        let meta = match self.attachments.meta.get(&a.id) {
            Some(MetaState::Ready(m)) => Some(m.clone()),
            _ => None,
        };
        let playing = self.attachments.play.clone().filter(|p| p.id == a.id);
        let can_seek = media::media_backend(cx).is_some_and(|b| b.can_seek());
        let has_backend = media::media_backend(cx).is_some();
        let (msg, part) = key;
        let name = view::display_name(&a);
        let size = human_size(a.size);
        let weak = cx.entity().downgrade();
        let ctx = Ctx { weak: weak.clone(), a: a.clone(), msg, part, save_busy: save == Some(SaveState::Saving) };
        let save_button = ctx.button("att-save", "Save…", Some(icons::DOWNLOAD), format!("Save {name}"), |this, a, _, cx| this.save_attachment(a, cx));
        let on_save = ctx.handler(|this, a, _, cx| this.save_attachment(a, cx));
        let toggle = {
            let weak = weak.clone();
            move |open: bool| {
                let weak = weak.clone();
                move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = weak.update(cx, |this, cx| this.toggle_part(key, open, cx));
                }
            }
        };
        let body: AnyElement = match state {
            AttachmentRender::Loading => div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Spinner::new(part_id("att-spin", msg, part)).label(format!("Loading {name}…")))
                .into_any_element(),
            AttachmentRender::Image { image, size: (w, h), .. } => {
                let dims = match self.attachments.files.get(&a.id) {
                    Some(FileState::Ready { dims: Some((dw, dh)), .. }) => format!(" · {dw}×{dh}"),
                    _ => String::new(),
                };
                let alpha = self.attachments.alpha.get(&a.id).copied();
                let open_box = ctx.handler(|this, a, window, cx| this.open_lightbox(a, window, cx));
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(image_box(image, (w, h), alpha, &name, part_id("att-img", msg, part), open_box, cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(4.))
                            .child(Label::faint(format!("{} {} · {size}{dims}", icons::IMAGE, view::truncate_middle(&name, 40))).small().truncate())
                            .children(alpha.map(|al| alpha_badge(al, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(2.))
                            .child(ctx.button("att-view", "View", Some(icons::EXTERNAL), "Open in the viewer", |this, a, w, cx| this.open_lightbox(a, w, cx)))
                            .child(ctx.button("att-open", "Open", None, "Open with the default app", |this, a, _, cx| this.open_attachment(a, false, cx)))
                            .child(ctx.button("att-reveal-f", "Reveal", Some(icons::FOLDER_OPEN), "Show in Finder", |this, a, _, cx| this.open_attachment(a, true, cx)))
                            .child(save_button)
                            .when(media::clipboard_format(&a).is_some(), |d| {
                                d.child(ctx.button("att-copy-img", "Copy", Some(icons::COPY), "Copy the image", |this, a, _, cx| this.copy_attachment_image(a, cx)))
                            }),
                    )
                    .into_any_element()
            }
            AttachmentRender::Text { preview, collapsed } => {
                let (text, spans) = preview.shown_shared(collapsed);
                let more = preview.hidden();
                let toggle_label = match (collapsed, preview.lines > COLLAPSE_LINES) {
                    (true, true) => format!("Show all {} lines", preview.lines),
                    (true, false) => "Show all".to_string(),
                    (false, _) => "Show less".to_string(),
                };
                let language: String = view::sanitize(a.language.as_deref().unwrap_or_default()).chars().take(40).collect();
                let head = format!("{name} · {size}{}", if language.is_empty() { String::new() } else { format!(" · {language}") });
                // The code block header reads a `/` or `\` in its label as a path; this label is not one.
                let head = head.replace('/', "\u{2215}").replace('\\', "\u{29F5}");
                let block = CodeBlock::new(part_id("att-text", msg, part), text)
                    .lang(head)
                    .spans(spans)
                    .copy_text(preview.copy.clone())
                    .header_end(save_button);
                // Expanded previews grow in place: the chat list is the only vertical scroller, so a long file is read in one flick.
                div()
                    .id(part_id("att-text-box", msg, part))
                    .debug_selector(|| TEXT_SELECTOR.to_string())
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(block)
                    .when(preview.collapsible(), |d| {
                        d.child(
                            div().flex().items_center().gap(px(8.)).child(
                                div()
                                    .debug_selector(|| TEXT_TOGGLE_SELECTOR.to_string())
                                    .child(
                                        Button::ghost(part_id("att-more", msg, part), toggle_label)
                                            .size(ButtonSize::Xs)
                                            .icon(if collapsed { icons::CHEVRON_DOWN } else { icons::CHEVRON_RIGHT })
                                            .on_click(toggle(collapsed)),
                                    ),
                            )
                            .when(collapsed, |d| d.child(Label::faint(more).small())),
                        )
                    })
                    .when(preview.truncated, |d| {
                        d.child(Label::faint(format!("Showing the first {} lines; save the file to see all of it.", preview.lines)).small())
                    })
                    .when(preview.cut_lines && !collapsed, |d| {
                        d.child(Label::faint("Long lines are cut here; Copy or save the file to get them whole.").small())
                    })
                    .into_any_element()
            }
            AttachmentRender::Rich { class, body, preview, collapsed } => {
                self.render_rich(&a, class, body, preview, collapsed, &ctx, save_button, toggle(collapsed), cx)
            }
            AttachmentRender::Audio { .. } => {
                let total = meta.as_ref().and_then(|m| m.probe.duration);
                let elapsed = playing.as_ref().map(|p| p.offset + p.started.elapsed().as_secs_f64()).unwrap_or(0.);
                let mut bar = AudioBar::new(part_id("att-audio", msg, part), view::truncate_middle(&name, 48))
                    .detail(format!("{size} · {}", view::sanitize(&a.mime).chars().take(40).collect::<String>()))
                    .playing(playing.is_some())
                    .progress(elapsed, total);
                if has_backend {
                    let a2 = a.clone();
                    let w2 = weak.clone();
                    bar = bar.on_toggle(move |_, _, cx| {
                        let a = a2.clone();
                        let _ = w2.update(cx, |this, cx| this.toggle_audio(a, None, cx));
                    });
                    if can_seek && total.is_some() {
                        let a2 = a.clone();
                        let w2 = weak.clone();
                        bar = bar.on_seek(move |secs, _, cx| {
                            let a = a2.clone();
                            let _ = w2.update(cx, |this, cx| this.toggle_audio(a, Some(secs), cx));
                        });
                    }
                } else {
                    bar = bar.note("Playing needs the desktop app's audio support; Open plays it in your default player");
                }
                if view::can_open(class, &a.name) {
                    bar = bar.action(ctx.button("att-open", "Open", None, "Open with the default app", |this, a, _, cx| this.open_attachment(a, false, cx)));
                }
                bar = bar
                    .action(ctx.button("att-reveal-f", "Reveal", Some(icons::FOLDER_OPEN), "Show in Finder", |this, a, _, cx| this.open_attachment(a, true, cx)))
                    .action(save_button);
                div().debug_selector(|| AUDIO_SELECTOR.to_string()).child(bar).into_any_element()
            }
            AttachmentRender::Video => {
                let mut lines = Vec::new();
                if let Some(m) = &meta {
                    let mut l = Vec::new();
                    if let Some(d) = m.probe.duration {
                        l.push(view::format_clock(d));
                    }
                    if let Some((w, h)) = m.probe.dims {
                        l.push(format!("{w}×{h}"));
                    }
                    l.push(size.clone());
                    lines.push(l.join(" · "));
                } else {
                    lines.push(size.clone());
                }
                lines.push(view::sanitize(&a.mime).chars().take(60).collect());
                let mut card = MediaCard::new(part_id("att-video", msg, part), view::truncate_middle(&name, 48))
                    .glyph(icons::VIDEO, view::file_type(&a).label)
                    .poster(meta.as_ref().and_then(|m| m.poster.clone()))
                    .selector(VIDEO_SELECTOR);
                for l in lines {
                    card = card.line(l);
                }
                card = card.on_click(ctx.handler(|this, a, _, cx| this.open_attachment(a, false, cx)));
                card = card.action(ctx.button("att-open", "Open", Some(icons::PLAY), "Open in the default player", |this, a, _, cx| this.open_attachment(a, false, cx)));
                card = card
                    .action(ctx.button("att-reveal-f", "Reveal", Some(icons::FOLDER_OPEN), "Show in Finder", |this, a, _, cx| this.open_attachment(a, true, cx)))
                    .action(save_button);
                card.into_any_element()
            }
            AttachmentRender::Failed(e) => {
                let retry = ctx.button("att-retry", "Retry", Some(icons::REFRESH), "Try reading it again", |this, a, _, cx| this.retry_attachment(&a.id, cx));
                file_card(&a, class, &name, &size, Some(e), None, None, save_button, Some(retry), on_save, true, &ctx, cx)
            }
            AttachmentRender::Download { .. } => {
                let reveal = ctx.button("att-reveal-f", "Reveal", Some(icons::FOLDER_OPEN), "Show in Finder", |this, a, _, cx| this.open_attachment(a, true, cx));
                // HTML is download-only: no copy of it is made for Finder.
                let reveal = (class != MediaClass::Html).then_some(reveal);
                file_card(&a, class, &name, &size, None, meta.as_deref(), Some(&weak), save_button, reveal, on_save, false, &ctx, cx)
            }
        };
        let save_line: Option<AnyElement> = match save {
            Some(SaveState::Saved(dest)) => {
                let reveal = dest.clone();
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(Label::new(format!("{} Saved to {}", icons::CHECK, dest.display())).color(LabelColor::Success).small().truncate())
                        .child(Button::ghost(part_id("att-reveal", msg, part), "Show in Finder").size(ButtonSize::Xs).on_click(move |_, _, cx| cx.reveal_path(&reveal)))
                        .into_any_element(),
                )
            }
            Some(SaveState::Failed(e)) => Some(problem(part_id("att-save-error", msg, part), e.to_string())),
            Some(SaveState::Saving) => Some(Spinner::new(part_id("att-saving", msg, part)).label("Saving…").into_any_element()),
            None => None,
        };
        let note_line: Option<AnyElement> = note.map(|n| {
            Label::new(format!("{} {}", if n.problem { icons::ERROR } else { icons::CHECK }, n.text))
                .color(if n.problem { LabelColor::Danger } else { LabelColor::Success })
                .small()
                .into_any_element()
        });
        let row = content_row(div().flex().flex_col().gap(px(4.)).child(body).children(note_line).children(save_line));
        with_copy(row, part_id("att-row", msg, part), copy, cx)
    }

    /// Two or more images of one message as one wrapped grid of cells: the picture (a click opens the viewer), the
    /// name with size and pixel size, a transparency badge, and View / Save / Copy. A cell that can't be shown says
    /// so and offers Retry. `copy`: the hover "Copy message" button of a message without text.
    pub(super) fn render_image_grid(
        &mut self,
        items: Vec<(usize, Attachment)>,
        msg: MessageId,
        copy: Option<(ElementId, gpui::SharedString)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let first = items.first().map_or(0, |(p, _)| *p);
        let mut cells = Vec::with_capacity(items.len());
        let mut lines = Vec::new();
        for (n, (part, a)) in items.into_iter().enumerate() {
            self.ensure_attachment(&a, cx);
            let state = self.render_state(&a, false);
            let name = view::display_name(&a);
            let save = self.attachments.saves.get(&a.id).cloned();
            let ctx = Ctx { weak: cx.entity().downgrade(), a: a.clone(), msg, part, save_busy: save == Some(SaveState::Saving) };
            let alpha = self.attachments.alpha.get(&a.id).copied();
            let dims = match self.attachments.files.get(&a.id) {
                Some(FileState::Ready { dims: Some((dw, dh)), .. }) => format!(" · {dw}×{dh}"),
                _ => String::new(),
            };
            let t = cx.theme();
            let c = &t.colors;
            let picture: AnyElement = match state {
                AttachmentRender::Image { image, .. } => {
                    let px_size = image.size(0);
                    let natural = (px_size.width.0 > 0 && px_size.height.0 > 0).then_some((px_size.width.0 as u32, px_size.height.0 as u32));
                    let fit = view::fit_image(natural, (GRID_TILE, GRID_TILE));
                    let open_box = ctx.handler(|this, a, window, cx| this.open_lightbox(a, window, cx));
                    image_box(image, fit, alpha, &name, part_id("att-img", msg, part), open_box, cx)
                }
                AttachmentRender::Failed(e) => div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .p(px(6.))
                    .child(Label::new(format!("{} Could not open this file", icons::ERROR)).color(LabelColor::Danger).small())
                    .child(Label::faint(e).small().truncate())
                    .child(ctx.button("att-retry", "Retry", Some(icons::REFRESH), "Try reading it again", |this, a, _, cx| this.retry_attachment(&a.id, cx)))
                    .into_any_element(),
                _ => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new(part_id("att-spin", msg, part)).label("Loading…"))
                    .into_any_element(),
            };
            let note = self.attachments.notes.get(&a.id).cloned();
            match save {
                Some(SaveState::Saved(dest)) => lines.push(
                    Label::new(format!("{} Saved {name} to {}", icons::CHECK, dest.display())).color(LabelColor::Success).small().truncate().into_any_element(),
                ),
                Some(SaveState::Failed(e)) => lines.push(problem(part_id("att-save-error", msg, part), format!("{name}: {e}"))),
                _ => {}
            }
            if let Some(n) = note {
                lines.push(
                    Label::new(format!("{} {name}: {}", if n.problem { icons::ERROR } else { icons::CHECK }, n.text))
                        .color(if n.problem { LabelColor::Danger } else { LabelColor::Success })
                        .small()
                        .into_any_element(),
                );
            }
            let size = human_size(a.size);
            cells.push(
                div()
                    .debug_selector(move || format!("{IMAGE_GRID_SELECTOR}-{n}"))
                    .w(px(GRID_TILE))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .w(px(GRID_TILE))
                            .h(px(GRID_TILE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(t.metrics.radius)
                            .bg(c.code_bg)
                            .child(picture),
                    )
                    .child(Label::faint(format!("{} · {size}{dims}", view::truncate_middle(&name, 22))).small().truncate())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .children(alpha.map(|al| alpha_badge(al, cx)))
                            .child(ctx.button("att-view", "View", None, "Open in the viewer", |this, a, w, cx| this.open_lightbox(a, w, cx)))
                            .child(ctx.button("att-save", "Save…", None, format!("Save {name}"), |this, a, _, cx| this.save_attachment(a, cx)))
                            .when(media::clipboard_format(&a).is_some(), |d| {
                                d.child(ctx.button("att-copy-img", "Copy", None, "Copy the image", |this, a, _, cx| this.copy_attachment_image(a, cx)))
                            }),
                    )
                    .into_any_element(),
            );
        }
        let grid = div()
            .debug_selector(|| IMAGE_GRID_SELECTOR.to_string())
            .w_full()
            .flex()
            .flex_wrap()
            .gap(px(GRID_GAP))
            .children(cells);
        let row = content_row(div().flex().flex_col().gap(px(4.)).child(grid).children(lines));
        with_copy(row, part_id("att-row", msg, first), copy, cx)
    }

    /// Markdown, a CSV table or pretty JSON in a frame with a header (name, size, class), Copy and Save.
    #[allow(clippy::too_many_arguments)]
    fn render_rich(
        &self,
        a: &Attachment,
        _class: MediaClass,
        body: RichBody,
        preview: Arc<TextPreview>,
        collapsed: bool,
        ctx: &Ctx,
        save: Button,
        toggle: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (msg, part) = (ctx.msg, ctx.part);
        let name = view::display_name(a);
        let size = human_size(a.size);
        let t = cx.theme();
        let c = &t.colors;
        let long = preview.collapsible();
        let toggle_label = if collapsed { "Show all" } else { "Show less" };
        let toggle_btn = |lines: bool| {
            Button::ghost(part_id("att-more", msg, part), toggle_label)
                .size(ButtonSize::Xs)
                .icon(if collapsed { icons::CHEVRON_DOWN } else { icons::CHEVRON_RIGHT })
                .tooltip(if lines { "Show or hide the rest of the file" } else { "Show or hide the rest" })
                .on_click(toggle)
        };
        let head = |save: Button, extra: &str| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(10.))
                .py(px(4.))
                .border_b_1()
                .border_color(c.border)
                .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format!(
                    "{} · {size}{extra}",
                    view::truncate_middle(&name, 40)
                )))
                .child(ctx.button("att-copy-c", "Copy", Some(icons::COPY), "Copy the file's text", |this, a, _, cx| this.copy_attachment_content(a, cx)))
                .child(save)
        };
        match body {
            RichBody::Json(pretty) => {
                let (text, spans) = pretty.shown_shared(collapsed);
                let block = CodeBlock::new(part_id("att-json", msg, part), text)
                    .lang(format!("{} · {size} · JSON", view::truncate_middle(&name, 40)).replace('/', "\u{2215}"))
                    .spans(spans)
                    .copy_text(pretty.copy.clone())
                    .header_end(save);
                // Expanded previews grow in place: the chat list is the only vertical scroller, so a long file is read in one flick.
                div()
                    .id(part_id("att-text-box", msg, part))
                    .debug_selector(|| RICH_SELECTOR.to_string())
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(block)
                    .when(pretty.collapsible(), |d| d.child(div().flex().items_center().gap(px(8.)).child(toggle_btn(true)).when(collapsed, |d| d.child(Label::faint(pretty.hidden()).small()))))
                    .into_any_element()
            }
            RichBody::Csv(table) => {
                let footer = media::csv_footer(&table, preview.truncated);
                div()
                    .id(part_id("att-text-box", msg, part))
                    .debug_selector(|| RICH_SELECTOR.to_string())
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .max_w(px(760.))
                    .child(
                        div()
                            .rounded(t.metrics.radius)
                            .border_1()
                            .border_color(c.border)
                            .bg(c.surface)
                            .overflow_hidden()
                            .child(head(save, &format!(" · CSV · {} columns", table.cols)))
                            .child(div().p(px(6.)).child(media::csv_table(part_id("att-csv", msg, part), &table, cx))),
                    )
                    .children(footer.map(media::faint))
                    .into_any_element()
            }
            RichBody::Markdown(doc) => {
                let max_h = if collapsed { MARKDOWN_COLLAPSED_H } else { MARKDOWN_EXPANDED_H };
                let clipped = long && collapsed;
                div()
                    .id(part_id("att-text-box", msg, part))
                    .debug_selector(|| RICH_SELECTOR.to_string())
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .max_w(px(760.))
                    .child(
                        div()
                            .rounded(t.metrics.radius)
                            .border_1()
                            .border_color(c.border)
                            .bg(c.surface)
                            .overflow_hidden()
                            .child(head(save, " · Markdown"))
                            .child(
                                div()
                                    .id(part_id("att-md", msg, part))
                                    .px(px(12.))
                                    .py(px(8.))
                                    .when(clipped, |d| d.max_h(px(max_h)).overflow_hidden())
                                    .child(
                                        mlc_ui_kit::Markdown::from_doc(part_id("att-mdv", msg, part), doc)
                                            .code_copy_buttons(false)
                                            // A file's links open only as web pages: never `file:`, app schemes or the like.
                                            .on_link(|url, _, cx| {
                                                let u = url.trim().to_ascii_lowercase();
                                                if u.starts_with("https://") || u.starts_with("http://") {
                                                    cx.open_url(url.trim());
                                                }
                                            }),
                                    ),
                            ),
                    )
                    .when(long, |d| d.child(div().flex().items_center().gap(px(8.)).child(toggle_btn(false)).when(collapsed, |d| d.child(Label::faint(preview.hidden()).small()))))
                    .when(preview.truncated, |d| d.child(Label::faint("The file continues past the preview; save it to see all of it.").small()))
                    .into_any_element()
            }
        }
    }
}

/// Click handlers and buttons bound to one attachment row.
struct Ctx {
    weak: WeakEntity<ChatWidget>,
    a: Attachment,
    msg: MessageId,
    part: usize,
    save_busy: bool,
}

type Act = fn(&mut ChatWidget, Attachment, &mut Window, &mut Context<ChatWidget>);

impl Ctx {
    fn handler(&self, f: Act) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
        let weak = self.weak.clone();
        let a = self.a.clone();
        move |_, window, cx| {
            let a = a.clone();
            let _ = weak.update(cx, |this, cx| f(this, a, window, cx));
        }
    }

    fn button(&self, prefix: &'static str, label: &'static str, icon: Option<&'static str>, tip: impl Into<gpui::SharedString>, f: Act) -> Button {
        let mut b = Button::ghost(part_id(prefix, self.msg, self.part), label).size(ButtonSize::Xs).tooltip(tip).on_click(self.handler(f));
        if let Some(i) = icon {
            b = b.icon(i);
        }
        if prefix == "att-save" {
            b = b.disabled(self.save_busy);
        }
        b
    }
}

/// The picture of an image preview, sized `size` (the image fitted), with a checkerboard behind it when the image
/// has transparent pixels. A click opens the viewer.
fn image_box(
    image: Arc<RenderImage>,
    (w, h): (f32, f32),
    alpha: Option<Alpha>,
    name: &str,
    id: ElementId,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let fallback_name = name.to_string();
    let see_through = matches!(alpha, Some(Alpha::Transparent { .. }));
    div()
        .id(id)
        .debug_selector(|| IMAGE_SELECTOR.to_string())
        .relative()
        .flex_none()
        .w(px(w))
        .h(px(h))
        .max_w_full()
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(c.border)
        .bg(c.code_bg)
        .overflow_hidden()
        .cursor_pointer()
        .hover(|s| s.border_color(c.border_strong))
        .on_click(on_click)
        .when(see_through, |d| {
            d.child(div().absolute().top_0().left_0().size_full().debug_selector(|| IMAGE_CHECKER_SELECTOR.to_string()).child(Checkerboard::new()))
        })
        .child(
            img(ImageSource::Render(image))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || Label::faint(format!("Can't show {fallback_name}; save it to open it")).small().into_any_element()),
        )
        .into_any_element()
}

/// "Transparent · N%" or "Opaque" for a preview's caption line.
/// What went wrong with a file, to read and copy.
fn problem(id: gpui::ElementId, text: String) -> AnyElement {
    div()
        .flex()
        .gap(px(4.))
        .child(Label::new(icons::ERROR).color(LabelColor::Danger).small())
        .child(div().flex_1().min_w_0().child(Label::new(text).color(LabelColor::Danger).small().selectable(id)))
        .into_any_element()
}

fn alpha_badge(alpha: Alpha, cx: &App) -> AnyElement {
    let c = &cx.theme().colors;
    let (text, color) = match alpha {
        Alpha::Transparent { .. } => (alpha.label(), c.info),
        Alpha::Opaque => (alpha.label(), c.text_faint),
    };
    div().debug_selector(move || format!("{IMAGE_ALPHA_SELECTOR}-{}", alpha.word())).child(Badge::new(text).color(color)).into_any_element()
}

/// Number of entries of a zip file (from its last bytes); `None` when it isn't one or can't be read.
fn zip_entries(path: &std::path::Path) -> Option<u32> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let take = len.min(66 * 1024);
    f.seek(SeekFrom::Start(len - take)).ok()?;
    let mut tail = Vec::with_capacity(take as usize);
    f.take(take).read_to_end(&mut tail).ok()?;
    view::zip_entry_count(&tail)
}

/// Decode a poster the backend wrote (bounded; anything that isn't a plain raster image is ignored).
fn decode_poster(path: &std::path::Path, decoder: &dyn ImageDecoder, _svg: &SvgRenderer) -> Option<Arc<RenderImage>> {
    let len = std::fs::metadata(path).ok()?.len();
    if len == 0 || len > media::POSTER_MAX_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let image = decoder.decode(&bytes, None, POSTER_LIMITS).ok()??;
    (image.frame_count() > 0).then(|| media::shrink_image(Arc::new(image)).0)
}

/// A file card: type glyph (or poster), name, size, mime, an optional note and the actions. The whole card
/// opens the file when the system may (PDF, documents) and saves it otherwise.
#[allow(clippy::too_many_arguments)]
fn file_card(
    a: &Attachment,
    class: MediaClass,
    name: &str,
    size: &str,
    problem: Option<String>,
    meta: Option<&MediaMeta>,
    _weak: Option<&WeakEntity<ChatWidget>>,
    save: Button,
    extra: Option<Button>,
    on_save: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    failed: bool,
    ctx: &Ctx,
    _cx: &App,
) -> AnyElement {
    let kind = view::effective_kind(a);
    let ft = view::file_type(a);
    let openable = view::can_open(class, &a.name);
    let note = match (&problem, class) {
        (Some(e), _) => Some(e.clone()),
        (None, MediaClass::Html) => Some("HTML is never shown here; save it to open it".to_string()),
        (None, MediaClass::Pdf) if meta.is_none_or(|m| m.poster.is_none()) => None,
        _ => None,
    };
    let mut detail = vec![size.to_string()];
    if let Some(m) = meta {
        if let Some(p) = m.probe.pages {
            detail.insert(0, format!("{p} page{}", if p == 1 { "" } else { "s" }));
        }
        if let Some(n) = m.entries {
            detail.insert(0, format!("{n} file{}", if n == 1 { "" } else { "s" }));
        }
    }
    let mut card = MediaCard::new(ElementId::Name(format!("att-link-{}", a.id).into()), view::truncate_middle(name, 48))
        .glyph(ft.glyph, ft.label.clone())
        .poster(meta.and_then(|m| m.poster.clone()))
        .line(detail.join(" · "))
        .line(format!("{} · {}", class.label(), view::sanitize(&a.mime).chars().take(80).collect::<String>()))
        .selector(download_selector(kind));
    if let Some(n) = note {
        card = card.note(n, problem.is_some());
    }
    if openable && !failed {
        card = card.on_click(ctx.handler(|this, a, _, cx| this.open_attachment(a, false, cx)));
        card = card.action(ctx.button("att-open", "Open", None, "Open with the default app", |this, a, _, cx| this.open_attachment(a, false, cx)));
    } else {
        card = card.on_click(on_save);
    }
    if let Some(extra) = extra {
        card = card.action(extra);
    }
    card.action(save).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageFrame, TestAppContext};

    fn image(w: u32, h: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::from_frames([ImageFrame::from_bgra(w, h, vec![0; (w * h * 4) as usize], Duration::ZERO).unwrap()]))
    }

    fn id(c: char) -> AttachmentId { AttachmentId::parse(&c.to_string().repeat(64)).unwrap() }

    fn ui_with(images: &[(char, u64)]) -> AttachmentUi {
        let mut ui = AttachmentUi::default();
        for (c, tick) in images {
            let im = image(100, 100);
            ui.thumb_bytes += media::image_bytes(&im);
            ui.files.insert(id(*c), FileState::Ready { path: PathBuf::new(), image: Some(im), preview: None, rich: None, dims: None });
            ui.seen.insert(id(*c), (*tick, Instant::now() - Duration::from_secs(60)));
        }
        ui
    }

    fn held(ui: &AttachmentUi) -> Vec<char> {
        let mut v: Vec<char> = "abcd".chars().filter(|c| ui.files.contains_key(&id(*c))).collect();
        v.sort();
        v
    }

    #[gpui::test]
    fn the_least_recently_drawn_thumbnails_go_first(cx: &mut TestAppContext) {
        // Four 40 000-byte thumbnails, room for two and a half.
        let mut ui = ui_with(&[('a', 3), ('b', 1), ('c', 4), ('d', 2)]);
        ui.budget = 100_000;
        cx.update(|cx| ui.evict(&id('c'), cx));
        assert_eq!(held(&ui), vec!['a', 'c'], "b and d (the oldest) went; the newest stayed");
        assert_eq!(ui.thumb_bytes, 80_000);
        // The one just inserted is never dropped, even when it alone is over the budget.
        ui.budget = 10;
        cx.update(|cx| ui.evict(&id('c'), cx));
        assert_eq!(held(&ui), vec!['c']);
        // Within budget nothing happens.
        ui.budget = 0;
        cx.update(|cx| ui.evict(&id('c'), cx));
        assert_eq!(held(&ui), vec!['c']);
    }

    #[gpui::test]
    fn what_was_just_drawn_is_safe(cx: &mut TestAppContext) {
        let mut ui = ui_with(&[('a', 1), ('b', 2), ('c', 3)]);
        for c in ['a', 'b'] {
            ui.seen.insert(id(c), (9, Instant::now()));
        }
        ui.budget = 1;
        cx.update(|cx| ui.evict(&id('c'), cx));
        assert_eq!(held(&ui), vec!['a', 'b', 'c'], "on-screen thumbnails stay even over the budget (no reload loop)");
        ui.grace = Some(Duration::ZERO);
        cx.update(|cx| ui.evict(&id('c'), cx));
        assert_eq!(held(&ui), vec!['c']);
    }

    #[gpui::test]
    fn clearing_releases_everything(cx: &mut TestAppContext) {
        let mut ui = ui_with(&[('a', 1), ('b', 2)]);
        let weak = match ui.files.get(&id('a')) {
            Some(FileState::Ready { image: Some(i), .. }) => Arc::downgrade(i),
            _ => unreachable!(),
        };
        cx.update(|cx| ui.clear(cx));
        assert!(ui.files.is_empty() && ui.thumb_bytes == 0 && ui.lightbox.is_none());
        assert!(weak.upgrade().is_none());
    }
}
