//! Office documents and web pages to text with `textutil` (capabilities.md §5): doc, docx, odt, rtf, rtfd, html and
//! webarchive.
//!
//! textutil picks its reader from the file name and quietly treats anything it does not recognise as plain text, so
//! the content is checked first (a PDF named `x.docx` is refused, not dumped) and the format is passed explicitly.
//! Web pages never load anything (`-noload`; the sandbox has no network either), and an HTML file that declares no
//! character set is read as UTF-8. The text goes to a file of the scratch folder and only its start is read, up to
//! the caller's limit.

use super::{clean_text, input_file, shown_name, PerceiveError, Runner, TEXTUTIL};
use mlc_protocol::media::HARD_MAX_BYTES;
use std::path::Path;

/// Largest document read.
pub const MAX_OFFICE_BYTES: u64 = HARD_MAX_BYTES;
/// Extensions textutil reads here.
pub const OFFICE_EXTENSIONS: &[&str] = &["doc", "docx", "odt", "rtf", "rtfd", "html", "htm", "xhtml", "webarchive"];

/// The text of a document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfficeText {
    /// Untrusted content.
    pub text: String,
    /// The document had more text than `max_chars`.
    pub truncated: bool,
    /// The format read: `docx`, `doc`, `odt`, `rtf`, `rtfd`, `html` or `webarchive`.
    pub format: &'static str,
}

/// Does textutil read files with this name here?
pub fn is_office_name(name: &str) -> bool { format_for(name).is_some() }

fn format_for(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "doc" => "doc",
        "docx" => "docx",
        "odt" => "odt",
        "rtf" => "rtf",
        "rtfd" => "rtfd",
        "html" | "htm" | "xhtml" => "html",
        "webarchive" => "webarchive",
        _ => return None,
    })
}

/// Does the content match the format its name claims?
fn content_matches(format: &str, head: &[u8]) -> bool {
    match format {
        "docx" | "odt" => head.starts_with(b"PK\x03\x04"),
        "doc" => head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]),
        "rtf" => head.starts_with(b"{\\rtf"),
        "webarchive" => head.starts_with(b"bplist00"),
        // Text that is not some other binary format (a BOM and any encoding are fine; NUL bytes are not, except UTF-16).
        "html" => {
            let utf16 = head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]);
            utf16 || (!head.contains(&0) && mlc_policy::media::sniff_input(head).is_err() && !head.starts_with(b"%PDF-"))
        }
        _ => false,
    }
}

/// The text of the document at `path` (see the module documentation), at most `max_chars` characters.
pub async fn office_text(run: &Runner, path: &Path, max_chars: usize) -> Result<OfficeText, PerceiveError> {
    let shown = shown_name(path);
    let Some(format) = format_for(&path.to_string_lossy()) else {
        return Err(PerceiveError::Input(format!("{shown} is not a document textutil reads here (.doc, .docx, .odt, .rtf, .rtfd, .html or .webarchive)")));
    };
    let mut real = input_file(path, &shown, MAX_OFFICE_BYTES, format == "rtfd")?;
    // An RTFD package is a folder holding TXT.rtf (and its pictures): its text is TXT.rtf, read as RTF. textutil
    // cannot open the folder itself in the sandbox (it asks LaunchServices, which the sandbox closes).
    let read_as = if format == "rtfd" { "rtf" } else { format };
    if format == "rtfd" {
        let inner = real.join("TXT.rtf");
        if !real.is_dir() || !std::fs::symlink_metadata(&inner).is_ok_and(|m| m.is_file()) {
            return Err(PerceiveError::Input(format!("{shown} is not an RTFD package (a folder with TXT.rtf inside)")));
        }
        real = input_file(&inner, &shown, MAX_OFFICE_BYTES, false)?;
    }
    let mut args: Vec<String> = vec!["-convert".into(), "txt".into(), "-encoding".into(), "UTF-8".into(), "-noload".into(), "-format".into(), read_as.into()];
    let head = super::head_of(&real, 4096).map_err(|e| PerceiveError::Input(format!("{shown} cannot be opened: {e}")))?;
    if !content_matches(read_as, &head) {
        return Err(PerceiveError::Input(format!("{shown} is not really a .{format} file: its content does not match its name")));
    }
    if format == "html" && !declares_charset(&head) && utf8_or_cut(&head) {
        args.extend(["-inputencoding".into(), "UTF-8".into()]);
    }
    let dir = run.scratch()?;
    let out = dir.file("out.txt");
    args.extend(["-output".into(), out.to_string_lossy().into_owned(), "--".into(), real.to_string_lossy().into_owned()]);
    let ran = run.run("textutil", Path::new(TEXTUTIL), &args, &dir).await;
    // textutil reports a file it cannot read on stderr and still exits 0: no output file is the failure.
    if !out.exists() {
        let why = match &ran {
            Err(e) => e.to_string(),
            Ok(r) => super::tail(&r.stderr).trim_start_matches(": ").to_string(),
        };
        let why = if why.is_empty() { "it wrote nothing".to_string() } else { why };
        return Err(PerceiveError::Failed { tool: "textutil", message: format!("it could not read {shown}: {why}") });
    }
    ran?;
    // Up to four bytes per character, plus one to see whether there is more.
    let (bytes, more) = dir.read_head("textutil", "out.txt", max_chars.saturating_mul(4).saturating_add(4)).await?;
    let mut text = clean_text(&bytes);
    let cut = super::cap_chars(&mut text, max_chars);
    Ok(OfficeText { text, truncated: more || cut, format })
}

/// Does an HTML head name its character set (`<meta charset=…>` or `content="…; charset=…"`)?
fn declares_charset(head: &[u8]) -> bool { String::from_utf8_lossy(head).to_ascii_lowercase().contains("charset") }

/// Valid UTF-8, or valid up to a character cut at the end of the head.
fn utf8_or_cut(head: &[u8]) -> bool {
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_contents_must_agree() {
        assert_eq!(format_for("Report.DOCX"), Some("docx"));
        assert_eq!(format_for("page.htm"), Some("html"));
        assert_eq!(format_for("sheet.xlsx"), None);
        assert_eq!(format_for("noext"), None);
        assert!(is_office_name("a.webarchive") && !is_office_name("a.pages"));
        assert!(content_matches("docx", b"PK\x03\x04rest"));
        assert!(!content_matches("docx", b"%PDF-1.4"));
        assert!(content_matches("rtf", b"{\\rtf1\\ansi"));
        assert!(content_matches("html", b"<html><body>hi</body></html>"));
        assert!(!content_matches("html", b"%PDF-1.4 binary"));
        assert!(!content_matches("html", b"\x89PNG\r\n\x1a\n\0\0"));
        assert!(content_matches("html", b"\xFF\xFE<\0h\0"));
        assert!(declares_charset(b"<meta charset=\"utf-8\">"));
        assert!(!declares_charset(b"<p>caf\xc3\xa9</p>"));
    }
}
