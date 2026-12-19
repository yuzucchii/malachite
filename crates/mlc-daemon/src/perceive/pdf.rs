//! PDFs through PDFKit (capabilities.md §5): page count, text per page, page images for scanned documents.
//!
//! One fixed JavaScript-for-Automation script ([`SCRIPT`]) runs with `osascript -l JavaScript -e`; what it works on
//! comes in as arguments (mode, the PDF's path, the result file, page range, limits), never as script text. It
//! writes its answer as JSON to a file of the call's scratch folder, so nothing a login shell prints can get in the
//! way. The agents' Seatbelt profile refuses `osascript`; it runs in the narrower profile of
//! `Runner::run_narrow` instead (no network, no Apple Events, no other programs, writes only to the scratch folder).

use super::image::{prepare_image, PreparedImage};
use super::{input_file, shown_name, PerceiveError, Runner, MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS, OSASCRIPT};
use serde::Deserialize;
use std::path::Path;

/// Largest PDF read.
pub const MAX_PDF_BYTES: u64 = mlc_protocol::media::HARD_MAX_BYTES;
/// Pages rendered by one [`render_pages`] call (one request carries at most 8 media items).
pub const MAX_RENDER_PAGES: u32 = 8;
/// A document whose pages carry fewer characters than this on average is a scan: its pages need eyes, not text.
pub const SCANNED_CHARS_PER_PAGE: usize = 20;
/// Largest result file the script may write (text is capped by the caller's `max_chars` before this).
const MAX_RESULT_BYTES: u64 = 64 * 1024 * 1024;
/// The smallest edge a page is rendered at.
const MIN_RENDER_EDGE: u32 = 256;
/// Largest page image read back (a page inside the pixel limit is far smaller).
const MAX_PAGE_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// The script. `run(argv)`: `argv[0]` mode (`count`, `text`, `render`), `[1]` the PDF, `[2]` the result file; then
/// `text`: first page, last page, most characters; `render`: first page, last page, longest edge, most pixels (pages
/// go to `page-<n>.png` next to the result file). Answers `{pages}`, `{pages, cut, text: [[n, text]…]}`, `{pages, rendered: [n…]}` or
/// `{error}`. Text is cut on a UTF-16 boundary and lone surrogates become U+FFFD (so the JSON always parses).
pub const SCRIPT: &str = r#"ObjC.import('Foundation');
ObjC.import('PDFKit');
ObjC.import('AppKit');
function done(out, value) {
  var s = $(JSON.stringify(value));
  if (!s.writeToFileAtomicallyEncodingError(out, false, $.NSUTF8StringEncoding, $())) throw new Error('cannot write the result');
  return 'ok';
}
function clean(t) {
  return t.replace(/[\ud800-\udbff][\udc00-\udfff]|[\ud800-\udfff]/g, function (m) { return m.length === 2 ? m : '\ufffd'; });
}
function run(argv) {
  var mode = argv[0], out = argv[2];
  var doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[1]));
  if (doc.isNil()) return done(out, {error: 'unreadable'});
  if (doc.isLocked) return done(out, {error: 'locked'});
  var n = Number(doc.pageCount);
  if (mode === 'count') return done(out, {pages: n});
  var first = Math.max(1, parseInt(argv[3], 10) || 1);
  var last = Math.min(n, parseInt(argv[4], 10) || n);
  if (mode === 'text') {
    var max = Math.max(0, parseInt(argv[5], 10) || 0), used = 0, text = [], cut = false;
    for (var i = first; i <= last; i++) {
      var p = doc.pageAtIndex(i - 1);
      var t = p.isNil() ? '' : ObjC.unwrap(p.string);
      t = typeof t === 'string' ? clean(t) : '';
      if (used + t.length > max) {
        t = t.slice(0, Math.max(0, max - used));
        if (/[\ud800-\udbff]$/.test(t)) t = t.slice(0, -1);
        cut = true;
      }
      used += t.length;
      text.push([i, t]);
      if (cut) break;
    }
    return done(out, {pages: n, cut: cut, text: text});
  }
  if (mode === 'render') {
    var edge = parseInt(argv[5], 10), most = parseInt(argv[6], 10), dir = out.replace(/\/[^\/]*$/, ''), made = [];
    for (var j = first; j <= last; j++) {
      var pg = doc.pageAtIndex(j - 1);
      if (pg.isNil()) continue;
      var b = pg.boundsForBox($.kPDFDisplayBoxCropBox);
      var w = Number(b.size.width), h = Number(b.size.height);
      if (Number(pg.rotation) % 180 !== 0) { var x = w; w = h; h = x; }
      if (!(w > 0 && h > 0)) continue;
      var s = Math.min(edge / Math.max(w, h), Math.sqrt(most / (w * h)));
      var img = pg.thumbnailOfSizeForBox($.NSMakeSize(Math.max(1, Math.floor(w * s)), Math.max(1, Math.floor(h * s))), $.kPDFDisplayBoxCropBox);
      var rep = $.NSBitmapImageRep.imageRepWithData(img.TIFFRepresentation);
      var png = rep.isNil() ? rep : rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
      if (png.isNil() || !png.writeToFileAtomically(dir + '/page-' + j + '.png', false)) return done(out, {error: 'render', page: j});
      made.push(j);
    }
    return done(out, {pages: n, rendered: made});
  }
  return done(out, {error: 'mode'});
}
"#;

