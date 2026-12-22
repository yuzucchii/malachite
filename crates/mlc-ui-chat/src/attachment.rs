//! How a message attachment renders (docs/specs/agentic-ui.md Part 5). Pure
//! functions; `chat/attachments.rs` draws what this decides. Agents' and
//! people's attachments go through the same functions.
//!
//! * [`effective_kind`] re-checks the carried kind against the mime type and
//!   the name ([`mlc_protocol::attachment::detect`]); any HTML signal or a
//!   disagreement makes it download-only.
//! * Images preview inline; text and code render highlighted, collapsed past
//!   [`COLLAPSE_LINES`]; PDFs, HTML and everything else are download links
//!   with a file-type icon (GPUI has no PDF renderer).
//! * Text shown in the UI is sanitized ([`sanitize`]: ANSI escape sequences,
//!   control and bidi-override characters removed) and bounded
//!   ([`PREVIEW_MAX_BYTES`], [`PREVIEW_MAX_LINES`]).

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use gpui::SharedString;
use mlc_protocol::attachment::{self as att, Attachment, AttachmentKind};
pub use mlc_protocol::attachment::COLLAPSE_LINES;
use mlc_ui_kit::{SyntaxSpan, highlight, icons};

mod rich;
pub use rich::*;

/// At most this much of a text attachment is read for its preview.
pub const PREVIEW_MAX_BYTES: usize = 256 * 1024;
/// At most this many lines of a text attachment are shown.
pub const PREVIEW_MAX_LINES: usize = 5000;
/// A collapsed text attachment shows at most this many bytes (besides at most
/// [`COLLAPSE_LINES`] lines), so one long line (minified JSON or JS) collapses too.
pub const COLLAPSE_BYTES: usize = 6 * 1024;
/// Lines longer than this are cut for display (with `…`); "Copy" and "Save…"
/// keep them whole.
pub const MAX_LINE_BYTES: usize = 2000;
/// Tabs are shown as this many spaces.
const TAB: &str = "    ";

/// The kind an attachment renders as. The carried kind is checked again
/// against its mime type and name: HTML by any signal is `Html` (download
/// only), and if the two disagree the attachment is offered as a download
/// (`Binary`) rather than rendered.
pub fn effective_kind(a: &Attachment) -> AttachmentKind {
    let detected = att::detect(Some(&a.mime), &a.name);
    if a.kind == AttachmentKind::Html || detected == AttachmentKind::Html {
        AttachmentKind::Html
    } else if a.kind == detected {
        a.kind
    } else {
        AttachmentKind::Binary
    }
}

/// Whether the chat renders the attachment's content (images and text). PDFs
/// are not: GPUI has no PDF renderer, so they are download links.
pub fn renders_content(kind: AttachmentKind) -> bool { matches!(kind, AttachmentKind::Image | AttachmentKind::Text) }

/// Icon and short type label of a download link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileType {
    pub glyph: &'static str,
    /// `PDF`, `ZIP`, `HTML`, … (`FILE` without an extension).
    pub label: String,
}

fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() && !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()) => {
            e.to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

/// The file-type icon and label of an attachment.
pub fn file_type(a: &Attachment) -> FileType {
    let ext = extension(&a.name);
    let mime = a.mime.to_ascii_lowercase();
    let glyph = match effective_kind(a) {
        AttachmentKind::Image => icons::IMAGE,
        AttachmentKind::Text => icons::CODE,
        AttachmentKind::Pdf => icons::DOCUMENT,
        AttachmentKind::Html => icons::CODE,
        AttachmentKind::Binary => match ext.as_str() {
            "zip" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" | "tar" | "dmg" | "jar" => icons::ARCHIVE,
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "aiff" => icons::AUDIO,
            "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => icons::VIDEO,
            "exe" | "app" | "bin" | "so" | "dylib" | "dll" | "o" | "a" | "wasm" | "pkg" | "msi" | "deb" | "rpm" => icons::PROGRAM,
            "doc" | "docx" | "odt" | "rtf" | "pages" | "xls" | "xlsx" | "ods" | "numbers" | "ppt" | "pptx" | "key" | "epub" => {
                icons::DOCUMENT
            }
            _ if mime.starts_with("audio/") => icons::AUDIO,
            _ if mime.starts_with("video/") => icons::VIDEO,
            _ if mime.starts_with("image/") => icons::IMAGE,
            _ => icons::FILE,
        },
    };
    let label = if ext.is_empty() {
        match effective_kind(a) {
            AttachmentKind::Pdf => "PDF".into(),
            AttachmentKind::Html => "HTML".into(),
            AttachmentKind::Image => mime.strip_prefix("image/").map(|s| s.split('+').next().unwrap_or(s).to_ascii_uppercase()).unwrap_or_else(|| "IMAGE".into()),
            _ => "FILE".into(),
        }
    } else {
        ext.to_ascii_uppercase()
    };
    FileType { glyph, label }
}

/// Remove ANSI escape sequences: CSI (`ESC [ … final`, also the one-byte
/// `\u{9b}` form), OSC (`ESC ] … BEL` or `ESC \`), DCS / PM / APC / SOS strings
/// and two-character escapes. A dangling `ESC` is dropped.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let csi = match c {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    true
                }
                Some(']' | 'P' | '^' | '_' | 'X') => {
                    chars.next();
                    // String sequence: up to BEL or ST (`ESC \`).
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || c == '\u{9c}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                Some(_) => {
                    chars.next();
                    continue;
                }
                None => continue,
            },
            '\u{9b}' => true,
            _ => {
                out.push(c);
                continue;
            }
        };
        if csi {
            // Parameters and intermediates, then one final byte (0x40–0x7E).
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) || !(' '..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

/// Text safe to render: no ANSI sequences, no control characters other than
/// newline and tab, no bidirectional overrides.
pub fn sanitize(s: &str) -> String { att::sanitize_text(&strip_ansi(s)) }

/// The rendered preview of a text attachment.
#[derive(Clone, Debug, PartialEq)]
pub struct TextPreview {
    /// Sanitized text with tabs expanded, at most [`PREVIEW_MAX_LINES`] lines.
    pub text: SharedString,
    /// Highlighting spans over `text` (empty for unknown languages).
    pub spans: Arc<[SyntaxSpan]>,
    /// Sanitized text as in the file (tabs kept): what "Copy" copies.
    pub copy: SharedString,
    /// Lines in `text`.
    pub lines: usize,
    /// Byte length of what shows collapsed: the first [`COLLAPSE_LINES`]
    /// lines of `text` (without the newline after the last one), cut further
    /// to at most [`COLLAPSE_BYTES`] (at a line end when there is one).
    pub head_end: usize,
    /// How many `spans` lie inside `text[..head_end]`.
    pub head_spans: usize,
    /// The file is longer than what is shown.
    pub truncated: bool,
    /// Some lines are longer than [`MAX_LINE_BYTES`] and shown cut.
    pub cut_lines: bool,
}

impl TextPreview {
    /// More than what shows collapsed (over [`COLLAPSE_LINES`] lines or
    /// [`COLLAPSE_BYTES`]): shown collapsed until expanded.
    pub fn collapsible(&self) -> bool { self.head_end < self.text.len() }

    /// What a collapsed preview hides: `"60 more lines"`, or its size when
    /// the head ends inside a line (`"12 KB more"`).
    pub fn hidden(&self) -> String {
        let head_lines = if self.head_end == 0 { 0 } else { self.text[..self.head_end].matches('\n').count() + 1 };
        let ends_on_line = self.text[self.head_end..].starts_with('\n');
        if ends_on_line && self.lines > head_lines {
            let n = self.lines - head_lines;
            format!("{n} more line{}", if n == 1 { "" } else { "s" })
        } else {
            format!("{} more", mlc_protocol::attachment::human_size((self.text.len() - self.head_end) as u64))
        }
    }

    /// Text and spans to show (`collapsed` = only the head).
    pub fn shown(&self, collapsed: bool) -> (&str, &[SyntaxSpan]) {
        if collapsed && self.collapsible() {
            (&self.text[..self.head_end], &self.spans[..self.head_spans])
        } else {
            (&self.text, &self.spans)
        }
    }

    /// [`Self::shown`] as shared values (the whole text is not copied).
    pub fn shown_shared(&self, collapsed: bool) -> (SharedString, Arc<[SyntaxSpan]>) {
        if collapsed && self.collapsible() {
            (SharedString::from(&self.text[..self.head_end]), self.spans[..self.head_spans].into())
        } else {
            (self.text.clone(), self.spans.clone())
        }
    }
}

/// Build the preview from the first bytes of a file of `file_size` bytes.
pub fn text_preview(head: &[u8], file_size: u64, language: Option<&str>) -> TextPreview {
    let mut truncated = (head.len() as u64) < file_size;
    let decoded = String::from_utf8_lossy(head);
    let mut clean = sanitize(&decoded);
    if truncated {
        // Don't end on a partial line (or a cut character).
        if let Some(p) = clean.rfind('\n') {
            clean.truncate(p);
        }
    }
    // Bound the line count.
    if let Some((ix, _)) = clean.match_indices('\n').nth(PREVIEW_MAX_LINES - 1) {
        clean.truncate(ix);
        truncated = true;
    }
    let clean = clean.strip_suffix('\n').map(str::to_string).unwrap_or(clean);
    let (text, cut_lines) = cut_long_lines(&clean.replace('\t', TAB));
    let lines = if text.is_empty() { 0 } else { text.matches('\n').count() + 1 };
    let spans: Vec<SyntaxSpan> = language.map(|l| highlight(&text, l)).unwrap_or_default();
    let mut head_end = text.match_indices('\n').nth(COLLAPSE_LINES - 1).map_or(text.len(), |(ix, _)| ix);
    if head_end > COLLAPSE_BYTES {
        let mut cut = COLLAPSE_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        head_end = match text[..cut].rfind('\n') {
            Some(nl) if nl > 0 => nl,
            _ => cut,
        };
    }
    let head_spans = spans.partition_point(|(r, _)| r.end <= head_end);
    TextPreview { text: text.into(), spans: spans.into(), copy: clean.into(), lines, head_end, head_spans, truncated, cut_lines }
}

/// `text` with every line longer than [`MAX_LINE_BYTES`] cut (at a character
/// boundary) and ended with ` …`; whether any was.
fn cut_long_lines(text: &str) -> (String, bool) {
    if !text.split('\n').any(|l| l.len() > MAX_LINE_BYTES) {
        return (text.to_string(), false);
    }
    let mut out = String::with_capacity(text.len().min(PREVIEW_MAX_BYTES));
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if line.len() > MAX_LINE_BYTES {
            let mut cut = MAX_LINE_BYTES;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            out.push_str(&line[..cut]);
            out.push_str(" …");
        } else {
            out.push_str(line);
        }
    }
    (out, true)
}

