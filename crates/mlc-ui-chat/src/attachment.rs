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

/// At most this much of a text attachment is read for its preview.
pub const PREVIEW_MAX_BYTES: usize = 256 * 1024;
/// At most this many lines of a text attachment are shown.
pub const PREVIEW_MAX_LINES: usize = 5000;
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
    /// Byte length of the first [`COLLAPSE_LINES`] lines of `text` (without
    /// the newline after the last one).
    pub head_end: usize,
    /// How many `spans` lie inside `text[..head_end]`.
    pub head_spans: usize,
    /// The file is longer than what is shown.
    pub truncated: bool,
}

impl TextPreview {
    /// Longer than [`COLLAPSE_LINES`]: shown collapsed until expanded.
    pub fn collapsible(&self) -> bool { self.lines > COLLAPSE_LINES }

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
    let text = clean.replace('\t', TAB);
    let lines = if text.is_empty() { 0 } else { text.matches('\n').count() + 1 };
    let spans: Vec<SyntaxSpan> = language.map(|l| highlight(&text, l)).unwrap_or_default();
    let head_end = text.match_indices('\n').nth(COLLAPSE_LINES - 1).map_or(text.len(), |(ix, _)| ix);
    let head_spans = spans.partition_point(|(r, _)| r.end <= head_end);
    TextPreview { text: text.into(), spans: spans.into(), copy: clean.into(), lines, head_end, head_spans, truncated }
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

/// Bytes [`image_size`] reads from the start of an image.
pub const IMAGE_HEAD_BYTES: usize = 128 * 1024;

/// Pixel size of a PNG, GIF, JPEG, WebP or BMP image from its first bytes
/// (without decoding it), so the preview box has the image's shape before the
/// image is loaded. `None` for other formats or a header past `head`.
pub fn image_size(head: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| head.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as u32);
    let le16 = |i: usize| head.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as u32);
    let be32 = |i: usize| head.get(i..i + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le24 = |i: usize| head.get(i..i + 3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]));
    let le32 = |i: usize| head.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let size = if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.get(12..16) == Some(&b"IHDR"[..]) {
        (be32(16)?, be32(20)?)
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        (le16(6)?, le16(8)?)
    } else if head.starts_with(b"BM") {
        (le32(18)?, le32(22).map(|h| (h as i32).unsigned_abs())?)
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(&b"WEBP"[..]) {
        match head.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let b = le32(21)?;
                ((b & 0x3fff) + 1, ((b >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        }
    } else if head.starts_with(&[0xFF, 0xD8]) {
        // Walk the JPEG segments to the first start-of-frame.
        let mut i = 2;
        loop {
            while head.get(i) == Some(&0xFF) && head.get(i + 1) == Some(&0xFF) {
                i += 1;
            }
            if head.get(i) != Some(&0xFF) {
                return None;
            }
            let marker = *head.get(i + 1)?;
            if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                break (be16(i + 7)?, be16(i + 5)?);
            }
            if matches!(marker, 0xD0..=0xD9 | 0x01) {
                i += 2;
                continue;
            }
            i += 2 + be16(i + 2)? as usize;
        }
    } else {
        return None;
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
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
    }

    #[test]
    fn image_sizes_from_headers() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_size(&png), Some((640, 480)));
        assert_eq!(image_size(b"GIF89a\x10\x00\x20\x00"), Some((16, 32)));
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0x00, 0x02, 0x00];
        assert_eq!(image_size(&jpeg), Some((512, 256)));
        assert_eq!(image_size(b"\x89PNG\r\n\x1a\n"), None, "cut header");
        assert_eq!(image_size(b"<svg"), None);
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
        };
        assert_eq!(message_raw_text(&m), "  hi @bob\n\n```rs\nfn x() {}\n```\n");
        m.parts.push(Part::Text { text: String::new() });
        m.parts.push(Part::Text { text: "more".into() });
        assert_eq!(message_raw_text(&m), "  hi @bob\n\n```rs\nfn x() {}\n```\n\nmore");
    }
}
