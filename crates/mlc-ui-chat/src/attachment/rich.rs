//! Pure logic of the rich file previews (docs/specs/skills.md section 15.4): which class an attachment draws as,
//! CSV tables, JSON pretty-printing, zip entry counts, durations and names. Nothing here touches the disk or GPUI.

use mlc_protocol::attachment::{Attachment, AttachmentKind};
use mlc_protocol::media::{MediaClass, classify};

use super::effective_kind;

/// What the chat draws an attachment as. `classify` (mime, then name) decides, but a class is only honoured when
/// the attachment's checked kind ([`effective_kind`]) agrees with it: an `.mp3` that claims to be an image, or
/// a `.zip` whose bytes are text, is a plain file card instead. HTML by any signal is download-only.
pub fn media_class(a: &Attachment) -> MediaClass {
    let kind = effective_kind(a);
    if kind == AttachmentKind::Html {
        return MediaClass::Html;
    }
    let class = classify(&a.mime, &a.name);
    let ok = match class {
        MediaClass::Image => kind == AttachmentKind::Image,
        MediaClass::Pdf => kind == AttachmentKind::Pdf,
        MediaClass::Markdown | MediaClass::Csv | MediaClass::Json | MediaClass::Code | MediaClass::Text => kind == AttachmentKind::Text,
        MediaClass::Audio | MediaClass::Video | MediaClass::Archive | MediaClass::Document => kind == AttachmentKind::Binary,
        MediaClass::Html => true,
        MediaClass::Other => kind == AttachmentKind::Binary,
    };
    if ok {
        return class;
    }
    // A text file under a binary-looking name (or the reverse) is still shown for what its bytes are.
    match kind {
        AttachmentKind::Text => MediaClass::Text,
        AttachmentKind::Image => MediaClass::Image,
        AttachmentKind::Pdf => MediaClass::Pdf,
        _ => MediaClass::Other,
    }
}

/// Classes whose content is read and drawn in the row (text-like and images).
pub fn reads_content(class: MediaClass) -> bool {
    matches!(
        class,
        MediaClass::Image | MediaClass::Markdown | MediaClass::Csv | MediaClass::Json | MediaClass::Code | MediaClass::Text
    )
}

/// Classes that get a media card (a poster, a duration or an entry count) when a media backend is installed.
pub fn wants_meta(class: MediaClass, name: &str) -> bool {
    match class {
        MediaClass::Audio | MediaClass::Video | MediaClass::Pdf => true,
        MediaClass::Archive => file_extension(name) == "zip",
        _ => false,
    }
}