/// Read the preview of the stored file at `path` (at most [`PREVIEW_MAX_BYTES`]).
pub fn read_text_preview(path: &Path, language: Option<&str>) -> std::io::Result<TextPreview> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut head = Vec::with_capacity(PREVIEW_MAX_BYTES.min(size as usize));
    file.take(PREVIEW_MAX_BYTES as u64).read_to_end(&mut head)?;
    Ok(text_preview(&head, size, language))
}

/// Raw text of a message as typed or written: its text parts, in order,
/// joined by a newline (empty parts skipped). What "Copy message" copies.
pub fn message_raw_text(m: &mlc_protocol::Message) -> String {
    let texts: Vec<&str> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            mlc_protocol::Part::Text { text } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    texts.join("\n")
}

/// What "Copy message" copies for a message with attachments but no text:
/// the attachments' names, one per line (empty for other messages, which
/// copy their text, [`message_raw_text`]).
pub fn attachment_only_copy_text(m: &mlc_protocol::Message) -> String {
    if !message_raw_text(m).is_empty() {
        return String::new();
    }
    let names: Vec<String> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            mlc_protocol::Part::Attachment { attachment } => Some(display_name(attachment)),
            _ => None,
        })
        .collect();
    names.join("\n")
}

/// The size to draw an image of `natural` pixels in at most `max` (never
/// larger than the image, at least 16 px a side); `max` when the size is unknown.
pub fn fit_image(natural: Option<(u32, u32)>, max: (f32, f32)) -> (f32, f32) {
    let Some((w, h)) = natural else { return max };
    let (w, h) = (w as f32, h as f32);
    let scale = (max.0 / w).min(max.1 / h).min(1.0);
    ((w * scale).max(16.0), (h * scale).max(16.0))
}