/// The text of some pages of a PDF.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PdfText {
    /// Pages in the whole document.
    pub page_count: u32,
    /// `(page number from 1, its text)` for each page read, in order. Untrusted content.
    pub pages: Vec<(u32, String)>,
    /// The text reached `max_chars`: the last page listed is cut and later pages were not read.
    pub truncated: bool,
}

impl PdfText {
    /// See [`is_scanned`].
    pub fn is_scanned(&self) -> bool { is_scanned(&self.pages) }

    /// Characters of text read.
    pub fn chars(&self) -> usize { self.pages.iter().map(|(_, t)| t.chars().count()).sum() }

    /// The pages as one text, each after a `--- page N ---` line.
    pub fn joined(&self) -> String {
        let mut out = String::new();
        for (n, t) in &self.pages {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("--- page {n} ---\n"));
            out.push_str(t.trim_end());
            out.push('\n');
        }
        out
    }
}

/// A scan (images of pages, no text layer): fewer than [`SCANNED_CHARS_PER_PAGE`] visible characters per page on
/// average. No pages is not a scan.
pub fn is_scanned(pages: &[(u32, String)]) -> bool {
    if pages.is_empty() {
        return false;
    }
    let visible: usize = pages.iter().map(|(_, t)| t.chars().filter(|c| !c.is_whitespace()).count()).sum();
    visible < SCANNED_CHARS_PER_PAGE * pages.len()
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    pages: u32,
    #[serde(default)]
    cut: bool,
    #[serde(default)]
    text: Vec<(u32, String)>,
    #[serde(default)]
    rendered: Vec<u32>,
}

/// Check the file and run the script in a fresh scratch folder; the answer, its folder (holding rendered pages).
async fn ask(run: &Runner, path: &Path, mode: &str, rest: &[String]) -> Result<(Answer, super::Scratch), PerceiveError> {
    let shown = shown_name(path);
    let real = input_file(path, &shown, MAX_PDF_BYTES, false)?;
    let head = super::head_of(&real, 1024).map_err(|e| PerceiveError::Input(format!("{shown} cannot be opened: {e}")))?;
    if !head.windows(5).any(|w| w == b"%PDF-") {
        return Err(PerceiveError::Input(format!("{shown} is not a PDF (its content does not start like one)")));
    }
    let dir = run.scratch()?;
    let out = dir.file("answer.json");
    let mut args: Vec<String> = vec!["-l".into(), "JavaScript".into(), "-e".into(), SCRIPT.into(), mode.into(), real.to_string_lossy().into_owned(), out.to_string_lossy().into_owned()];
    args.extend(rest.iter().cloned());
    run.run_narrow("osascript", Path::new(OSASCRIPT), &args, &dir).await?;
    let bytes = dir.read("osascript", "answer.json", MAX_RESULT_BYTES).await?;
    let answer: Answer = serde_json::from_slice(&bytes).map_err(|e| PerceiveError::Failed { tool: "osascript", message: format!("PDFKit gave an answer Malachite cannot read ({e})") })?;
    match answer.error.as_deref() {
        None => Ok((answer, dir)),
        Some("unreadable") => Err(PerceiveError::Input(format!("{shown} could not be opened as a PDF: it is damaged or not a PDF"))),
        Some("locked") => Err(PerceiveError::Input(format!("{shown} is password-protected. Ask for an unlocked copy"))),
        Some("render") => Err(PerceiveError::Failed { tool: "osascript", message: "PDFKit could not draw a page as an image".into() }),
        Some(e) => Err(PerceiveError::Failed { tool: "osascript", message: format!("PDFKit answered `{}`", e.chars().take(40).collect::<String>()) }),
    }
}