/// Lowercase extension without the dot (`""` when none).
pub fn file_extension(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() => e.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Extensions the system would run, install or script when opened: never opened from the chat (they can still be
/// revealed and saved).
const RUNNABLE: &[&str] = &[
    "app", "command", "terminal", "tool", "sh", "bash", "zsh", "fish", "csh", "ksh", "pkg", "mpkg", "dmg", "workflow", "scpt", "scptd",
    "applescript", "action", "jar", "exe", "msi", "bat", "cmd", "com", "ps1", "vbs", "js", "jse", "wsf", "py", "pl", "rb", "php", "lnk",
    "url", "webloc", "inetloc", "fileloc", "prefpane", "saver", "plugin", "kext", "dylib", "so", "pyc", "xpc", "mobileconfig", "dock",
    "docm", "xlsm", "pptm", "html", "htm", "xhtml", "svg",
];

/// Whether "Open" (the default app of the file) is offered. Never for HTML, scripts, installers, bundles and
/// macro documents; never for a name that is a directory bundle in disguise (trailing dot or space).
pub fn can_open(class: MediaClass, name: &str) -> bool {
    // An archive is saved, not opened: the system would unpack it next to the copy.
    if matches!(class, MediaClass::Html | MediaClass::Other | MediaClass::Archive) {
        return false;
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    // Every dotted part counts: `a.app.zip` is fine, `a.sh.txt` opens as text, but `x.command` never.
    let ext = file_extension(name);
    !RUNNABLE.contains(&ext.as_str())
}

/// Seconds as `m:ss` or `h:mm:ss` (`--:--` for a value that is not a time).
pub fn format_clock(secs: f64) -> String {
    if !secs.is_finite() || secs < 0. {
        return "--:--".into();
    }
    let s = secs.round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// `name` cut in the middle to at most `max` characters, keeping the extension (`very-lon….png`).
pub fn truncate_middle(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max || max < 5 {
        return name.to_string();
    }
    let ext_len = match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() && e.chars().count() <= 6 => e.chars().count() + 1,
        _ => 0,
    };
    let tail = (ext_len + 3).min(max / 2);
    let head = max - tail - 1;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}…{end}")
}

/// Number of entries of a zip file from its last bytes (the end-of-central-directory record). `None` when no
/// record is found (not a zip, or the comment is longer than `tail` allows).
pub fn zip_entry_count(tail: &[u8]) -> Option<u32> {
    const SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    if tail.len() < 22 {
        return None;
    }
    let last = tail.len() - 22;
    (0..=last).rev().find(|&i| tail[i..i + 4] == SIG).map(|i| {
        let total = u16::from_le_bytes([tail[i + 10], tail[i + 11]]) as u32;
        total
    })
}

// ───────────────────────────── CSV ─────────────────────────────

/// Rows and columns a CSV preview shows.
pub const CSV_MAX_ROWS: usize = 50;
pub const CSV_MAX_COLS: usize = 12;
/// A cell is cut to this many characters.
pub const CSV_MAX_CELL: usize = 120;

/// A parsed CSV preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsvTable {
    /// The first row (treated as the header).
    pub header: Vec<String>,
    /// Up to [`CSV_MAX_ROWS`] data rows, each padded or cut to `cols`.
    pub rows: Vec<Vec<String>>,
    /// Columns shown (at most [`CSV_MAX_COLS`]).
    pub cols: usize,
    /// Columns in the widest row seen beyond `cols`.
    pub hidden_cols: usize,
    /// Data rows in the text that are not shown.
    pub more_rows: usize,
    /// Per column: every non-empty shown cell is a number (drawn right-aligned).
    pub numeric: Vec<bool>,
    /// Per column: the widest shown cell, in characters (header included).
    pub widths: Vec<usize>,
    /// The delimiter used.
    pub delimiter: char,
}

/// The delimiter of `text`: the one of `, ; tab |` that is most frequent in the first line outside quotes
/// (a `.tsv` name prefers tab). Comma wins ties.
pub fn detect_delimiter(text: &str, name: &str) -> char {
    if file_extension(name) == "tsv" {
        return '\t';
    }
    let mut counts = [(',', 0usize), (';', 0), ('\t', 0), ('|', 0)];
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '"' => quoted = !quoted,
            '\n' if !quoted => break,
            c if !quoted => {
                if let Some(e) = counts.iter_mut().find(|(d, _)| *d == c) {
                    e.1 += 1;
                }
            }
            _ => {}
        }
    }
    counts.iter().fold((',', 0), |best, &(d, n)| if n > best.1 { (d, n) } else { best }).0
}

/// Split `text` into records (RFC 4180: quoted fields, `""` escapes, newlines inside quotes), stopping after
/// `limit` records; also returns how many records the rest of the text holds.
fn records(text: &str, delim: char, limit: usize) -> (Vec<Vec<String>>, usize) {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut rest = 0usize;
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut cell_started = false;
    let mut chars = text.chars().peekable();
    let push_row = |row: &mut Vec<String>, cell: &mut String, started: &mut bool, out: &mut Vec<Vec<String>>, rest: &mut usize| {
        if *started || !row.is_empty() || !cell.is_empty() {
            row.push(std::mem::take(cell));
            let r = std::mem::take(row);
            if out.len() < limit {
                out.push(r);
            } else {
                *rest += 1;
            }
        }
        *started = false;
    };
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    if cell.chars().count() <= CSV_MAX_CELL * 4 {
                        cell.push('"');
                    }
                }
                '"' => quoted = false,
                _ => {
                    if cell.chars().count() <= CSV_MAX_CELL * 4 {
                        cell.push(c);
                    }
                }
            }
            continue;
        }
        match c {
            '"' if cell.is_empty() => {
                quoted = true;
                cell_started = true;
            }
            c if c == delim => {
                row.push(std::mem::take(&mut cell));
                cell_started = true;
            }
            '\r' => {}
            '\n' => push_row(&mut row, &mut cell, &mut cell_started, &mut out, &mut rest),
            _ => {
                cell_started = true;
                if cell.chars().count() <= CSV_MAX_CELL * 4 {
                    cell.push(c);
                }
            }
        }
    }
    push_row(&mut row, &mut cell, &mut cell_started, &mut out, &mut rest);
    (out, rest)
}

