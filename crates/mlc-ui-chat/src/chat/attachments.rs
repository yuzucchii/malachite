//! Attachment rows of the timeline and saving attachments (docs/specs/agentic-ui.md
//! Part 5). What to draw is decided by [`crate::attachment`]; this file fetches
//! what that needs and draws it.
//!
//! * The stored file's path is asked from mlcd (`ReadAttachment`) only for
//!   kinds that render content (images, text) or when the person saves one;
//!   download-only kinds (PDF, HTML, everything else) are never read to render.
//! * Images are decoded here, in the background, from the stored file's bytes
//!   ([`decode_image`]), and drawn from the decoded image. The stored file's
//!   path is never handed to GPUI's image loader: for bytes it can't decode it
//!   falls back to SVG and reads the files the SVG references (any path), and
//!   it keeps every image decoded for the life of the app. An SVG is drawn from
//!   its own bytes only. The decoded images belong to the widget and are
//!   released when it shows another room or goes away.
//! * Images: a preview box with the image's shape, click to expand. Text:
//!   sanitized, highlighted, collapsed past [`COLLAPSE_LINES`] lines (or
//!   [`crate::attachment::COLLAPSE_BYTES`]) with "Show all". Others: a
//!   download link with a file-type icon. Every kind can be saved ("Save…"
//!   asks where).

use std::collections::HashMap;
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, ElementId, ImageDecodeLimits, ImageDecoder, ImageSource, ObjectFit, RenderImage, SvgRenderer, div, img,
    prelude::*, px,
};
use mlc_protocol::attachment::{Attachment, AttachmentId, AttachmentKind, human_size};
use mlc_protocol::*;
use mlc_ui_kit::{Button, ButtonSize, CodeBlock, Label, LabelColor, Spinner, icons};
use mlc_ui_state::agentic::error_text;
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;
use crate::attachment::{self as view, COLLAPSE_LINES, FileType, TextPreview};
use crate::model::{PartRow, RowKind};
use crate::parts::{content_row, part_id, with_copy};

/// Debug selectors (`VisualTestContext::debug_bounds`; no-ops in release builds).
pub const IMAGE_SELECTOR: &str = "attachment-image";
pub const TEXT_SELECTOR: &str = "attachment-text";
pub const TEXT_TOGGLE_SELECTOR: &str = "attachment-text-toggle";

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

/// Preview box of an image, collapsed and expanded (logical px).
const IMAGE_BOX: (f32, f32) = (360., 240.);
const IMAGE_BOX_EXPANDED: (f32, f32) = (900., 640.);
/// Height of an expanded text attachment before it scrolls.
const TEXT_EXPANDED_MAX_H: f32 = 560.;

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
        /// The decoded image (images only); owned by the widget, released with it.
        image: Option<Arc<RenderImage>>,
        /// The rendered part of a text attachment.
        preview: Option<Arc<TextPreview>>,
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
    /// Inline preview of the decoded image; `expanded` after a click.
    Image { image: Arc<RenderImage>, size: (f32, f32), expanded: bool },
    /// Highlighted text; `collapsed` while only the first lines show.
    Text { preview: Arc<TextPreview>, collapsed: bool },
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

/// Per-widget attachment state.
#[derive(Default)]
pub(super) struct AttachmentUi {
    files: HashMap<AttachmentId, FileState>,
    saves: HashMap<AttachmentId, SaveState>,
}

