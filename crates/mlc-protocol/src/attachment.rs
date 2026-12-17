//! File attachments (docs/specs/agentic-ui.md, Part 5).
//!
//! * A person picks a file (attach button, drag-and-drop) or pastes one; the UI
//!   sends `Request::AddAttachment` with a path or the pasted bytes. mlcd checks
//!   the size against [`MAX_BYTES_SETTING`] (default [`DEFAULT_MAX_BYTES`]),
//!   hashes the name and content together (BLAKE3, hex = [`AttachmentId`]) and
//!   copies the content to [`crate::paths::attachment_path`]. It answers the
//!   [`Attachment`]. One id always means one name and one content, so the id
//!   alone (what `PostMessage` carries) tells how the file renders.
//! * The message then carries it as a `Part::Attachment` (posted with
//!   `Request::PostMessage { attachments }`). Agents' attachments use the same
//!   part, so both render the same way.
//! * `Request::ReadAttachment` answers the stored file's path (same machine)
//!   for rendering or saving.
//! * [`detect`] picks the [`AttachmentKind`] from mime type, file name and the
//!   first bytes. Any HTML signal makes it `Html`, which is download-only.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Setting key (`SetSetting`) of the maximum attachment size. Value: a JSON number of bytes.
pub const MAX_BYTES_SETTING: &str = "attachments.max_bytes";
/// Default maximum attachment size: 25 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Text attachments longer than this many lines render collapsed.
pub const COLLAPSE_LINES: usize = 40;

/// Id of a stored attachment: lowercase hex BLAKE3 (64 chars) of its name and
/// content, so the same bytes under another name are another attachment.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AttachmentId(String);

impl AttachmentId {
    /// Accepts 64 lowercase hex characters only, so an id is always safe as a file name.
    pub fn parse(s: &str) -> Option<AttachmentId> {
        (s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then(|| AttachmentId(s.to_string()))
    }
    pub fn as_str(&self) -> &str { &self.0 }
}

impl TryFrom<String> for AttachmentId {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> { AttachmentId::parse(&s).ok_or_else(|| format!("`{s}` is not an attachment id")) }
}

impl From<AttachmentId> for String {
    fn from(id: AttachmentId) -> String { id.0 }
}

impl fmt::Display for AttachmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}

impl fmt::Debug for AttachmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "att_{}", &self.0[..12]) }
}

/// How an attachment renders in chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    /// Inline preview, click to expand.
    Image,
    /// Text or code: highlighted block, collapsed past [`COLLAPSE_LINES`].
    Text,
    /// Preview if the renderer can, else a download link.
    Pdf,
    /// Never rendered: download only.
    Html,
    /// Download link with a file-type icon.
    Binary,
}

impl AttachmentKind {
    /// False for `Html` and `Binary`: those only offer a download.
    pub fn renders_inline(self) -> bool { matches!(self, AttachmentKind::Image | AttachmentKind::Text | AttachmentKind::Pdf) }
}

/// An attachment as carried by a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: AttachmentId,
    /// File name as given (no directories).
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub kind: AttachmentKind,
    /// Highlighting language for `Text` ([`language_for`]).
    #[serde(default)]
    pub language: Option<String>,
}

/// What `Request::AddAttachment` stores.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum AttachmentSource {
    /// A file the person chose (attach button, drag-and-drop). mlcd reads it once.
    Path { path: PathBuf },
    /// Pasted content (a screenshot has no file). `name` is shown, e.g. `pasted.png`.
    Bytes { name: String, data: Vec<u8> },
}

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "ico", "svg", "heic", "avif"];
const HTML_EXT: &[&str] = &["html", "htm", "xhtml", "shtml", "mhtml", "xht"];
const TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "log", "csv", "tsv", "json", "jsonl", "toml", "yaml", "yml", "xml", "ini", "cfg", "conf",
    "env", "diff", "patch", "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp",
    "m", "mm", "swift", "java", "kt", "kts", "rb", "php", "cs", "scala", "sh", "bash", "zsh", "fish", "ps1", "sql",
    "css", "scss", "less", "lua", "pl", "r", "dart", "zig", "nim", "ex", "exs", "erl", "hs", "ml", "clj", "el",
    "vim", "kdl", "proto", "graphql", "gradle", "cmake", "mk", "dockerfile", "makefile", "lock", "gitignore",
];

/// The extension of `name`, lowercase (`Makefile` and `Dockerfile` count as their own).
fn ext(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_lowercase();
    if matches!(base.as_str(), "makefile" | "dockerfile") {
        return base;
    }
    match base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() || base.starts_with('.') => e.to_string(),
        _ => String::new(),
    }
}