/// The name shown for an attachment (cleaned again: it may come from an agent).
pub fn display_name(a: &Attachment) -> String { att::clean_name(&a.name, "attachment") }

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::attachment::AttachmentId;

    fn att(name: &str, mime: &str, kind: AttachmentKind) -> Attachment {
        Attachment { id: AttachmentId::parse(&"a".repeat(64)).unwrap(), name: name.into(), size: 10, mime: mime.into(), kind, language: None }
    }

    #[test]
    fn kinds_are_checked_again() {
        assert_eq!(effective_kind(&att("a.png", "image/png", AttachmentKind::Image)), AttachmentKind::Image);
        assert_eq!(effective_kind(&att("main.rs", "text/plain", AttachmentKind::Text)), AttachmentKind::Text);
        assert_eq!(effective_kind(&att("p.pdf", "application/pdf", AttachmentKind::Pdf)), AttachmentKind::Pdf);
        // HTML by name or mime, whatever the carried kind says.
        assert_eq!(effective_kind(&att("page.html", "text/plain", AttachmentKind::Text)), AttachmentKind::Html);
        assert_eq!(effective_kind(&att("notes.txt", "text/html", AttachmentKind::Text)), AttachmentKind::Html);
        assert_eq!(effective_kind(&att("x", "application/xhtml+xml", AttachmentKind::Image)), AttachmentKind::Html);
        // Disagreement → download.
        assert_eq!(effective_kind(&att("a.exe", "application/octet-stream", AttachmentKind::Image)), AttachmentKind::Binary);
        assert!(!renders_content(AttachmentKind::Pdf) && !renders_content(AttachmentKind::Html) && !renders_content(AttachmentKind::Binary));
    }

    #[test]
    fn file_types() {
        assert_eq!(file_type(&att("a.zip", "application/zip", AttachmentKind::Binary)), FileType { glyph: icons::ARCHIVE, label: "ZIP".into() });
        assert_eq!(file_type(&att("paper.pdf", "application/pdf", AttachmentKind::Pdf)).label, "PDF");
        assert_eq!(file_type(&att("page.html", "text/html", AttachmentKind::Html)).label, "HTML");
        assert_eq!(file_type(&att("blob", "application/octet-stream", AttachmentKind::Binary)), FileType { glyph: icons::FILE, label: "FILE".into() });
        assert_eq!(file_type(&att("song.mp3", "audio/mpeg", AttachmentKind::Binary)).glyph, icons::AUDIO);
    }

    #[test]
    fn sanitizes_ansi_and_controls() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_ansi("a\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\b"), "alinkb");
        assert_eq!(strip_ansi("x\u{9b}2Jy"), "xy");
        assert_eq!(strip_ansi("tail\u{1b}"), "tail");
        assert_eq!(sanitize("ok\u{1b}[1;32m\u{202E}evil\u{7}\r\n\tdone"), "okevil\n\tdone");
        assert_eq!(sanitize("日本語 ✓"), "日本語 ✓");
    }

    #[test]
    fn previews_are_bounded_highlighted_and_collapsible() {
        let code: String = (0..100).map(|i| format!("let x{i} = {i};\n")).collect();
        let p = text_preview(code.as_bytes(), code.len() as u64, Some("rust"));
        assert_eq!(p.lines, 100);
        assert!(p.collapsible() && !p.truncated);
        let (head, head_spans) = p.shown(true);
        assert_eq!(head.lines().count(), COLLAPSE_LINES);
        assert!(head.ends_with("let x39 = 39;"));
        assert!(!head_spans.is_empty() && head_spans.iter().all(|(r, _)| r.end <= head.len()));
        assert_eq!(p.shown(false).0.lines().count(), 100);
        assert_eq!(&*p.copy, code.trim_end());

        // Tabs are expanded for display only.
        let p = text_preview(b"\tfn a() {}", 10, Some("rust"));
        assert_eq!(&*p.text, "    fn a() {}");
        assert_eq!(&*p.copy, "\tfn a() {}");
        assert_eq!(&p.text[p.spans[0].0.clone()], "fn");

        // A cut file ends at the last whole line.
        let p = text_preview(b"one\ntwo\nthr", 1000, None);
        assert!(p.truncated);
        assert_eq!(&*p.text, "one\ntwo");

        // Line cap.
        let many = "x\n".repeat(PREVIEW_MAX_LINES + 10);
        let p = text_preview(many.as_bytes(), many.len() as u64, None);
        assert!(p.truncated);
        assert_eq!(p.lines, PREVIEW_MAX_LINES);
        assert_eq!(p.hidden(), format!("{} more lines", PREVIEW_MAX_LINES - COLLAPSE_LINES));
    }

    #[test]
    fn one_long_line_collapses_and_is_cut() {
        // Minified JSON: 200 KiB on one line.
        let json = format!("{{\"data\":[{}0]}}", "1234567,".repeat(200 * 1024 / 8));
        let p = text_preview(json.as_bytes(), json.len() as u64, Some("json"));
        assert_eq!(p.lines, 1);
        // Shown cut, collapsed or not: never the whole 200 KiB.
        for collapsed in [true, false] {
            let shown = p.shown(collapsed).0;
            assert!(shown.len() <= MAX_LINE_BYTES + 4 && shown.ends_with(" …") && p.cut_lines, "{} bytes shown", shown.len());
        }
        assert_eq!(&*p.copy, json, "Copy keeps the whole line");
        assert!(p.spans.iter().all(|(r, _)| r.end <= p.text.len()));

        // A few long lines are over the collapsed size: collapsed to it.
        let lines = format!("{json}\n").repeat(5);
        let p = text_preview(lines.as_bytes(), lines.len() as u64, Some("json"));
        assert_eq!(p.lines, 5);
        assert!(p.collapsible(), "few lines, but long ones, still collapse");
        let head = p.shown(true).0;
        assert!(head.len() <= COLLAPSE_BYTES && head.lines().count() < 5, "{} bytes", head.len());
        assert!(p.hidden().ends_with("more line") || p.hidden().ends_with("more lines"), "{}", p.hidden());

        // Many medium lines: the head is cut at a line end within the byte cap.
        let wide: String = (0..30).map(|i| format!("{i:04} {}\n", "y".repeat(500))).collect();
        let p = text_preview(wide.as_bytes(), wide.len() as u64, None);
        assert!(p.collapsible() && !p.cut_lines);
        let head = p.shown(true).0;
        assert!(head.len() <= COLLAPSE_BYTES && head.ends_with('y') && p.text[head.len()..].starts_with('\n'));
        assert_eq!(p.hidden(), format!("{} more lines", 30 - head.lines().count()));

        // A multi-byte character at the cut stays whole.
        let wide = "é".repeat(MAX_LINE_BYTES);
        let p = text_preview(wide.as_bytes(), wide.len() as u64, None);
        assert!(p.text.ends_with("é …") && p.text.is_char_boundary(p.head_end));

        // Short text is not collapsible.
        let p = text_preview(b"short", 5, None);
        assert!(!p.collapsible() && !p.cut_lines);
    }

    #[test]
    fn image_fits() {
        assert_eq!(fit_image(Some((640, 480)), (320., 240.)), (320., 240.));
        assert_eq!(fit_image(Some((100, 50)), (320., 240.)), (100., 50.), "never enlarged");
        assert_eq!(fit_image(Some((4000, 10)), (320., 240.)), (320., 16.));
        assert_eq!(fit_image(None, (320., 240.)), (320., 240.));
    }

    #[test]
    fn raw_text_is_exact() {
        use mlc_protocol::*;
        let mut m = Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author: Author::Human,
            created_ms: 0,
            status: MessageStatus::Complete,
            parts: vec![Part::Text { text: "  hi @bob\n\n```rs\nfn x() {}\n```\n".into() }],
            place: Default::default(),
        };
        assert_eq!(message_raw_text(&m), "  hi @bob\n\n```rs\nfn x() {}\n```\n");
        m.parts.push(Part::Text { text: String::new() });
        m.parts.push(Part::Text { text: "more".into() });
        assert_eq!(message_raw_text(&m), "  hi @bob\n\n```rs\nfn x() {}\n```\n\nmore");
    }
}
