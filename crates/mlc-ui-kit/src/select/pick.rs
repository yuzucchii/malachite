//! What of a text a pointer means, and what a selected part of it copies: pure functions on strings.

use std::ops::Range;

use gpui::SharedString;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

/// How many spaces a tab is drawn as in code.
const TAB: usize = 4;

/// One selectable text: what is drawn, and how it is copied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Piece {
    /// As drawn.
    pub(super) text: SharedString,
    /// What it stands for, when that differs from what is drawn.
    pub(super) source: Option<SharedString>,
    /// What a copy puts between the text before it and this one.
    pub(super) gap: &'static str,
    /// What is drawn beside its start and belongs to it: the marker of a list item.
    pub(super) lead: SharedString,
    /// The code block it is a part of, among the texts of its row (0: none).
    pub(super) block: u64,
    /// Its lines are lines (code, output), not one paragraph that wraps.
    pub(super) lines: bool,
}

impl Piece {
    /// A paragraph.
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into(), gap: "\n\n", ..Self::default() }
    }

    /// Lines of code or output.
    pub fn code(text: impl Into<SharedString>) -> Self {
        Self { gap: "\n", lines: true, ..Self::new(text) }
    }

    /// What the drawn text stands for. The two may differ in three ways: a tab is drawn as four spaces, an empty line as one
    /// space, and a very long line may be cut short (selecting to its drawn end copies all of it).
    pub fn source(mut self, source: impl Into<SharedString>) -> Self {
        let source = source.into();
        self.source = (source != self.text).then_some(source);
        self
    }

    /// What a copy puts between the text before it and this one (a blank line; a line break for code).
    pub fn gap(mut self, gap: &'static str) -> Self {
        self.gap = gap;
        self
    }

    /// The marker drawn in front of it.
    pub fn lead(mut self, lead: impl Into<SharedString>) -> Self {
        self.lead = lead.into();
        self
    }

    /// The code block it belongs to: "Select all" stays inside.
    pub fn block(mut self, block: u64) -> Self {
        self.block = block;
        self
    }

    /// What `range` of the drawn text copies.
    pub(super) fn copied(&self, range: Range<usize>) -> &str {
        let to = floor(&self.text, range.end);
        let from = floor(&self.text, range.start).min(to);
        match &self.source {
            None => &self.text[from..to],
            Some(source) => &source[self.in_source(source, from, false)..self.in_source(source, to, true)],
        }
    }

    /// The place in `source` of place `at` in the drawn text. Inside of a tab: behind it when `up`, else before it.
    fn in_source(&self, source: &str, at: usize, up: bool) -> usize {
        if at >= self.text.len() {
            return source.len();
        }
        let mut drawn = 0;
        for (ix, c) in source.char_indices() {
            if drawn >= at {
                return ix;
            }
            drawn += if c == '\t' { TAB } else { c.len_utf8() };
            if drawn > at {
                return if up { ix + c.len_utf8() } else { ix };
            }
        }
        source.len()
    }

    /// The word at `at` (the start of a character).
    pub(super) fn word(&self, at: usize) -> Range<usize> {
        word_at(&self.text, at, !self.lines)
    }

    /// The paragraph at `at`: a line of code, else the whole text.
    pub(super) fn paragraph(&self, at: usize) -> Range<usize> {
        if !self.lines {
            return 0..self.text.len();
        }
        let at = floor(&self.text, at);
        let from = self.text[..at].rfind('\n').map_or(0, |i| i + 1);
        from..self.text[at..].find('\n').map_or(self.text.len(), |i| at + i)
    }
}

/// `at`, or the start of the character (as a person sees it: with its accents, a whole emoji) it is inside of.
pub(super) fn floor(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let mut cursor = GraphemeCursor::new(at, text.len(), true);
    match cursor.is_boundary(text, 0) {
        Ok(false) => cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0),
        _ => at,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Word,
    Space,
    Other,
}

fn kind(grapheme: &str) -> Kind {
    match grapheme.chars().next() {
        Some(c) if c.is_alphanumeric() || c == '_' => Kind::Word,
        Some(c) if c.is_whitespace() && c != '\n' => Kind::Space,
        _ => Kind::Other,
    }
}

/// The word, the run of spaces or the single sign at `at`; at the end of a line, the one before it. In prose an apostrophe
/// between letters is part of the word.
fn word_at(text: &str, at: usize, prose: bool) -> Range<usize> {
    let at = floor(text, at);
    let under = text[at..].graphemes(true).next().filter(|g| !g.starts_with(['\n', '\r']));
    let Some(under) = under else {
        return match text[..at].grapheme_indices(true).next_back() {
            Some((before, g)) if g != "\n" => word_at(text, before, prose),
            _ => at..at,
        };
    };
    let what = kind(under);
    if what == Kind::Other {
        return at..at + under.len();
    }
    let letter = |g: Option<&str>| g.and_then(|g| g.chars().next()).is_some_and(char::is_alphabetic);
    let joins = |g: &str, next: Option<&str>| kind(g) == what || (prose && what == Kind::Word && matches!(g, "'" | "’") && letter(next));
    let mut from = at;
    let mut before = text[..at].graphemes(true).rev().peekable();
    while let Some(g) = before.next() {
        if !joins(g, before.peek().copied()) {
            break;
        }
        from -= g.len();
    }
    let mut to = at;
    let mut after = text[at..].graphemes(true).peekable();
    while let Some(g) = after.next() {
        if !joins(g, after.peek().copied()) {
            break;
        }
        to += g.len();
    }
    from..to
}

