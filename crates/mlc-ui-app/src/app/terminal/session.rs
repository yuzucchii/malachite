//! One project's terminal session, shared by both backends: the folder, the
//! unsent draft, the transcript (bounded, one row per line) and the command
//! history with Up / Down recall.
use std::collections::VecDeque;

use gpui::SharedString;

pub(super) const HISTORY_LIMIT: usize = 128;
/// Transcript rows kept per session; the oldest go first.
pub(super) const LINE_LIMIT: usize = 5000;
/// Longer lines are cut (with `…`) so one huge line cannot stall layout.
const LINE_CHARS: usize = 2000;

/// What a transcript row is (its color).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// The command line as typed, after the folder.
    Prompt,
    Out,
    Err,
    /// The terminal's own remarks (stopped, background processes, …).
    Note,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Line {
    pub text: SharedString,
    pub kind: Kind,
}

#[derive(Default)]
pub(super) struct Session {
    /// Simulated shell: the folder relative to the project root (`""` = root).
    /// Process runner: the absolute folder the next command runs in.
    pub cwd: String,
    /// The input's text while another project's session is shown.
    pub draft: String,
    lines: VecDeque<Line>,
    /// How many lines are gone from the front (the limit, a clear): the first one is the line with this number.
    dropped: usize,
    /// The unfinished last line of a running command, raw (a `\r` or an
    /// escape sequence may continue in the next chunk): (text, from stderr).
    open: Option<(String, bool)>,
    history: VecDeque<String>,
    cursor: Option<usize>,
    unsent: String,
    /// Bumped on every transcript change (the view caches its widest row).
    pub revision: u64,
}

impl Session {
    /// Rows to render: the finished lines, then the open one.
    pub fn rows(&self) -> usize { self.lines.len() + usize::from(self.open.is_some()) }

    /// The number of the first row; it never means another line.
    pub fn first(&self) -> usize { self.dropped }

    pub fn row(&self, ix: usize) -> Option<Line> {
        match self.lines.get(ix) {
            Some(line) => Some(line.clone()),
            None if ix == self.lines.len() => {
                self.open.as_ref().map(|(text, err)| Line { text: clean(text).into(), kind: if *err { Kind::Err } else { Kind::Out } })
            }
            None => None,
        }
    }

    /// Index of the widest row (by characters), for horizontal scrolling.
    pub fn widest_row(&self) -> Option<usize> {
        let lines = self.lines.iter().map(|l| l.text.chars().count());
        let open = self.open.iter().map(|(t, _)| clean(t).chars().count());
        lines.chain(open).enumerate().max_by_key(|(_, n)| *n).map(|(ix, _)| ix)
    }

    pub fn is_empty(&self) -> bool { self.rows() == 0 }

    /// Add `text` (split into lines) as finished rows of `kind`.
    pub fn push(&mut self, kind: Kind, text: &str) {
        self.close_open();
        for line in text.split('\n') {
            self.push_line(kind, clean(line));
        }
        self.revision += 1;
    }

    /// Add a chunk of a running command's output. Partial lines stay open
    /// until their newline; `\r` rewrites the open line (progress bars);
    /// terminal escape sequences are dropped.
    pub fn stream(&mut self, text: &str, stderr: bool) {
        if text.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|(_, err)| *err != stderr) {
            self.close_open();
        }
        let (mut current, _) = self.open.take().unwrap_or_default();
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            current.push_str(part);
            // The text after the last `\r` replaces the line. Trailing ones wait:
            // CRLF keeps the line, other text after them replaces it.
            let body = current.trim_end_matches('\r').len();
            if let Some(ix) = current[..body].rfind('\r') {
                current.drain(..=ix);
            }
            let complete = parts.peek().is_some();
            if complete || current.len() > LINE_CHARS * 4 {
                current.truncate(current.trim_end_matches('\r').len());
                self.push_line(if stderr { Kind::Err } else { Kind::Out }, clean(&current));
                current.clear();
            }
        }
        if !current.is_empty() {
            self.open = Some((current, stderr));
        }
        self.revision += 1;
    }

    /// Finish the open line (the command ended).
    pub fn end_stream(&mut self) {
        if self.open.is_some() {
            self.close_open();
            self.revision += 1;
        }
    }

    pub fn clear(&mut self) {
        self.dropped += self.rows();
        self.lines.clear();
        self.open = None;
        self.revision += 1;
    }

    /// The transcript as plain text.
    pub fn transcript(&self) -> String {
        let open = self.open.as_ref().map(|(text, _)| clean(text));
        let out: Vec<&str> = self.lines.iter().map(|l| l.text.as_ref()).chain(open.as_deref()).collect();
        out.join("\n")
    }

    /// Remember a submitted command (repeats are kept once) and reset recall.
    pub fn remember(&mut self, line: &str) {
        self.cursor = None;
        self.unsent.clear();
        if self.history.back().is_none_or(|previous| previous != line) {
            if self.history.len() == HISTORY_LIMIT {
                self.history.pop_front();
            }
            self.history.push_back(line.to_owned());
        }
    }

    /// The history, oldest first (what the widget saves with the layout).
    pub fn history_entries(&self) -> impl Iterator<Item = &String> { self.history.iter() }

    /// Replace the history with saved entries (already bounded by the caller; cut again here).
    pub fn load_history(&mut self, entries: Vec<String>) {
        let skip = entries.len().saturating_sub(HISTORY_LIMIT);
        self.history = entries.into_iter().skip(skip).collect();
        self.cursor = None;
    }

    /// The `history` command's output.
    pub fn history_text(&self) -> String {
        self.history.iter().enumerate().map(|(i, s)| format!("{:>3}  {s}", i + 1)).collect::<Vec<_>>().join("\n")
    }

    /// Up (`previous`) / Down through the history; Down past the newest entry
    /// gives back what was being typed.
    pub fn recall(&mut self, previous: bool, current: &str) -> Option<String> {
        let index = match (self.cursor, previous) {
            (None, true) => {
                let last = self.history.len().checked_sub(1)?;
                self.unsent = current.to_string();
                last
            }
            (None, false) => return None,
            (Some(n), true) => n.saturating_sub(1),
            (Some(n), false) if n + 1 == self.history.len() => {
                self.cursor = None;
                return Some(std::mem::take(&mut self.unsent));
            }
            (Some(n), false) => n + 1,
        };
        self.cursor = Some(index);
        self.history.get(index).cloned()
    }

    #[cfg(test)]
    pub fn history_len(&self) -> usize { self.history.len() }

    fn close_open(&mut self) {
        if let Some((text, err)) = self.open.take() {
            self.push_line(if err { Kind::Err } else { Kind::Out }, clean(&text));
        }
    }

    fn push_line(&mut self, kind: Kind, text: String) {
        if self.lines.len() == LINE_LIMIT {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(Line { text: text.into(), kind });
    }
}

