//! Rich previews of audio, video, PDF, markdown, CSV, JSON and archives (package U1, docs/specs/skills.md
//! section 15.4). `attachments.rs` decides what to fetch and draws the rows; this file holds
//!
//! * the **media backend** hook ([`MediaBackend`], [`install_media_backend`]): playing audio, a video or PDF
//!   poster, durations. `mlc-ui-chat` has no process code; the app installs one (the afplay / qlmanage /
//!   ffmpeg runner of `mlc-ui-app`). Without one an audio bar offers Open only and cards show no poster;
//! * the derived bodies of text-like files ([`RichBody`]: markdown document, CSV table, pretty JSON), built on a
//!   background thread together with the text preview;
//! * the named copy a file gets before the system opens or reveals it (the store keeps files by hash, without an
//!   extension, so Finder and Quick Look would not know what they are);
//! * image shrinking for thumbnails (the row keeps at most [`THUMB_MAX_SIDE`] px per side; the lightbox decodes
//!   the full image on demand);
//! * the drawing of the CSV table and the small action buttons.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{AnyElement, App, Global, ImageFrame, RenderImage, SharedString, div, prelude::*, px};
use mlc_protocol::attachment::{self as att, Attachment};
use mlc_protocol::media::MediaClass;
use mlc_ui_kit::{Label, MarkdownDoc, ScrollExt};
use mlc_ui_theme::ActiveTheme;

use crate::attachment::{self as view, CsvTable, TextPreview};

/// A thumbnail keeps at most this many pixels per side.
pub const THUMB_MAX_SIDE: u32 = 1280;
/// Decoded thumbnails kept per chat widget, in bytes; the least recently drawn go first.
pub const THUMB_BUDGET: usize = 96 << 20;
/// Largest poster file decoded.
pub const POSTER_MAX_BYTES: u64 = 8 << 20;

// ───────────────────────────── the backend hook ─────────────────────────────

/// What a probe found out about a media file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaProbe {
    /// Length in seconds (audio and video).
    pub duration: Option<f64>,
    /// Width and height in pixels (video).
    pub dims: Option<(u32, u32)>,
    /// Pages (PDF), when cheap to know.
    pub pages: Option<u32>,
    /// A PNG or JPEG of the first frame or page, in a file the backend owns.
    pub poster: Option<PathBuf>,
}

/// Plays audio and inspects media files. Installed by the app; every method may block (they run on a background
/// thread, except `play`'s `done`, which the backend calls from wherever it learns the end).
pub trait MediaBackend: Send + Sync + 'static {
    /// Start playing `path` from `start` seconds, stopping what this backend played before (the previous `done`
    /// gets `false`). `done(true)` when it ended by itself, `done(false)` when stopped or failed.
    fn play(&self, path: &Path, start: f64, done: Box<dyn FnOnce(bool) + Send>) -> Result<(), String>;
    /// Stop playing (a no-op when nothing plays).
    fn stop(&self);
    /// Whether `play` honours `start` (the seek bar is read-only otherwise).
    fn can_seek(&self) -> bool { false }
    /// Duration, size, a poster. `path` has the file's real extension.
    fn probe(&self, _path: &Path, _class: MediaClass) -> MediaProbe { MediaProbe::default() }
}

#[derive(Clone)]
struct BackendGlobal(Arc<dyn MediaBackend>);
impl Global for BackendGlobal {}

/// Install the app's media backend (once, at start-up).
pub fn install_media_backend(cx: &mut App, backend: Arc<dyn MediaBackend>) { cx.set_global(BackendGlobal(backend)); }

/// The installed backend, if any.
pub fn media_backend(cx: &App) -> Option<Arc<dyn MediaBackend>> { cx.try_global::<BackendGlobal>().map(|g| g.0.clone()) }

/// What the chat knows about a media file after probing it.
#[derive(Clone, Debug)]
pub struct MediaMeta {
    /// The named copy (real extension) the backend probed and plays from.
    pub path: PathBuf,
    pub probe: MediaProbe,
    /// The decoded poster.
    pub poster: Option<Arc<RenderImage>>,
    /// Entries of a zip.
    pub entries: Option<u32>,
}