fn clip_cell(s: &str) -> String {
    let one_line: String = s.chars().map(|c| if c == '\n' || c == '\t' { ' ' } else { c }).collect();
    if one_line.chars().count() > CSV_MAX_CELL {
        let mut t: String = one_line.chars().take(CSV_MAX_CELL - 1).collect();
        t.push('…');
        t
    } else {
        one_line
    }
}

/// Parse a CSV or TSV preview. `None` when the text has no records at all.
pub fn parse_csv(text: &str, name: &str) -> Option<CsvTable> {
    let delimiter = detect_delimiter(text, name);
    let (mut recs, rest) = records(text, delimiter, CSV_MAX_ROWS + 1);
    if recs.is_empty() {
        return None;
    }
    let widest = recs.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let cols = widest.min(CSV_MAX_COLS);
    let fit = |mut r: Vec<String>| {
        r.truncate(cols);
        r.resize(cols, String::new());
        r.iter().map(|c| clip_cell(c)).collect::<Vec<_>>()
    };
    let header = fit(recs.remove(0));
    let rows: Vec<Vec<String>> = recs.into_iter().map(fit).collect();
    let numeric: Vec<bool> = (0..cols)
        .map(|c| {
            let mut any = false;
            let all = rows.iter().all(|r| {
                let v = r[c].trim();
                if v.is_empty() {
                    return true;
                }
                any = true;
                v.replace([',', '_'], "").trim_end_matches('%').parse::<f64>().is_ok()
            });
            all && any
        })
        .collect();
    let widths: Vec<usize> = (0..cols)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).chain(std::iter::once(header[c].chars().count())).max().unwrap_or(0))
        .collect();
    Some(CsvTable { header, rows, cols, hidden_cols: widest - cols, more_rows: rest, numeric, widths, delimiter })
}

// ───────────────────────────── JSON ─────────────────────────────

