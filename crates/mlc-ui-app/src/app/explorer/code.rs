//! A previewed file prepared once for a virtualized, highlighted view: the
//! text (tabs expanded), its line ranges and the kit highlighter's spans.
use std::ops::Range;

use gpui::SharedString;
use mlc_ui_kit::{SyntaxSpan, SyntaxToken, fence_language, highlight, select::Piece};

/// Shown characters of one line (bytes, cut on a character boundary); what is
/// copied is the whole line.
const LINE_BYTES: usize = 2000;

/// A line's highlight spans (byte ranges into the shown line).
pub(super) type Spans = Vec<(Range<usize>, SyntaxToken)>;

pub(super) struct Code {
    /// The file as it is, for every way to copy it.
    pub source: SharedString,
    source_lines: Vec<Range<usize>>,
    /// The file as it is shown, tabs expanded.
    pub text: SharedString,
    pub lines: Vec<Range<usize>>,
    spans: Vec<SyntaxSpan>,
    /// The line with the most characters (it sizes the horizontal scroll).
    pub widest: usize,
    pub truncated: bool,
    pub size: u64,
}

impl Code {
    pub fn new(path: &str, text: String, truncated: bool, size: u64) -> Code {
        let source = SharedString::from(text);
        let text = if source.contains('\t') { source.replace('\t', "    ").into() } else { source.clone() };
        let spans = highlight(&text, fence_language(path));
        let (source_lines, lines) = (line_ranges(&source), line_ranges(&text));
        let widest = lines.iter().enumerate().max_by_key(|(_, r)| r.len().min(LINE_BYTES)).map_or(0, |(i, _)| i);
        Code { source, source_lines, text, lines, spans, widest, truncated, size }
    }

    /// Line `ix`, drawn as `shown`, as a text that is copied as it is in the file.
    pub fn piece(&self, ix: usize, shown: &str) -> Piece {
        let source = self.source_lines.get(ix).map_or("", |range| &self.source[range.clone()]);
        Piece::code(if shown.is_empty() { " ".to_owned() } else { shown.to_owned() }).source(source.to_owned())
    }

    /// Line `ix` as shown (cut when overlong) and its spans relative to it.
    pub fn line(&self, ix: usize) -> Option<(&str, Spans)> {
        let range = self.lines.get(ix)?.clone();
        let mut end = range.end;
        if end - range.start > LINE_BYTES {
            end = range.start + LINE_BYTES;
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
        }
        let first = self.spans.partition_point(|(r, _)| r.end <= range.start);
        let spans = self.spans[first..]
            .iter()
            .take_while(|(r, _)| r.start < end)
            .filter_map(|(r, token)| {
                let (from, to) = (r.start.max(range.start), r.end.min(end));
                (from < to && self.text.is_char_boundary(from) && self.text.is_char_boundary(to))
                    .then(|| (from - range.start..to - range.start, *token))
            })
            .collect();
        Some((&self.text[range.start..end], spans))
    }
}

/// The lines of `text`, without their ends (`\n`, `\r\n`); at least one.
fn line_ranges(text: &str) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            let end = if i > start && text.as_bytes()[i - 1] == b'\r' { i - 1 } else { i };
            lines.push(start..end);
            start = i + 1;
        }
    }
    if start < text.len() || lines.is_empty() {
        lines.push(start..text.len());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_clipped_spans() {
        let code = Code::new("src/lib.rs", "/* a\nb */ fn x() {}\r\n\tlet s = \"q\";\n".into(), false, 40);
        assert_eq!(code.lines.len(), 3);
        let (first, spans) = code.line(0).unwrap();
        assert_eq!(first, "/* a");
        assert_eq!(spans, [(0..4, SyntaxToken::Comment)]);
        let (second, spans) = code.line(1).unwrap();
        assert_eq!(second, "b */ fn x() {}", "CRLF endings are dropped");
        assert_eq!(spans[0], (0..4, SyntaxToken::Comment));
        assert!(spans.iter().any(|(r, t)| *t == SyntaxToken::Keyword && &second[r.clone()] == "fn"));
        let (third, spans) = code.line(2).unwrap();
        assert!(third.starts_with("    let"), "tabs are expanded");
        assert!(spans.iter().any(|(r, t)| *t == SyntaxToken::String && &third[r.clone()] == "\"q\""));
        assert!(code.line(3).is_none());
        assert_eq!(code.widest, 2);
    }

    #[test]
    fn long_lines_are_cut_on_a_character_boundary() {
        let code = Code::new("notes.txt", "é".repeat(LINE_BYTES), false, 0);
        let (line, spans) = code.line(0).unwrap();
        assert!(line.len() <= LINE_BYTES && !line.is_empty());
        assert!(spans.is_empty());
        let empty = Code::new("empty.rs", String::new(), false, 0);
        assert!(empty.lines.len() == 1 && empty.lines[0].is_empty() && empty.line(0).unwrap().0.is_empty());
    }
}