impl PartialEq for MediaMeta {
    fn eq(&self, o: &Self) -> bool { self.path == o.path && self.probe == o.probe && self.entries == o.entries }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MetaState {
    Loading,
    Ready(Arc<MediaMeta>),
    Failed(String),
}

// ───────────────────────────── derived bodies ─────────────────────────────

/// What a text-like file shows besides (or instead of) its plain text preview.
#[derive(Clone, Debug, PartialEq)]
pub enum RichBody {
    Markdown(Arc<MarkdownDoc>),
    Csv(Arc<CsvTable>),
    /// Valid JSON, re-indented and highlighted.
    Json(Arc<TextPreview>),
}

/// Build the derived body of a text-like attachment (on a background thread; nothing here touches the UI).
pub fn build_rich(class: MediaClass, name: &str, preview: &TextPreview) -> Option<RichBody> {
    match class {
        MediaClass::Markdown => Some(RichBody::Markdown(Arc::new(MarkdownDoc::parse(&preview.copy)))),
        MediaClass::Csv => view::parse_csv(&preview.copy, name).map(|t| RichBody::Csv(Arc::new(t))),
        MediaClass::Json if !preview.truncated => {
            let pretty = view::pretty_json(&preview.copy, view::PREVIEW_MAX_BYTES)?;
            Some(RichBody::Json(Arc::new(view::text_preview(pretty.as_bytes(), pretty.len() as u64, Some("json")))))
        }
        _ => None,
    }
}

// ───────────────────────────── named copies ─────────────────────────────

/// Where named copies live: `<data dir>/ui/open/<first 16 of the id>/<name>`.
fn open_dir(id: &att::AttachmentId) -> PathBuf { mlc_protocol::paths::ui_dir().join("open").join(&id.as_str()[..16]) }

/// The name a file gets: cleaned, no path parts, never empty, never starting with a dot.
pub fn safe_name(name: &str) -> String {
    let clean = att::clean_name(name, "attachment");
    let clean = clean.trim_start_matches('.').trim();
    if clean.is_empty() { "attachment".into() } else { clean.chars().take(120).collect() }
}

/// A copy (a hard link when the volumes allow, else a copy) of the stored file `src` under its real name, for the
/// system to open, reveal or inspect. Reuses an existing copy of the same size. Never overwrites anything else.
pub fn named_copy(src: &Path, id: &att::AttachmentId, name: &str) -> std::io::Result<PathBuf> {
    named_copy_in(&open_dir(id), src, name)
}

fn named_copy_in(dir: &Path, src: &Path, name: &str) -> std::io::Result<PathBuf> {
    let dest = dir.join(safe_name(name));
    let size = std::fs::metadata(src)?.len();
    if let Ok(m) = std::fs::symlink_metadata(&dest) {
        if m.is_file() && m.len() == size {
            return Ok(dest);
        }
        // A stale or foreign entry: only a plain file of ours is replaced.
        if m.is_file() || m.file_type().is_symlink() {
            std::fs::remove_file(&dest)?;
        } else {
            return Err(std::io::Error::other("a folder is in the way"));
        }
    }
    std::fs::create_dir_all(dir)?;
    if std::fs::hard_link(src, &dest).is_err() {
        std::fs::copy(src, &dest)?;
    }
    Ok(dest)
}

// ───────────────────────────── images ─────────────────────────────

/// The size an image of `w` x `h` shrinks to so that its long side is at most `max` (the same when it already is).
pub fn fit_long_side(w: u32, h: u32, max: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= max || w == 0 || h == 0 {
        return (w, h);
    }
    let scale = f64::from(max) / f64::from(long);
    (((f64::from(w) * scale).round() as u32).max(1), ((f64::from(h) * scale).round() as u32).max(1))
}

/// Box-filter `src` (tightly packed 4-byte pixels, `w` x `h`) down to `nw` x `nh`. Pixels are averaged per
/// channel, so premultiplied or straight alpha both stay what they were.
pub fn downscale_bgra(src: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let (w, h, nw, nh) = (w as usize, h as usize, nw as usize, nh as usize);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let y0 = y * h / nh;
        let y1 = ((y + 1) * h / nh).max(y0 + 1).min(h);
        for x in 0..nw {
            let x0 = x * w / nw;
            let x1 = ((x + 1) * w / nw).max(x0 + 1).min(w);
            let mut acc = [0u32; 4];
            for sy in y0..y1 {
                let row = &src[(sy * w + x0) * 4..(sy * w + x1) * 4];
                for px in row.chunks_exact(4) {
                    for (a, v) in acc.iter_mut().zip(px) {
                        *a += u32::from(*v);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (y * nw + x) * 4;
            for c in 0..4 {
                out[o + c] = (acc[c] / n) as u8;
            }
        }
    }
    out
}

/// `image` as a thumbnail: a still image over [`THUMB_MAX_SIDE`] is downscaled, anything else is returned as is.
/// Returns the image and the original pixel size.
pub fn shrink_image(image: Arc<RenderImage>) -> (Arc<RenderImage>, (u32, u32)) {
    let size = image.size(0);
    let (w, h) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    if image.frame_count() != 1 || w == 0 || h == 0 {
        return (image, (w, h));
    }
    let (nw, nh) = fit_long_side(w, h, THUMB_MAX_SIDE);
    if (nw, nh) == (w, h) {
        return (image, (w, h));
    }
    let Some(bytes) = image.as_bytes(0) else { return (image, (w, h)) };
    if bytes.len() != (w as usize) * (h as usize) * 4 {
        return (image, (w, h));
    }
    let pixels = downscale_bgra(bytes, w, h, nw, nh);
    match ImageFrame::from_bgra(nw, nh, pixels, std::time::Duration::ZERO) {
        Ok(frame) => (Arc::new(RenderImage::from_frames([frame])), (w, h)),
        Err(_) => (image, (w, h)),
    }
}

/// Decoded bytes of an image (BGRA, all frames).
pub fn image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count()).map(|i| image.size(i)).map(|s| s.width.0.max(0) as usize * s.height.0.max(0) as usize * 4).sum()
}

/// The clipboard format of an image attachment, for the formats the system clipboard takes.
pub fn clipboard_format(a: &Attachment) -> Option<gpui::ImageFormat> {
    let f = gpui::ImageFormat::from_mime_type(&a.mime)?;
    [gpui::ImageFormat::PNG, gpui::ImageFormat::JPEG, gpui::ImageFormat::GIF, gpui::ImageFormat::WEBP, gpui::ImageFormat::BMP, gpui::ImageFormat::TIFF]
        .contains(&f)
        .then_some(f)
}

// ───────────────────────────── drawing ─────────────────────────────

/// Pixels per character of the CSV table's monospace-ish cells.
const CSV_CH: f32 = 7.4;

/// Debug selectors of a CSV preview's viewport and of the table that pans in it (`VisualTestContext::debug_bounds`).
pub const CSV_SELECTOR: &str = "att-csv";
/// See [`CSV_SELECTOR`].
pub const CSV_CONTENT_SELECTOR: &str = "att-csv-table";

/// The table of a CSV preview: header, rows, right-aligned numbers; inside a capped scroll area.
pub fn csv_table(id: impl Into<gpui::ElementId>, t: &CsvTable, cx: &App) -> AnyElement {
    let th = cx.theme();
    let c = &th.colors;
    let widths: Vec<f32> = t.widths.iter().map(|w| (*w as f32).clamp(3., 28.) * CSV_CH + 18.).collect();
    let cell = |text: String, ix: usize, header: bool| {
        div()
            .flex_none()
            .w(px(widths[ix]))
            .px(px(8.))
            .py(px(3.))
            .truncate()
            .text_size(th.metrics.text_sm)
            .when(t.numeric[ix], |d| d.text_right())
            .when(header, |d| d.font_weight(gpui::FontWeight::SEMIBOLD).text_color(c.text))
            .when(!header, |d| d.text_color(c.text_muted))
            .child(text)
    };
    let header = div()
        .flex()
        .bg(c.elevated)
        .border_b_1()
        .border_color(c.border)
        .children(t.header.iter().enumerate().map(|(i, h)| cell(h.clone(), i, true)));
    let rows = t.rows.iter().enumerate().map(|(r, row)| {
        div()
            .flex()
            .when(r % 2 == 1, |d| d.bg(c.surface))
            .children(row.iter().enumerate().map(|(i, v)| cell(v.clone(), i, false)))
    });
    // Horizontal scroll only for wide tables; the vertical wheel belongs to the chat list. The table is a flex item that
    // keeps its natural width: as a plain block it was laid out as wide as the viewport, its columns stuck out of it and
    // there was nothing to scroll to.
    div()
        .flex()
        .scroll_x(id)
        .rounded(th.metrics.radius_sm)
        .border_1()
        .border_color(c.border)
        .bg(c.code_bg)
        .debug_selector(|| CSV_SELECTOR.into())
        .child(div().flex_none().flex().flex_col().min_w_full().debug_selector(|| CSV_CONTENT_SELECTOR.into()).child(header).children(rows))
        .into_any_element()
}

/// The footer line under a CSV table (`None` when the table is whole).
pub fn csv_footer(t: &CsvTable, file_truncated: bool) -> Option<SharedString> {
    let mut parts = Vec::new();
    if t.more_rows > 0 {
        parts.push(format!("{} more row{}", t.more_rows, if t.more_rows == 1 { "" } else { "s" }));
    }
    if t.hidden_cols > 0 {
        parts.push(format!("{} more column{}", t.hidden_cols, if t.hidden_cols == 1 { "" } else { "s" }));
    }
    if file_truncated {
        parts.push("the file continues past the preview".to_string());
    }
    (!parts.is_empty()).then(|| format!("{}; save the file to see all of it.", parts.join(", ")).into())
}

/// A small faint line.
pub fn faint(text: impl Into<SharedString>) -> AnyElement { Label::faint(text).small().into_any_element() }

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::attachment::AttachmentId;