/// Mime type guessed from the file name alone (`application/octet-stream` if unknown).
pub fn mime_from_name(name: &str) -> &'static str {
    match ext(name).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "avif" => "image/avif",
        "pdf" => "application/pdf",
        "html" | "htm" | "shtml" | "mhtml" => "text/html",
        "xhtml" | "xht" => "application/xhtml+xml",
        "json" | "jsonl" => "application/json",
        "xml" => "application/xml",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        e if TEXT_EXT.contains(&e) => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Mime type from the first bytes of the content, when they are telling.
pub fn sniff_mime(head: &[u8]) -> Option<&'static str> {
    let starts = |p: &[u8]| head.starts_with(p);
    if starts(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if starts(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return Some("image/gif");
    }
    if head.len() >= 12 && starts(b"RIFF") && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if starts(b"%PDF-") {
        return Some("application/pdf");
    }
    if looks_like_html(head) {
        return Some("text/html");
    }
    // Text if it decodes (a cut multi-byte character at the end is fine) and has no NUL.
    let valid = match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    };
    (!head.is_empty() && valid && !head.contains(&0)).then_some("text/plain")
}

/// Tags that make content HTML when they open it (the WHATWG sniffing list,
/// plus document-level tags that only make sense in a page).
const HTML_TAGS: &[&str] = &[
    "html", "head", "body", "script", "iframe", "h1", "div", "font", "table", "a", "style", "title", "b", "br", "p",
    "frameset", "frame", "object", "embed", "meta", "link", "base", "form", "template", "noscript",
];

/// Whether `head` opens like an HTML document: after a byte-order mark,
/// whitespace, any number of comments (`<!-- … -->`) and processing
/// instructions such as an XML prolog (`<?xml …?>`), the first tag is
/// `<!doctype html` or one of [`HTML_TAGS`] (any case, followed by a space,
/// `>` or `/`). So a page saved with a leading comment, an XHTML document or a
/// fragment starting with `<body>` / `<iframe>` is HTML, whatever its name.
fn looks_like_html(head: &[u8]) -> bool {
    let mut s = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    loop {
        let start = s.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(s.len());
        s = &s[start..];
        let skip_to = |s: &[u8], close: &[u8]| s.windows(close.len()).position(|w| w == close).map(|p| p + close.len());
        if s.starts_with(b"<!--") {
            match skip_to(&s[4..], b"-->") {
                Some(end) => s = &s[4 + end..],
                None => return false,
            }
        } else if s.starts_with(b"<?") {
            match skip_to(&s[2..], b"?>") {
                Some(end) => s = &s[2 + end..],
                None => return false,
            }
        } else {
            break;
        }
    }
    let Some(rest) = s.strip_prefix(b"<") else { return false };
    let lower: Vec<u8> = rest.iter().take(32).map(u8::to_ascii_lowercase).collect();
    if let Some(after) = lower.strip_prefix(b"!doctype") {
        let after = &after[after.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(after.len())..];
        return after.starts_with(b"html") && after.get(4).is_none_or(|b| !b.is_ascii_alphanumeric());
    }
    HTML_TAGS.iter().any(|tag| {
        lower.starts_with(tag.as_bytes())
            && lower.get(tag.len()).is_none_or(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
    })
}

fn is_html_mime(m: &str) -> bool { matches!(m, "text/html" | "application/xhtml+xml" | "message/rfc822" | "multipart/related") }

fn is_text_mime(m: &str) -> bool {
    m.starts_with("text/")
        || matches!(
            m,
            "application/json" | "application/xml" | "application/toml" | "application/yaml" | "application/x-yaml"
                | "application/javascript" | "application/x-sh" | "application/sql"
        )
        || m.ends_with("+json")
        || (m.ends_with("+xml") && m != "image/svg+xml")
}

/// The kind of an attachment from its mime type (as given or sniffed) and name.
/// HTML by either signal wins (never rendered); then a specific mime type; then
/// the extension; else `Binary`.
pub fn detect(mime: Option<&str>, name: &str) -> AttachmentKind {
    let m = mime.map(|m| m.split(';').next().unwrap_or("").trim().to_lowercase()).unwrap_or_default();
    let e = ext(name);
    if is_html_mime(&m) || HTML_EXT.contains(&e.as_str()) {
        return AttachmentKind::Html;
    }
    let generic = m.is_empty() || m == "application/octet-stream" || m == "binary/octet-stream";
    if !generic {
        if m.starts_with("image/") {
            return AttachmentKind::Image;
        }
        if m == "application/pdf" {
            return AttachmentKind::Pdf;
        }
        if is_text_mime(&m) {
            return AttachmentKind::Text;
        }
        return AttachmentKind::Binary;
    }
    if IMAGE_EXT.contains(&e.as_str()) {
        AttachmentKind::Image
    } else if e == "pdf" {
        AttachmentKind::Pdf
    } else if TEXT_EXT.contains(&e.as_str()) {
        AttachmentKind::Text
    } else {
        AttachmentKind::Binary
    }
}

/// Highlighting language for a text attachment, from its name.
pub fn language_for(name: &str) -> Option<&'static str> {
    Some(match ext(name).as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" => "cpp",
        "m" | "mm" => "objc",
        "swift" => "swift",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        "json" | "jsonl" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "xml" => "xml",
        "md" | "markdown" => "markdown",
        "css" | "scss" | "less" => "css",
        "lua" => "lua",
        "diff" | "patch" => "diff",
        "kdl" => "kdl",
        _ => return None,
    })
}