impl AttachmentUi {
    /// Forget every file, and release the decoded images (also from the
    /// windows' sprite atlases).
    pub(super) fn clear(&mut self, cx: &mut App) {
        for state in std::mem::take(self).files.into_values() {
            if let FileState::Ready { image: Some(image), .. } = state {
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

    fn render_state(&self, a: &Attachment, open: bool) -> AttachmentRender {
        let kind = view::effective_kind(a);
        if !view::renders_content(kind) {
            return AttachmentRender::Download { kind, file_type: view::file_type(a) };
        }
        match self.attachments.files.get(&a.id) {
            None | Some(FileState::Loading) => AttachmentRender::Loading,
            Some(FileState::Failed(e)) => AttachmentRender::Failed(e.clone()),
            Some(FileState::Ready { image, preview, .. }) => match (kind, preview, image) {
                (AttachmentKind::Text, Some(p), _) => AttachmentRender::Text { preview: p.clone(), collapsed: !open },
                (AttachmentKind::Image, _, Some(image)) => {
                    let max = if open { IMAGE_BOX_EXPANDED } else { IMAGE_BOX };
                    let px = image.size(0);
                    let natural = (px.width.0 > 0 && px.height.0 > 0).then_some((px.width.0 as u32, px.height.0 as u32));
                    AttachmentRender::Image { image: image.clone(), size: view::fit_image(natural, max), expanded: open }
                }
                _ => AttachmentRender::Failed("can't read this file".into()),
            },
        }
    }

    /// Fetch what an image or text attachment needs to render (once).
    fn ensure_attachment(&mut self, a: &Attachment, cx: &mut Context<Self>) {
        let kind = view::effective_kind(a);
        if !view::renders_content(kind) || self.attachments.files.contains_key(&a.id) {
            return;
        }
        self.attachments.files.insert(a.id.clone(), FileState::Loading);
        let id = a.id.clone();
        let language = a.language.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let state = match task.await {
                Err(e) => FileState::Failed(error_text(&e).to_string()),
                Ok((path, _)) => {
                    let p = path.clone();
                    let read = cx
                        .background_spawn(async move {
                            if kind == AttachmentKind::Text {
                                view::read_text_preview(&p, language.as_deref())
                                    .map(|t| (None, Some(Arc::new(t))))
                                    .map_err(|e| format!("can't read the file: {e}"))
                            } else {
                                decode_image(&p, &*decoder, &svg).map(|image| (Some(image), None))
                            }
                        })
                        .await;
                    match read {
                        Ok((image, preview)) => FileState::Ready { path, image, preview },
                        Err(e) => FileState::Failed(e),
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
                this.attachments.files.insert(id, state);
                this.remeasure_attachment_rows();
                cx.notify();
            });
        })
        .detach();
    }

    fn remeasure_attachment_rows(&mut self) {
        let ixs: Vec<usize> =
            self.rows.iter().enumerate().filter(|(_, r)| matches!(r.kind, RowKind::Part { row: PartRow::Attachment, .. })).map(|(i, _)| i).collect();
        for i in ixs {
            self.list.remeasure_items(i..i + 1);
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
        let name = view::display_name(&a);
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
        let state = self.render_state(&a, self.open_parts.contains(&key));
        let save = self.attachments.saves.get(&a.id).cloned();
        let (msg, part) = key;
        let name = view::display_name(&a);
        let size = human_size(a.size);
        let weak = cx.entity().downgrade();
        let save_button = {
            let a = a.clone();
            let weak = weak.clone();
            Button::ghost(part_id("att-save", msg, part), "Save…")
                .size(ButtonSize::Xs)
                .icon(icons::DOWNLOAD)
                .tooltip(format!("Save {name}"))
                .disabled(save == Some(SaveState::Saving))
                .on_click(move |_, _, cx| {
                    let a = a.clone();
                    let _ = weak.update(cx, |this, cx| this.save_attachment(a, cx));
                })
        };
        let on_save = {
            let a = a.clone();
            let weak = weak.clone();
            move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut App| {
                let a = a.clone();
                let _ = weak.update(cx, |this, cx| this.save_attachment(a, cx));
            }
        };
        let toggle = {
            let weak = weak.clone();
            move |open: bool| {
                let weak = weak.clone();
                move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut App| {
                    let _ = weak.update(cx, |this, cx| this.toggle_part(key, open, cx));
                }
            }
        };
        let t = cx.theme();
        let c = &t.colors;
        let body: AnyElement = match state {
            AttachmentRender::Loading => div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Spinner::new(part_id("att-spin", msg, part)).label(format!("Loading {name}…")))
                .into_any_element(),
            AttachmentRender::Image { image, size: (w, h), expanded } => {
                let fallback_name = name.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .id(part_id("att-img", msg, part))
                            .debug_selector(|| IMAGE_SELECTOR.to_string())
                            .w(px(w))
                            .h(px(h))
                            .max_w_full()
                            .rounded(t.metrics.radius)
                            .border_1()
                            .border_color(c.border)
                            .bg(c.code_bg)
                            .overflow_hidden()
                            .cursor_pointer()
                            .on_click(toggle(!expanded))
                            .child(
                                img(ImageSource::Render(image))
                                    .size_full()
                                    .object_fit(ObjectFit::Contain)
                                    .with_fallback(move || {
                                        Label::faint(format!("Can't show {fallback_name}; save it to open it")).small().into_any_element()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(Label::faint(format!("{} {name} · {size}", icons::IMAGE)).small().truncate())
                            .child(Label::faint(if expanded { "Click to shrink" } else { "Click to expand" }).small())
                            .child(save_button),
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
                let mut block = CodeBlock::new(part_id("att-text", msg, part), text)
                    .lang(head)
                    .spans(spans)
                    .copy_text(preview.copy.clone())
                    .header_end(save_button);
                if !collapsed {
                    block = block.max_height(px(TEXT_EXPANDED_MAX_H));
                }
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
            AttachmentRender::Failed(e) => download_link(&a, &name, &size, Some(e), save_button, on_save, cx),
            AttachmentRender::Download { .. } => download_link(&a, &name, &size, None, save_button, on_save, cx),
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
            Some(SaveState::Failed(e)) => Some(Label::new(format!("{} {e}", icons::ERROR)).color(LabelColor::Danger).small().into_any_element()),
            Some(SaveState::Saving) => Some(Spinner::new(part_id("att-saving", msg, part)).label("Saving…").into_any_element()),
            None => None,
        };
        let row = content_row(div().flex().flex_col().gap(px(4.)).child(body).children(save_line));
        with_copy(row, part_id("att-row", msg, part), copy, cx)
    }
}

/// A download link with a file-type icon; the whole card saves the file.
fn download_link(
    a: &Attachment,
    name: &str,
    size: &str,
    problem: Option<String>,
    save: Button,
    on_save: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let kind = view::effective_kind(a);
    let ft = view::file_type(a);
    let note = match (&problem, kind) {
        (Some(e), _) => Some(e.clone()),
        (None, AttachmentKind::Html) => Some("HTML is never shown here; save it to open it".to_string()),
        (None, AttachmentKind::Pdf) => Some("No PDF preview here; save it to open it".to_string()),
        _ => None,
    };
    div()
        .id(ElementId::Name(format!("att-link-{}", a.id).into()))
        .debug_selector(move || download_selector(kind).to_string())
        .flex()
        .items_center()
        .gap(px(10.))
        .max_w(px(520.))
        .px(px(10.))
        .py(px(8.))
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(c.border)
        .bg(c.surface)
        .cursor_pointer()
        .hover(|s| s.border_color(c.border_strong))
        .on_click(on_save)
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .w(px(40.))
                .child(div().text_size(t.metrics.text_lg).text_color(c.accent).child(ft.glyph))
                .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(ft.label.clone())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().truncate().text_color(c.accent_hover).text_size(t.metrics.text_sm).child(name.to_string()))
                .child(Label::faint(format!("{size} · {}", view::sanitize(&a.mime).chars().take(80).collect::<String>())).small().truncate())
                .when_some(note, |d, n| d.child(Label::new(n).color(if problem.is_some() { LabelColor::Danger } else { LabelColor::Faint }).small())),
        )
        .child(save)
        .into_any_element()
}