/// `text` re-indented with two spaces when it is one valid JSON document (key order and number formats are kept:
/// only whitespace outside strings changes). `None` for anything else, including documents over `max` bytes.
pub fn pretty_json(text: &str, max: usize) -> Option<String> {
    if text.len() > max {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(text).ok()?;
    let mut out = String::with_capacity(text.len() * 2);
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                let close = if c == '{' { '}' } else { ']' };
                // Empty containers stay on one line.
                let mut look = chars.clone();
                while look.peek().is_some_and(|w| w.is_whitespace()) {
                    look.next();
                }
                if look.peek() == Some(&close) {
                    for _ in chars.by_ref().take_while(|w| *w != close) {}
                    out.push(close);
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            w if w.is_whitespace() => {}
            _ => out.push(c),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::attachment::AttachmentId;

    fn att(name: &str, mime: &str, kind: AttachmentKind) -> Attachment {
        Attachment { id: AttachmentId::parse(&"b".repeat(64)).unwrap(), name: name.into(), size: 10, mime: mime.into(), kind, language: None }
    }

    #[test]
    fn classes_need_the_checked_kind_to_agree() {
        use AttachmentKind::*;
        assert_eq!(media_class(&att("a.png", "image/png", Image)), MediaClass::Image);
        assert_eq!(media_class(&att("song.mp3", "audio/mpeg", Binary)), MediaClass::Audio);
        assert_eq!(media_class(&att("clip.mp4", "video/mp4", Binary)), MediaClass::Video);
        assert_eq!(media_class(&att("t.csv", "text/csv", Text)), MediaClass::Csv);
        assert_eq!(media_class(&att("d.json", "application/json", Text)), MediaClass::Json);
        assert_eq!(media_class(&att("README.md", "text/markdown", Text)), MediaClass::Markdown);
        assert_eq!(media_class(&att("x.zip", "application/zip", Binary)), MediaClass::Archive);
        assert_eq!(media_class(&att("p.pdf", "application/pdf", Pdf)), MediaClass::Pdf);
        assert_eq!(media_class(&att("r.docx", "application/octet-stream", Binary)), MediaClass::Document);
        // HTML by any signal, whatever the carried kind says.
        assert_eq!(media_class(&att("page.html", "text/plain", Text)), MediaClass::Html);
        assert_eq!(media_class(&att("n.txt", "text/html", Text)), MediaClass::Html);
        // A name that lies about its bytes: the kind decides.
        assert_eq!(media_class(&att("song.mp3", "text/plain", Text)), MediaClass::Text);
        assert_eq!(media_class(&att("x.zip", "image/png", Image)), MediaClass::Image);
        assert_eq!(media_class(&att("blob", "application/octet-stream", Binary)), MediaClass::Other);
        // The carried kind is not trusted: the mime says audio, the bytes are not text or an image.
        assert_eq!(media_class(&att("a.wav", "audio/wav", Image)), MediaClass::Audio);
        assert_eq!(media_class(&att("a.wav", "text/plain", Text)), MediaClass::Text, "text bytes under an audio name are text");
    }

    #[test]
    fn open_is_never_offered_for_things_that_run() {
        assert!(can_open(MediaClass::Image, "a.png"));
        assert!(can_open(MediaClass::Pdf, "paper.pdf"));
        assert!(can_open(MediaClass::Audio, "a.mp3"));
        assert!(!can_open(MediaClass::Html, "a.html"));
        assert!(!can_open(MediaClass::Other, "tool"));
        assert!(!can_open(MediaClass::Code, "run.command"));
        assert!(!can_open(MediaClass::Code, "setup.sh"));
        assert!(!can_open(MediaClass::Archive, "evil.app"));
        assert!(!can_open(MediaClass::Archive, "ok.zip"), "archives are saved, not unpacked by the system");
        assert!(!can_open(MediaClass::Document, "macro.docm"));
        assert!(!can_open(MediaClass::Image, "pic.svg"), "svg can carry scripts in a browser");
        assert!(!can_open(MediaClass::Pdf, "x.pdf."), "a trailing dot hides the real type");
        assert!(!can_open(MediaClass::Pdf, "x.pdf "));
        assert!(!can_open(MediaClass::Document, "x.URL"), "case does not matter");
    }

    #[test]
    fn clocks_and_names() {
        assert_eq!(format_clock(0.), "0:00");
        assert_eq!(format_clock(65.4), "1:05");
        assert_eq!(format_clock(3723.), "1:02:03");
        assert_eq!(format_clock(f64::NAN), "--:--");
        assert_eq!(format_clock(-1.), "--:--");
        assert_eq!(truncate_middle("short.png", 30), "short.png");
        let t = truncate_middle("a-very-long-file-name-indeed.png", 16);
        assert!(t.chars().count() <= 16 && t.ends_with("d.png") && t.contains('…'), "{t}");
        let t = truncate_middle("日本語日本語日本語日本語日本語日本語", 8);
        assert!(t.chars().count() <= 8 && t.contains('…'), "{t}");
        assert_eq!(truncate_middle("abc", 2), "abc", "never cuts below a readable size");
    }

    #[test]
    fn zip_counts() {
        let mut z = vec![0u8; 40];
        let mut eocd = vec![0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 3, 0, 3, 0];
        eocd.extend([0u8; 10]);
        z.extend(&eocd);
        assert_eq!(zip_entry_count(&z), Some(3));
        assert_eq!(zip_entry_count(b"PK not really"), None);
        assert_eq!(zip_entry_count(&[0x50, 0x4b, 0x05, 0x06]), None, "a record cut short");
        assert_eq!(zip_entry_count(&[]), None);
    }

    #[test]
    fn csv_quotes_newlines_and_limits() {
        let t = parse_csv("name,qty,note\n\"Smith, J\",3,\"said \"\"hi\"\"\nthen left\"\nbob,10,\n", "a.csv").unwrap();
        assert_eq!(t.header, ["name", "qty", "note"]);
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.rows[0], ["Smith, J", "3", "said \"hi\" then left"]);
        assert_eq!(t.rows[1], ["bob", "10", ""]);
        assert_eq!(t.numeric, [false, true, false]);
        assert_eq!((t.more_rows, t.hidden_cols, t.cols), (0, 0, 3));

        // Row and column caps; the footer counts what is left.
        let mut big = String::from("h");
        for c in 1..20 {
            big.push_str(&format!(",h{c}"));
        }
        big.push('\n');
        for r in 0..120 {
            big.push_str(&format!("{r}{}\n", ",x".repeat(19)));
        }
        let t = parse_csv(&big, "big.csv").unwrap();
        assert_eq!((t.rows.len(), t.cols, t.hidden_cols, t.more_rows), (CSV_MAX_ROWS, CSV_MAX_COLS, 8, 120 - CSV_MAX_ROWS));
        assert!(t.rows.iter().all(|r| r.len() == CSV_MAX_COLS));
    }

    #[test]
    fn csv_ragged_crlf_and_adversarial_input() {
        let t = parse_csv("a,b,c\r\n1,2\r\n1,2,3,4\r\n", "a.csv").unwrap();
        assert_eq!(t.cols, 4);
        assert_eq!(t.rows[0], ["1", "2", "", ""]);
        assert_eq!(t.header, ["a", "b", "c", ""]);
        assert_eq!(parse_csv("", "a.csv"), None);
        assert_eq!(parse_csv("\n\n", "a.csv"), None);
        // An unterminated quote swallows the rest as one cell instead of looping or panicking.
        let t = parse_csv("a,b\n\"never closed,1\n2,3\n", "a.csv").unwrap();
        assert_eq!(t.rows.len(), 1);
        // A giant cell is cut.
        let huge = format!("h\n{}\n", "z".repeat(100_000));
        let t = parse_csv(&huge, "a.csv").unwrap();
        assert!(t.rows[0][0].chars().count() <= CSV_MAX_CELL);
        assert!(t.rows[0][0].ends_with('…'));
        // Control characters in cells are flattened.
        let t = parse_csv("h\n\"a\tb\nc\"\n", "a.csv").unwrap();
        assert_eq!(t.rows[0][0], "a b c");
    }

    #[test]
    fn csv_delimiters() {
        assert_eq!(detect_delimiter("a;b;c\n1;2;3", "x.csv"), ';');
        assert_eq!(detect_delimiter("a\tb\tc", "x.txt"), '\t');
        assert_eq!(detect_delimiter("a,b", "x.tsv"), '\t');
        assert_eq!(detect_delimiter("\"a,b,c\";d", "x.csv"), ';', "commas inside quotes do not count");
        assert_eq!(detect_delimiter("single", "x.csv"), ',');
        let t = parse_csv("a|b\n1|2\n", "x.csv").unwrap();
        assert_eq!((t.delimiter, t.cols), ('|', 2));
        let t = parse_csv("n,v\nx,1,5\ny,2.5\nz,3%\n", "x.csv").unwrap();
        assert_eq!(t.numeric[1], true);
        assert_eq!(t.widths[0], 1);
    }

    #[test]
    fn json_is_reindented_without_reordering() {
        let p = pretty_json("{\"b\":1,\"a\":[1,2,{\"x\":\"q,}\\\"\"}],\"e\":[],\"o\":{ }}", 1 << 20).unwrap();
        assert_eq!(
            p,
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2,\n    {\n      \"x\": \"q,}\\\"\"\n    }\n  ],\n  \"e\": [],\n  \"o\": {}\n}"
        );
        // Idempotent and still valid.
        assert_eq!(pretty_json(&p, 1 << 20).as_deref(), Some(p.as_str()));
        assert!(serde_json::from_str::<serde_json::Value>(&p).is_ok());
        assert_eq!(pretty_json("12.50", 100).as_deref(), Some("12.50"), "numbers keep their text");
        assert_eq!(pretty_json("{\"a\":", 100), None, "invalid stays plain");
        assert_eq!(pretty_json("{}{}", 100), None);
        assert_eq!(pretty_json("{\"a\":1}", 3), None, "over the size cap");
        // Deep nesting does not blow the stack (the validator is iterative-safe up to its own limit).
        let deep = format!("{}{}", "[".repeat(100), "]".repeat(100));
        assert!(pretty_json(&deep, 1 << 20).is_some());
    }
}
