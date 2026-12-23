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
    history: VecDeque<String>,
    cursor: Option<usize>,
    unsent: String,
    /// Bumped on every transcript change (the view caches its widest row).
    pub revision: u64,
}

impl Session {
    pub fn rows(&self) -> usize { self.lines.len() }

    /// The number of the first row; it never means another line.
    pub fn first(&self) -> usize { self.dropped }

    pub fn row(&self, ix: usize) -> Option<Line> { self.lines.get(ix).cloned() }

    /// Index of the widest row (by characters), for horizontal scrolling.
    pub fn widest_row(&self) -> Option<usize> {
        self.lines.iter().map(|l| l.text.chars().count()).enumerate().max_by_key(|(_, n)| *n).map(|(ix, _)| ix)
    }

    pub fn is_empty(&self) -> bool { self.rows() == 0 }

    /// Add `text` (split into lines) as finished rows of `kind`.
    pub fn push(&mut self, kind: Kind, text: &str) {
        for line in text.split('\n') {
            self.push_line(kind, clean(line));
        }
        self.revision += 1;
    }

    pub fn clear(&mut self) {
        self.dropped += self.rows();
        self.lines.clear();
        self.revision += 1;
    }

    /// The transcript as plain text.
    pub fn transcript(&self) -> String {
        self.lines.iter().map(|l| l.text.as_ref()).collect::<Vec<&str>>().join("\n")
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
        s.push(Kind::Out, "mid");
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