/// Strip what must never reach a text renderer: control characters (except
/// newline and tab), and bidirectional overrides that can disguise text.
pub fn sanitize_text(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control() && c != '\n' && c != '\t')
                && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}')
        })
        .collect()
}

/// How many leading bytes [`describe`] needs to look at.
pub const SNIFF_BYTES: usize = 4096;

/// Mime type, kind and highlighting language of content named `name` whose
/// first bytes are `head` (up to [`SNIFF_BYTES`]). A telling signature in the
/// content wins; plain text defers to the name (`logo.svg`, `main.rs`); an
/// unknown name falls back to what the content looks like. Used by mlcd and the
/// UI's mock source, so both describe a file the same way.
pub fn describe(name: &str, head: &[u8]) -> (String, AttachmentKind, Option<String>) {
    let sniffed = sniff_mime(&head[..head.len().min(SNIFF_BYTES)]);
    let by_name = mime_from_name(name);
    let mime = match sniffed {
        Some(m) if m != "text/plain" => m,
        _ if by_name != "application/octet-stream" => by_name,
        Some(m) => m,
        None => by_name,
    };
    let kind = detect(Some(mime), name);
    let language = (kind == AttachmentKind::Text).then(|| language_for(name)).flatten().map(str::to_string);
    (mime.to_string(), kind, language)
}

/// The name shown for an attachment: its last path component, without control
/// or bidirectional-override characters, at most 255 characters; `fallback`
/// if nothing is left.
pub fn clean_name(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = sanitize_text(base).replace(['\n', '\t'], " ").trim().chars().take(255).collect();
    if clean.is_empty() || clean == "." || clean == ".." { fallback.to_string() } else { clean }
}

/// `512 B`, `1.5 KB`, `31.2 MB` (powers of 1024).
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}