/// Drop terminal escape sequences (CSI, OSC and two-byte escapes) and other
/// control characters, expand tabs (8 columns) and cut overlong lines.
pub(super) fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut width = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte @..~.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => {
                let pad = 8 - width % 8;
                out.extend(std::iter::repeat_n(' ', pad));
                width += pad;
            }
            c if c.is_control() => {}
            c => {
                out.push(c);
                width += 1;
            }
        }
        if width >= LINE_CHARS {
            out.push('…');
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(s: &Session) -> Vec<String> { (0..s.rows()).filter_map(|ix| s.row(ix)).map(|l| l.text.to_string()).collect() }

    #[test]
    fn streamed_output_joins_partial_lines_and_handles_carriage_returns() {
        let mut s = Session::default();
        s.stream("hel", false);
        assert_eq!(texts(&s), ["hel"]);
        s.stream("lo\nwor", false);
        assert_eq!(texts(&s), ["hello", "wor"]);
        s.stream("ld\r\n10%\r50%\r100%\n", false);
        assert_eq!(texts(&s), ["hello", "world", "100%"]);
        s.stream("oops", true);
        s.stream("done\n", false);
        assert_eq!(s.row(3).unwrap().kind, Kind::Err);
        assert_eq!(texts(&s), ["hello", "world", "100%", "oops", "done"]);
        s.stream("tail", false);
        s.end_stream();
        assert_eq!(s.transcript(), "hello\nworld\n100%\noops\ndone\ntail");
        // A `\r` or an escape split across chunks.
        s.clear();
        s.stream("50%\r", false);
        assert_eq!(texts(&s), ["50%"]);
        s.stream("60%\r", false);
        assert_eq!(texts(&s), ["60%"]);
        s.stream("\nnext\r", false);
        s.stream("\n\u{1b}[3", false);
        s.stream("1mred\u{1b}[0m\n", false);
        assert_eq!(texts(&s), ["60%", "next", "red"]);
    }

    #[test]
    fn escapes_and_tabs_are_cleaned() {
        assert_eq!(clean("\u{1b}[1;31mred\u{1b}[0m plain"), "red plain");
        assert_eq!(clean("\u{1b}]0;title\u{7}after"), "after");
        assert_eq!(clean("\u{1b}]8;;http://x\u{1b}\\link"), "link");
        assert_eq!(clean("a\tb"), "a       b");
        assert_eq!(clean("bell\u{7}"), "bell");
        assert_eq!(clean(&"x".repeat(LINE_CHARS + 50)).chars().count(), LINE_CHARS + 1);
    }

    #[test]
    fn transcript_is_bounded_and_widest_row_is_found() {
        let mut s = Session::default();
        for n in 0..LINE_LIMIT + 10 {
            s.push(Kind::Out, &n.to_string());
        }
        assert_eq!(s.rows(), LINE_LIMIT);
        assert_eq!(s.row(0).unwrap().text.as_ref(), "10");
        s.clear();
        s.push(Kind::Prompt, "a");
        s.push(Kind::Out, "longest line");
        s.stream("mid", false);
        assert_eq!(s.widest_row(), Some(1));
    }

    #[test]
    fn recall_preserves_draft_and_bounds_history() {
        let mut s = Session::default();
        s.remember("echo hey");
        s.remember("clear");
        assert_eq!(s.recall(true, "partial").as_deref(), Some("clear"));
        assert_eq!(s.recall(true, "clear").as_deref(), Some("echo hey"));
        assert_eq!(s.recall(false, "echo hey").as_deref(), Some("clear"));
        assert_eq!(s.recall(false, "clear").as_deref(), Some("partial"));
        for n in 0..500 {
            s.remember(&format!("echo {n}"));
        }
        assert_eq!(s.history_len(), HISTORY_LIMIT);
        assert_eq!(s.recall(true, "").as_deref(), Some("echo 499"));
        assert!(s.history_text().starts_with("  1  echo 372"));
    }
}