/// `pages` checked against the document: 1-based, inclusive, first ≤ last; the end is clamped to the last page.
fn check_range(shown: &str, pages: (u32, u32), count: u32) -> Result<(u32, u32), PerceiveError> {
    let (a, b) = pages;
    if a == 0 || b < a {
        return Err(PerceiveError::Input(format!("pages {a}-{b} is not a page range: give the first and last page, counting from 1")));
    }
    if a > count {
        let s = if count == 1 { "" } else { "s" };
        return Err(PerceiveError::Input(format!("{shown} has {count} page{s}; page {a} does not exist")));
    }
    Ok((a, b.min(count)))
}

/// How many pages the PDF at `path` has.
pub async fn page_count(run: &Runner, path: &Path) -> Result<u32, PerceiveError> { Ok(ask(run, path, "count", &[]).await?.0.pages) }

/// The text of `pages` (1-based, inclusive; `None` = all), at most `max_chars` characters in total, with page
/// numbers. A range that starts past the end is refused; one that ends past it is clamped.
pub async fn pdf_text(run: &Runner, path: &Path, pages: Option<(u32, u32)>, max_chars: usize) -> Result<PdfText, PerceiveError> {
    let shown = shown_name(path);
    if let Some((a, b)) = pages {
        check_range(&shown, (a, b), u32::MAX)?;
    }
    let (first, last) = pages.unwrap_or((1, u32::MAX));
    let (answer, _dir) = ask(run, path, "text", &[first.to_string(), last.to_string(), max_chars.to_string()]).await?;
    if answer.pages > 0 {
        check_range(&shown, (first, last), answer.pages)?;
    }
    let mut left = max_chars;
    let mut truncated = answer.cut;
    let mut out = Vec::with_capacity(answer.text.len());
    for (n, t) in answer.text {
        // JavaScript counts UTF-16 units: hold the cap in characters too, and clean what PDFKit returned.
        let mut t = super::clean_text(t.as_bytes());
        if super::cap_chars(&mut t, left) {
            truncated = true;
        }
        left -= t.chars().count();
        out.push((n, t));
        if truncated {
            break;
        }
    }
    Ok(PdfText { page_count: answer.pages, pages: out, truncated })
}

/// Draw `pages` (1-based, inclusive, at most [`MAX_RENDER_PAGES`] from the first; the end is clamped to the
/// document) as images inside the model input limits, longest edge at most `max_edge` (clamped to 256..=1568).
/// Pages come back as PNG, or JPEG when a PNG would be over the byte limit. Meant for scanned documents, whose text
/// is empty.
pub async fn render_pages(run: &Runner, path: &Path, pages: (u32, u32), max_edge: u32) -> Result<Vec<(u32, PreparedImage)>, PerceiveError> {
    let shown = shown_name(path);
    let (first, last) = check_range(&shown, pages, u32::MAX)?;
    let last = last.min(first.saturating_add(MAX_RENDER_PAGES - 1));
    let edge = max_edge.clamp(MIN_RENDER_EDGE, MAX_INPUT_IMAGE_EDGE);
    let rest = [first.to_string(), last.to_string(), edge.to_string(), MAX_INPUT_IMAGE_PIXELS.to_string()];
    let (answer, dir) = ask(run, path, "render", &rest).await?;
    check_range(&shown, (first, last), answer.pages)?;
    let mut out = Vec::with_capacity(answer.rendered.len());
    for n in answer.rendered {
        let name = format!("page-{n}.png");
        let data = dir.read("osascript", &name, MAX_PAGE_IMAGE_BYTES).await?;
        // Inside the limits already (no tool runs); a page too large for PNG becomes a JPEG.
        let img = prepare_image(run, data, &name).await?;
        out.push((n, img));
    }
    if out.is_empty() {
        return Err(PerceiveError::Failed { tool: "osascript", message: format!("PDFKit drew none of pages {first}-{} of {shown}", last.min(answer.pages)) });
    }
    Ok(out)
}