/// Where place `at` of `old` is in `new`, the same text some moments later: text that streams in grows at its end, and its
/// last words may be read differently once more of them is there (a link that closes, a word that turns bold).
pub(super) fn carried(old: &str, new: &str, at: usize) -> usize {
    let at = floor(old, at);
    let same = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
    if at <= same {
        return floor(new, at);
    }
    let room = old.len().min(new.len()) - same;
    let tail = old.bytes().rev().zip(new.bytes().rev()).take(room).take_while(|(a, b)| a == b).count();
    let behind = old.len() - at;
    if behind <= tail {
        return floor(new, new.len() - behind);
    }
    // In between, what is not there any more was markup.
    let same = floor(new, floor(old, same));
    let mut left = new[same..].chars();
    for was in old[same..at].chars() {
        if left.clone().next() == Some(was) {
            left.next();
        }
    }
    floor(new, new.len() - left.as_str().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, at: usize) -> &str { &text[word_at(text, at, true)] }

    #[test]
    fn words_are_what_a_double_click_means() {
        assert_eq!(word("say hello, you", 6), "hello");
        assert_eq!(word("say hello, you", 9), ",");
        assert_eq!(word("say   hello", 4), "   ");
        assert_eq!(word("I don't know", 3), "don't");
        assert_eq!(word("I don’t know", 8), "don’t");
        assert_eq!(word("the 'word' here", 6), "word");
        assert_eq!(word("snake_case2 = 1", 3), "snake_case2");
        assert_eq!(word("a.b", 0), "a");
        assert_eq!(&"b'x'"[word_at("b'x'", 0, false)], "b", "an apostrophe is a sign in code");
        // At the end of a line the last word is meant, in an empty line nothing.
        assert_eq!(word("one two", 7), "two");
        assert_eq!(word("one two\nthree", 7), "two");
        assert_eq!(word("one\n\ntwo", 4), "");
        assert_eq!(word("", 0), "");
        // Accents that stand on their own, and emoji of several code points.
        assert_eq!(word("cafe\u{301}s ok", 1), "cafe\u{301}s");
        assert_eq!(word("hi 👩‍👩‍👧 yo", 5), "👩‍👩‍👧");
    }

    #[test]
    fn a_place_is_never_inside_a_character() {
        let text = "e\u{301}👩‍👩‍👧x";
        assert_eq!((0..=text.len()).map(|at| floor(text, at)).collect::<std::collections::BTreeSet<_>>(), [0, 3, text.len() - 1, text.len()].into());
        assert_eq!(floor("ab", 9), 2);
    }

    #[test]
    fn code_is_copied_as_it_was_written() {
        let line = Piece::code("    let x = 1;        // y").source("\tlet x = 1;\t\t// y");
        assert_eq!(line.copied(0..usize::MAX), "\tlet x = 1;\t\t// y");
        assert_eq!(line.copied(4..14), "let x = 1;");
        assert_eq!(line.copied(0..4), "\t");
        assert_eq!(line.copied(2..7), "\tlet", "half a tab is a tab");
        assert_eq!(Piece::code(" ").source("").copied(0..1), "", "an empty line is drawn as a space");
        assert_eq!(Piece::code("abc").source("abcdef").copied(1..3), "bcdef", "a line that is cut short");
        assert_eq!(Piece::code("abc").source("abcdef").copied(1..2), "b");
        assert_eq!(Piece::new("x\u{301}y").copied(1..4), "x\u{301}y", "no half character");
        #[allow(clippy::reversed_empty_ranges)]
        let backwards = 2..1;
        assert_eq!(Piece::new("abc").copied(backwards), "");
    }

    #[test]
    fn a_paragraph_is_a_line_only_in_code() {
        assert_eq!(Piece::new("one\ntwo").paragraph(1), 0..7);
        assert_eq!(Piece::code("one\ntwo\nthree").paragraph(5), 4..7);
        assert_eq!(Piece::code("one\ntwo").paragraph(3), 0..3);
    }

    #[test]
    fn a_place_stays_on_its_words_while_the_text_grows() {
        assert_eq!(carried("one tw", "one two three", 6), 6);
        assert_eq!(carried("one tw", "one two three", 2), 2);
        // "[here](htt" becomes the link "here" once it closes, and more follows.
        assert_eq!(carried("see [here](htt", "see here now", 3), 3);
        assert_eq!(carried("see [here](htt", "see here now", 6), 5);
        assert_eq!(carried("see [here](htt", "see here now", 9), 8);
        // Something before it goes away.
        assert_eq!(carried("so **bold wo", "so bold words, yes", 5), 3);
        assert_eq!(carried("so **bold wo", "so bold words, yes", 9), 7);
        assert_eq!(carried("né **é", "né é and", 6), 4);
        assert_eq!(carried("**bold and more", "bold and more", 6), 4);
        assert_eq!(carried("abc", "", 2), 0);
        assert_eq!(carried("", "abc", 0), 0);
    }
}