    #[test]
    fn long_sides_fit() {
        assert_eq!(fit_long_side(4000, 2000, 1280), (1280, 640));
        assert_eq!(fit_long_side(100, 5000, 1280), (26, 1280));
        assert_eq!(fit_long_side(800, 600, 1280), (800, 600));
        assert_eq!(fit_long_side(1, 100_000, 1280), (1, 1280), "never below one pixel");
        assert_eq!(fit_long_side(0, 10, 5), (0, 10));
    }

    #[test]
    fn downscale_averages() {
        // 4x2: left half black, right half white; to 2x1 gives black, white.
        let mut src = Vec::new();
        for _ in 0..2 {
            for x in 0..4 {
                let v = if x < 2 { 0 } else { 255 };
                src.extend([v, v, v, 255]);
            }
        }
        assert_eq!(downscale_bgra(&src, 4, 2, 2, 1), [0, 0, 0, 255, 255, 255, 255, 255]);
        // Odd sizes never read out of range.
        let src = vec![10u8; 7 * 5 * 4];
        let out = downscale_bgra(&src, 7, 5, 3, 2);
        assert_eq!(out.len(), 3 * 2 * 4);
        assert!(out.iter().all(|v| *v == 10));
    }

    #[test]
    fn shrinking_keeps_small_and_animated_images() {
        let frame = |w, h| ImageFrame::from_bgra(w, h, vec![7; (w * h * 4) as usize], std::time::Duration::ZERO).unwrap();
        let small = Arc::new(RenderImage::from_frames([frame(64, 32)]));
        let (same, dims) = shrink_image(small.clone());
        assert!(Arc::ptr_eq(&same, &small) && dims == (64, 32));
        let big = Arc::new(RenderImage::from_frames([frame(2560, 1280)]));
        let (thumb, dims) = shrink_image(big);
        assert_eq!(dims, (2560, 1280));
        assert_eq!((thumb.size(0).width.0, thumb.size(0).height.0), (1280, 640));
        assert_eq!(thumb.as_bytes(0).unwrap().len(), 1280 * 640 * 4);
        let anim = Arc::new(RenderImage::from_frames([frame(2000, 10), frame(2000, 10)]));
        let (same, _) = shrink_image(anim.clone());
        assert!(Arc::ptr_eq(&same, &anim), "animations are not resampled");
        assert_eq!(image_bytes(&thumb), 1280 * 640 * 4);
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".hidden"), "hidden");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name("a/b\\c.mp3"), "c.mp3");
        assert!(safe_name(&"x".repeat(500)).len() <= 120);
    }

    #[test]
    fn named_copies_reuse_and_never_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("stored");
        std::fs::write(&src, b"hello world").unwrap();
        let out = dir.path().join("open").join("x");
        let p = named_copy_in(&out, &src, "greeting.txt").unwrap();
        assert_eq!(p, out.join("greeting.txt"));
        assert_eq!(std::fs::read(&p).unwrap(), b"hello world");
        // Same size: reused, not rewritten.
        assert_eq!(named_copy_in(&out, &src, "greeting.txt").unwrap(), p);
        // A symlink planted at the name is replaced, and its target is left alone.
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"keep").unwrap();
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(&secret, &p).unwrap();
        let p2 = named_copy_in(&out, &src, "greeting.txt").unwrap();
        assert_eq!(std::fs::read(&p2).unwrap(), b"hello world");
        assert_eq!(std::fs::read(&secret).unwrap(), b"keep");
        // A folder at the name is an error, not a deletion.
        std::fs::remove_file(&p2).unwrap();
        std::fs::create_dir(&p2).unwrap();
        assert!(named_copy_in(&out, &src, "greeting.txt").is_err());
        assert!(named_copy_in(&out, &dir.path().join("missing"), "a.txt").is_err());
        // Traversal in the name stays inside the folder.
        let p3 = named_copy_in(&out, &src, "../../escape.txt").unwrap();
        assert_eq!(p3, out.join("escape.txt"));
        let _ = AttachmentId::parse(&"a".repeat(64)).unwrap();
    }

    #[test]
    fn rich_bodies() {
        let md = view::text_preview(b"# Title\n\nsome *text*\n", 20, None);
        assert!(matches!(build_rich(MediaClass::Markdown, "a.md", &md), Some(RichBody::Markdown(_))));
        let csv = view::text_preview(b"a,b\n1,2\n", 8, None);
        let Some(RichBody::Csv(t)) = build_rich(MediaClass::Csv, "a.csv", &csv) else { panic!() };
        assert_eq!(t.rows, [["1", "2"]]);
        let js = view::text_preview(b"{\"a\":[1,2]}", 11, Some("json"));
        let Some(RichBody::Json(p)) = build_rich(MediaClass::Json, "a.json", &js) else { panic!() };
        assert!(p.text.contains("\n  \"a\": ["));
        // A cut JSON file is shown as the plain text it is.
        let cut = view::text_preview(b"{\"a\":[1,2", 1000, Some("json"));
        assert!(build_rich(MediaClass::Json, "a.json", &cut).is_none());
        assert!(build_rich(MediaClass::Code, "a.rs", &md).is_none());
    }

    #[test]
    fn csv_footers() {
        let t = view::parse_csv("a,b\n1,2\n", "a.csv").unwrap();
        assert_eq!(csv_footer(&t, false), None);
        assert!(csv_footer(&t, true).unwrap().contains("continues"));
        let mut t = t;
        t.more_rows = 1;
        t.hidden_cols = 3;
        assert_eq!(csv_footer(&t, false).unwrap(), "1 more row, 3 more columns; save the file to see all of it.");
    }
}