/// The error shown when a file is over the limit.
pub fn too_large(name: &str, size: u64, max: u64) -> String {
    format!(
        "{name} is {}; attachments can be at most {} (setting `{MAX_BYTES_SETTING}`)",
        human_size(size),
        human_size(max)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use AttachmentKind::*;

    #[test]
    fn detects_kinds_from_mime_and_extension() {
        assert_eq!(detect(Some("image/png"), "shot.png"), Image);
        assert_eq!(detect(None, "Screenshot 2026-12-17.PNG"), Image);
        assert_eq!(detect(Some("application/octet-stream"), "photo.jpeg"), Image);
        assert_eq!(detect(None, "main.rs"), Text);
        assert_eq!(detect(Some("text/plain; charset=utf-8"), "notes"), Text);
        assert_eq!(detect(Some("application/json"), "data.bin"), Text);
        assert_eq!(detect(None, "Makefile"), Text);
        assert_eq!(detect(None, ".gitignore"), Text);
        assert_eq!(detect(None, "paper.pdf"), Pdf);
        assert_eq!(detect(Some("application/pdf"), "x"), Pdf);
        assert_eq!(detect(None, "app.exe"), Binary);
        assert_eq!(detect(None, "archive.tar.gz"), Binary);
        assert_eq!(detect(None, "noext"), Binary);
        assert_eq!(detect(Some("application/zip"), "notes.txt"), Binary, "a specific mime wins over the extension");
    }

    #[test]
    fn html_is_never_inline() {
        assert_eq!(detect(Some("text/html"), "page.html"), Html);
        assert_eq!(detect(None, "page.HTM"), Html);
        assert_eq!(detect(Some("text/plain"), "page.html"), Html, "extension says HTML");
        assert_eq!(detect(Some("text/html"), "notes.txt"), Html, "mime says HTML");
        assert_eq!(detect(Some("application/xhtml+xml"), "x"), Html);
        assert!(!Html.renders_inline() && !Binary.renders_inline());
        assert!(Image.renders_inline() && Text.renders_inline() && Pdf.renders_inline());
        assert_eq!(detect(Some("image/svg+xml"), "logo.svg"), Image);
    }

    #[test]
    fn sniffs_pasted_bytes() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_mime(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(sniff_mime(b"  <!DOCTYPE html><p>x"), Some("text/html"));
        assert_eq!(sniff_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), Some("text/plain"));
        assert_eq!(sniff_mime(b"<!-- license -->\n<svg/>"), Some("text/plain"), "a comment alone is no HTML signal");
        assert_eq!(sniff_mime(b"<abbr>x</abbr>"), Some("text/plain"), "a tag that merely starts like `a`");
        assert_eq!(sniff_mime(b"<!-- never closed"), Some("text/plain"));
        assert_eq!(sniff_mime(b"fn main() {}\n"), Some("text/plain"));
        assert_eq!(sniff_mime("é".as_bytes().split_at(1).0), Some("text/plain"), "cut character at the end");
        assert_eq!(sniff_mime(b"\0\x01\x02binary"), None);
        assert_eq!(sniff_mime(b""), None);
    }

    #[test]
    fn ids_are_hex_only() {
        let hex = "ab".repeat(32);
        let id = AttachmentId::parse(&hex).unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{hex}\""));
        assert_eq!(serde_json::from_str::<AttachmentId>(&format!("\"{hex}\"")).unwrap(), id);
        assert!(AttachmentId::parse("../../etc/passwd").is_none());
        assert!(AttachmentId::parse(&"AB".repeat(32)).is_none());
        assert!(serde_json::from_str::<AttachmentId>("\"abc\"").is_err());
    }

    #[test]
    fn helpers() {
        assert_eq!(language_for("lib.rs"), Some("rust"));
        assert_eq!(language_for("x.unknown"), None);
        assert_eq!(sanitize_text("a\u{202E}b\x07c\td\ne\r"), "abc\td\ne");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(31 * 1024 * 1024 + 200 * 1024), "31 MB");
        assert_eq!(too_large("big.mov", 30 * 1024 * 1024, DEFAULT_MAX_BYTES), "big.mov is 30 MB; attachments can be at most 25 MB (setting `attachments.max_bytes`)");
        assert_eq!(mime_from_name("a.HTML"), "text/html");
        assert_eq!(mime_from_name("a.zzz"), "application/octet-stream");
    }

    #[test]
    fn describes_content_and_names() {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let d = |name: &str, head: &[u8]| describe(name, head).1;
        assert_eq!(d("pasted", PNG), Image);
        assert_eq!(d("notes.txt", PNG), Image, "the content's signature wins");
        assert_eq!(d("logo.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>"), Image);
        assert_eq!(d("page.txt", b"<!doctype html><script>alert(1)</script>"), Html);
        // HTML that doesn't open with the doctype is still HTML (download only).
        assert_eq!(d("notes.txt", b"<!-- saved page -->\n<!DOCTYPE html><html><script>x</script>"), Html);
        assert_eq!(d("README", b"<body onload=alert(1)>hi"), Html);
        assert_eq!(d("page", b"\n\n<iframe src=x>"), Html);
        assert_eq!(d("x.svg", b"<?xml version='1.0'?>\n<html xmlns='http://www.w3.org/1999/xhtml'><body/></html>"), Html);
        assert_eq!(d("a.md", "\u{feff}<!DOCTYPE  HTML>".as_bytes()), Html);
        assert_eq!(d("logo.svg", b"<?xml version='1.0'?>\n<!-- by me -->\n<svg xmlns='http://www.w3.org/2000/svg'/>"), Image);
        assert_eq!(d("notes.md", b"# Title\n\n<p>later html is fine</p>"), Text);
        assert_eq!(d("page.html", b"just words"), Html);
        assert_eq!(d("paper.pdf", b"%PDF-1.7"), Pdf);
        assert_eq!(d("README", b"plain words\n"), Text);
        assert_eq!(d("data", b"\0\x01\x02\x03"), Binary);
        assert_eq!(d("app.exe", b"MZ\x90\0"), Binary);
        assert_eq!(describe("main.rs", b"fn main() {}").2.as_deref(), Some("rust"));
        assert_eq!(clean_name("../../etc/passwd", "f"), "passwd");
        assert_eq!(clean_name("a\u{202E}gpj.exe", "f"), "agpj.exe");
        assert_eq!(clean_name("  ", "pasted"), "pasted");
        assert_eq!(clean_name("..", "pasted"), "pasted");
        assert_eq!(clean_name("C:\\Users\\x\\shot.png", "f"), "shot.png");
    }

    #[test]
    fn source_roundtrips() {
        let s = AttachmentSource::Bytes { name: "pasted.png".into(), data: vec![1, 2, 3] };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<AttachmentSource>(&j).unwrap(), s);
    }
}
