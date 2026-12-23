//! Where a text that is still being written may be divided (docs/specs/live-turn.md §4).
//!
//! A turn is cut while a text part is streaming: `reached` bytes of it are on screen above the message that cut it.
//! They stay there, and so does the rest of the sentence in progress. [`settle`] finds the first place at or after
//! `reached` where the text can go on in another block without anybody noticing: the start of a sentence of plain
//! prose, of a paragraph, of a list item, or of whatever follows a table, a quote or a code fence.
//!
//! The rule is *online*: whether a place is a break depends only on the text up to and including the first visible
//! character after it. So a break never moves once it is found however much text follows, and no character is ever
//! shown on one side first and on the other later.
//!
//! When in doubt it says no: the text then goes on in the old block until the next sure place (at the latest the next
//! paragraph). It never divides a word, an emphasis, a link, an inline code, a fence, a table, a quote, words in quotation
//! marks, HTML or a list item, and never where the new block would read differently: a sentence that begins with `- ` or
//! `# ` is a list or a heading at the start of a block. `mlc-ui-chat/tests/settle.rs` holds it against the parser the
//! chat draws with.

/// Abbreviations that a full stop does not end a sentence after (besides `e.g.`, `U.S.` and initials).
const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "dr", "prof", "st", "vs", "etc", "cf", "al", "fig", "vol", "pp", "ca", "approx", "incl", "resp", "nr", "bzw", "usw", "ggf", "evtl",
];

/// The first place at or after `reached` where `text` may be divided. `None`: not written yet, all of it so far belongs
/// to the old block. `reached == 0`: nothing of it was shown, so all of it goes to the new one.
pub fn settle(text: &str, reached: usize) -> Option<usize> { settle_all(text, &[reached])[0] }

/// [`settle`] for several cuts of one text, `reached` ascending, in one pass over it.
pub fn settle_all(text: &str, reached: &[usize]) -> Vec<Option<usize>> {
    let mut s = Scan { text, reached, out: Vec::with_capacity(reached.len()) };
    s.offer(0);
    s.run();
    s.out.resize(reached.len(), None);
    s.out
}

struct Scan<'a> {
    text: &'a str,
    reached: &'a [usize],
    out: Vec<Option<usize>>,
}

/// What the lines so far are part of.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Block {
    /// Between two blocks: the start, after a blank line, a heading, a rule or a closed fence.
    Between,
    /// Also a table (`Inline::whole`).
    Paragraph(Inline),
    /// A quote. `open`: it ends with a paragraph, which the next line goes on with, also without a `>`.
    Quote { open: bool },
    /// Nothing else begins in it until it ends.
    Html(HtmlEnd),
    /// Code by indentation: ends at the first line that is not indented (blank lines don't end it).
    Indented,
    /// An outermost list. Lines indented to `content` are inside its current item.
    List { marker: Marker, content: usize },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Marker {
    Bullet(u8),
    /// The number the renderer gives the next item. `None`: the writer numbers otherwise (1. 1. 1.).
    Number { next: Option<u64> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HtmlEnd {
    Blank,
    /// The line that contains one of these (blank lines don't end it).
    Mark(&'static [&'static str]),
}

/// An open code fence.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fence {
    mark: u8,
    len: usize,
    /// Where the text of the list item it is in begins (0 outside of lists).
    base: usize,
}

impl Fence {
    /// Whether `line`, indented by `indent`, closes it. Further in it is a line of the code.
    fn closed_by(&self, line: &str, indent: usize) -> bool {
        let n = line.bytes().take_while(|b| *b == self.mark).count();
        indent <= self.base + 3 && n >= self.len && line[n..].trim().is_empty()
    }
}

/// The inline state of a paragraph up to the last visible character.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Inline {
    /// Length of the backtick run that opened a code span (0: none is open).
    code: usize,
    strong: bool,
    emphasis: bool,
    strike: bool,
    square: u32,
    round: u32,
    /// The marks that can end the quotation in progress.
    said: Option<&'static str>,
    /// It is drawn as one: a table (or what may be the header of one), or it begins with a tag.
    whole: bool,
    /// The last word ended a sentence (closing quotes, brackets and emphasis may follow).
    ended: bool,
    /// ... with a full stop that needs no space after it (。！？).
    ended_wide: bool,
    /// ... with a colon (counts only at the end of a line: a list or a code block follows).
    colon: bool,
}

impl Inline {
    /// Nothing is open that a break would tear apart.
    fn balanced(&self) -> bool {
        self.code == 0 && !self.strong && !self.emphasis && !self.strike && self.square == 0 && self.round == 0 && self.said.is_none() && !self.whole
    }
}

/// Whether a sentence can begin with `c` (a small letter goes on with one: "approx. five", "e.g. this").
fn begins(c: char) -> bool { !c.is_lowercase() }

/// Whether `c` in the middle of a line is text, but at the start of a block may be a mark that is not shown (a heading, a
/// quote, a list, a rule, a fence, a table, a link's address) or HTML.
fn marks_a_block(c: char) -> bool { matches!(c, '#' | '>' | '-' | '+' | '*' | '_' | '`' | '~' | '|' | '<' | '[') || c.is_ascii_digit() }

/// The marks that can end a quotation which `c` begins after `prev`.
fn quotation(c: char, prev: Option<char>) -> Option<&'static str> {
    let opens = prev.is_none_or(|p| p.is_whitespace() || matches!(p, '(' | '[' | '*' | '_' | '~' | '/' | '-' | '–' | '—'));
    match c {
        '"' | '”' | '»' | '\'' | '’' | '›' if !opens => None,
        '"' => Some("\""),
        '”' => Some("”"),
        '“' => Some("”"),
        '„' => Some("“”"),
        '«' => Some("»"),
        '»' => Some("«"),
        '\'' => Some("'"),
        '’' => Some("’"),
        '‘' => Some("’"),
        '‚' => Some("‘’"),
        '‹' => Some("›"),
        '›' => Some("‹"),
        '「' => Some("」"),
        '『' => Some("』"),
        _ => None,
    }
}

/// Whether `c` between `prev` and `next` ends the quotation that one of `marks` ends. An apostrophe does not: not the one
/// in "isn't", and the one in "the dogs' bowl" may be either, so the quotation goes on until a mark that is sure.
fn ends_quotation(marks: &str, c: char, prev: Option<char>, next: Option<char>) -> bool {
    if !marks.contains(c) || !matches!(c, '\'' | '’') {
        return marks.contains(c);
    }
    let in_word = prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric);
    let plural = matches!(prev, Some('s' | 'S')) && next.is_none_or(char::is_whitespace);
    !in_word && !plural && prev.is_some_and(|p| !p.is_whitespace())
}

fn closes(c: char) -> bool {
    matches!(c, ')' | ']' | '"' | '\'' | '”' | '’' | '»' | '›' | '」' | '』' | '）' | '］' | '】' | '》' | '〉' | '〕')
}

/// Whether the full stop after `word` abbreviates it rather than ending a sentence.
fn abbreviates(word: &str) -> bool {
    let word = word.trim_start_matches(|c: char| !c.is_alphanumeric());
    if word.ends_with('.') {
        return false; // "wait..."
    }
    let mut pieces = word.split('.').peekable();
    let letters = pieces.peek().is_some_and(|p| !p.is_empty()) && pieces.all(|p| p.chars().count() == 1 && p.chars().all(char::is_alphabetic));
    letters || ABBREVIATIONS.iter().any(|a| word.eq_ignore_ascii_case(a))
}

/// A line's list marker: `(marker, width of the marker and the space after it)`.
fn list_marker(line: &str) -> Option<(Marker, usize)> {
    let b = line.as_bytes();
    let (marker, len) = match *b.first()? {
        c @ (b'-' | b'*' | b'+') => (Marker::Bullet(c), 1),
        c if c.is_ascii_digit() => {
            let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
            if digits > 9 || !matches!(b.get(digits), Some(b'.' | b')')) {
                return None;
            }
            (Marker::Number { next: Some(line[..digits].parse::<u64>().ok()? + 1) }, digits + 1)
        }
        _ => return None,
    };
    let spaces = b[len..].iter().take_while(|c| matches!(c, b' ' | b'\t')).count();
    match spaces {
        0 if b.len() > len => None,
        0 => Some((marker, len + 1)),
        1..=4 => Some((marker, len + spaces)),
        _ => Some((marker, len + 1)),
    }
}

/// `---`, `***`, `_ _ _`.
fn is_rule(line: &str) -> bool {
    let mut marks = line.bytes().filter(|b| !matches!(b, b' ' | b'\t' | b'\r'));
    let Some(first) = marks.next().filter(|b| matches!(b, b'-' | b'*' | b'_')) else { return false };
    let mut n = 1;
    for b in marks {
        if b != first {
            return false;
        }
        n += 1;
    }
    n >= 3
}

fn is_heading(line: &str) -> bool {
    let marks = line.bytes().take_while(|b| *b == b'#').count();
    (1..=6).contains(&marks) && line.as_bytes().get(marks).is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// The fence a line opens in a block whose text begins at `base`.
fn fence_of(line: &str, base: usize) -> Option<Fence> {
    let mark = *line.as_bytes().first().filter(|b| matches!(b, b'`' | b'~'))?;
    let len = line.bytes().take_while(|b| *b == mark).count();
    // "```a``` b" is inline code in a paragraph.
    (len >= 3 && !(mark == b'`' && line[len..].contains('`'))).then_some(Fence { mark, len, base })
}

/// Tags that begin a block of HTML wherever a line begins with them.
const HTML_BLOCKS: &[&str] = &[
    "address", "article", "aside", "base", "basefont", "blockquote", "body", "caption", "center", "col", "colgroup", "dd", "details", "dialog", "dir", "div",
    "dl", "dt", "fieldset", "figcaption", "figure", "footer", "form", "frame", "frameset", "h1", "h2", "h3", "h4", "h5", "h6", "head", "header", "hr", "html",
    "iframe", "legend", "li", "link", "main", "menu", "menuitem", "nav", "noframes", "ol", "optgroup", "option", "p", "param", "search", "section", "summary",
    "table", "tbody", "td", "tfoot", "th", "thead", "title", "tr", "track", "ul",
];

/// The block of HTML a line opens, and what ends it.
fn html_of(line: &str, in_paragraph: bool) -> Option<HtmlEnd> {
    let rest = line.strip_prefix('<')?;
    let marked: [(&str, &[&str]); 4] = [("!--", &["-->"]), ("?", &["?>"]), ("![CDATA[", &["]]>"]), ("!", &[">"])];
    if let Some((_, end)) = marked.iter().find(|(m, _)| rest.starts_with(m) && (*m != "!" || rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()))) {
        return Some(HtmlEnd::Mark(end));
    }
    let closing = rest.starts_with('/');
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let name = &rest[..rest.bytes().take_while(u8::is_ascii_alphanumeric).count()];
    let after = &rest[name.len()..];
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let is = |tags: &[&str]| tags.iter().any(|t| name.eq_ignore_ascii_case(t));
    let ends = after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == '>');
    if ends && !closing && is(&["pre", "script", "style", "textarea"]) {
        return Some(HtmlEnd::Mark(&["</pre>", "</script>", "</style>", "</textarea>"]));
    }
    if (ends || after.starts_with("/>")) && is(HTML_BLOCKS) {
        return Some(HtmlEnd::Blank);
    }
    // Any other tag, if it is alone on its line and no text goes on with it.
    let alone = after.starts_with(|c: char| c.is_whitespace() || matches!(c, '>' | '/' | '-')) && after.trim_end().ends_with('>');
    (alone && !in_paragraph && after.matches('>').count() == 1).then_some(HtmlEnd::Blank)
}

fn ends_html(line: &str, marks: &[&str]) -> bool {
    let line = line.to_ascii_lowercase();
    marks.iter().any(|m| line.contains(&m.to_ascii_lowercase()))
}

impl Scan<'_> {
    /// The text may be divided at `at`.
    fn offer(&mut self, at: usize) {
        while let Some(&r) = self.reached.get(self.out.len())
            && r <= at
        {
            self.out.push(Some(at));
        }
    }

    fn done(&self) -> bool { self.out.len() == self.reached.len() }

    fn run(&mut self) {
        let mut block = Block::Between;
        // The open fence, and the block to go on with once it is closed.
        let mut fence: Option<(Fence, Block)> = None;
        // Where the text of the open list items begins, outermost first.
        let mut items: Vec<usize> = Vec::new();
        let mut after_blank = false;
        let mut start = 0;
        for raw in self.text.split_inclusive('\n') {
            if self.done() {
                return;
            }
            let ls = start;
            start += raw.len();
            let line = raw.trim_start();
            let line_at = ls + (raw.len() - line.len());
            let line = line.trim_end_matches('\n');
            let indent: usize = raw[..line_at - ls].chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
            if let Some((f, then)) = fence {
                if f.closed_by(line, indent) {
                    (block, fence) = (then, None);
                    after_blank = false;
                }
                continue;
            }
            if let Block::Html(HtmlEnd::Mark(marks)) = block {
                if ends_html(line, marks) {
                    block = Block::Between;
                }
                continue;
            }
            if line.trim().is_empty() {
                after_blank = true;
                if matches!(block, Block::Paragraph(_) | Block::Quote { .. } | Block::Html(_)) {
                    block = Block::Between;
                }
                continue;
            }
            if matches!(block, Block::Html(_)) {
                continue;
            }
            let first = line.chars().next().unwrap_or(' ');
            let blank = std::mem::take(&mut after_blank);

            // 1. May the text be divided in front of this line? Only its indentation and first character count.
            let inside_item = matches!(block, Block::List { content, .. } if indent >= content);
            let here = match block {
                Block::Between | Block::Indented => indent < 4,
                Block::Html(_) | Block::Quote { open: true } => false,
                Block::Quote { open: false } => indent < 4 && first != '>',
                // What cannot begin a block inside a paragraph is text there and must stay text: a number other than 1 (the
                // first digit does not tell which it will be), a link's address, a tag.
                Block::Paragraph(i) => {
                    (i.ended || i.colon) && i.balanced() && indent <= 3 && begins(first) && !matches!(first, '=' | '|' | '[' | '<' | '0'..='9')
                }
                Block::List { .. } if inside_item => false,
                Block::List { marker, .. } => {
                    indent <= 3
                        && match marker {
                            Marker::Bullet(b) => blank || first == char::from(b),
                            // A list numbered 1. 1. 1. is counted by the renderer: it stays whole.
                            Marker::Number { next } if first.is_ascii_digit() => next.is_some_and(|n| n.to_string().starts_with(first)),
                            Marker::Number { .. } => blank,
                        }
                }
            };
            if here {
                self.offer(ls);
            }

            // 2. What is the line part of?
            if inside_item {
                // Only a fence matters: code with less indentation than the item must not look like its end.
                let mut mark = list_marker(line);
                if !blank && mark.is_none() && fence_of(line, 0).is_none() {
                    continue; // text, also when it is indented less than the item it goes on with
                }
                while items.len() > 1 && items.last().is_some_and(|c| *c > indent) {
                    items.pop();
                }
                let (mut at, mut inner) = (indent, line);
                while at <= items.last().map_or(0, |c| c + 3) {
                    if let Some(f) = fence_of(inner, items.last().copied().unwrap_or(0)) {
                        fence = Some((f, block));
                    }
                    let Some((_, width)) = mark else { break };
                    at += width;
                    inner = inner.get(width..).unwrap_or("");
                    items.push(at);
                    mark = list_marker(inner);
                }
                continue;
            }
            let in_paragraph = matches!(block, Block::Paragraph(_));
            // Text goes on with the paragraph of a list item or a quote.
            let lazy = matches!(block, Block::List { .. }) && !blank || block == Block::Quote { open: true };
            if indent >= 4 {
                // Code, or text of the paragraph before it.
                match &mut block {
                    Block::Paragraph(i) => *i = self.sentences(line_at, line, *i),
                    _ if lazy => {}
                    _ => block = Block::Indented,
                }
                continue;
            }
            if let Some(f) = fence_of(line, 0) {
                fence = Some((f, Block::Between));
                continue;
            }
            let underline = in_paragraph && line.trim_end().bytes().all(|b| b == b'=');
            if is_heading(line) || is_rule(line) || underline {
                block = Block::Between;
                continue;
            }
            if let Some((marker, width)) = list_marker(line) {
                // Only "1." interrupts a paragraph.
                let interrupts = matches!(marker, Marker::Bullet(_) | Marker::Number { next: Some(2) });
                if !in_paragraph || interrupts {
                    let marker = match (block, marker) {
                        (Block::List { marker: Marker::Number { next }, .. }, Marker::Number { next: written }) => {
                            Marker::Number { next: written.filter(|n| next == Some(n - 1)) }
                        }
                        _ => marker,
                    };
                    let (mut at, mut inner, mut width) = (indent, line, width);
                    items.clear();
                    loop {
                        at += width;
                        inner = inner.get(width..).unwrap_or("");
                        items.push(at);
                        match list_marker(inner) {
                            Some((_, w)) => width = w,
                            None => break,
                        }
                    }
                    block = Block::List { marker, content: items[0] };
                    if let Some(f) = fence_of(inner, at) {
                        fence = Some((f, block));
                    }
                    continue;
                }
            }
            if let Some(end) = html_of(line, in_paragraph || lazy) {
                block = match end {
                    HtmlEnd::Mark(marks) if ends_html(line, marks) => Block::Between,
                    end => Block::Html(end),
                };
                continue;
            }
            if first == '>' {
                let said = line.trim_start_matches(['>', ' ', '\t']);
                block = Block::Quote { open: !(said.trim().is_empty() || is_heading(said) || is_rule(said) || fence_of(said, 0).is_some()) };
                continue;
            }
            if lazy {
                continue;
            }
            let inline = match block {
                Block::Paragraph(i) => i,
                _ => Inline { whole: first == '<', ..Default::default() },
            };
            block = Block::Paragraph(self.sentences(line_at, line, inline));
        }
    }

    /// Reads one line of a paragraph (it begins at `at` in the text) and offers the sentence starts in it.
    fn sentences(&mut self, at: usize, line: &str, mut s: Inline) -> Inline {
        let mut chars = line.char_indices().peekable();
        let mut prev: Option<char> = None;
        let mut word = 0;
        while let Some((i, c)) = chars.next() {
            if s.code > 0 {
                if c == '`' {
                    let mut n = 1;
                    while chars.next_if(|(_, c)| *c == '`').is_some() {
                        n += 1;
                    }
                    if n == s.code {
                        s.code = 0;
                    }
                }
                (s.ended, s.ended_wide, s.colon) = (false, false, false);
                prev = Some(c);
                continue;
            }
            if c.is_whitespace() {
                prev = Some(c);
                word = i + c.len_utf8();
                continue;
            }
            let spaced = prev.is_some_and(char::is_whitespace);
            let next = (s.ended && spaced && begins(c)) || (s.ended_wide && !closes(c) && !matches!(c, '。' | '！' | '？'));
            if next && s.balanced() && !marks_a_block(c) {
                self.offer(at + i);
            }
            match c {
                '\\' => {
                    chars.next();
                    (s.ended, s.ended_wide, s.colon) = (false, false, false);
                }
                '`' => {
                    let mut n = 1;
                    while chars.next_if(|(_, c)| *c == '`').is_some() {
                        n += 1;
                    }
                    s.code = n;
                }
                '*' | '_' | '~' => {
                    let mut n = 1;
                    while chars.next_if(|(_, x)| *x == c).is_some() {
                        n += 1;
                    }
                    let next = chars.peek().map(|(_, c)| *c);
                    let opens = next.is_some_and(|c| !c.is_whitespace());
                    let ends = prev.is_some_and(|c| !c.is_whitespace());
                    let inside_word = c == '_' && prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric);
                    if !inside_word {
                        let turn = |on: &mut bool| {
                            if *on && ends {
                                *on = false;
                            } else if opens {
                                *on = true;
                            }
                        };
                        match (c, n) {
                            ('~', 1) => {}
                            ('~', _) => turn(&mut s.strike),
                            (_, 1) => turn(&mut s.emphasis),
                            (_, 2) => turn(&mut s.strong),
                            _ => {
                                turn(&mut s.strong);
                                turn(&mut s.emphasis);
                            }
                        }
                    }
                }
                '.' | '!' | '?' | '…' => {
                    s.ended = c != '.' || !abbreviates(&line[word.min(i)..i]);
                    (s.ended_wide, s.colon) = (false, false);
                }
                '。' | '！' | '？' => (s.ended, s.ended_wide, s.colon) = (true, true, false),
                ':' | '：' => (s.ended, s.ended_wide, s.colon) = (false, false, true),
                _ => {
                    let said = s.said.is_some_and(|marks| ends_quotation(marks, c, prev, chars.peek().map(|(_, c)| *c)));
                    match c {
                        '[' => s.square += 1,
                        ']' => s.square = s.square.saturating_sub(1),
                        '(' | '（' | '［' | '【' | '《' | '〈' | '〔' => s.round += 1,
                        ')' | '）' | '］' | '】' | '》' | '〉' | '〕' => s.round = s.round.saturating_sub(1),
                        '|' => s.whole = true,
                        _ if said => s.said = None,
                        _ if s.said.is_none() => s.said = quotation(c, prev),
                        _ => {}
                    }
                    // A quote opens a sentence as often as it closes one: only one right after the end closes it.
                    if !(closes(c) || said) || spaced {
                        (s.ended, s.ended_wide, s.colon) = (false, false, false);
                    }
                }
            }
            prev = Some(c);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with `^` where it was cut, as `old | new`.
    fn cut(text: &str) -> (String, String) {
        let reached = text.find('^').expect("a ^ in the text");
        let text = text.replacen('^', "", 1);
        let at = settle(&text, reached).unwrap_or(text.len());
        assert!(at >= reached && text.is_char_boundary(at));
        (text[..at].to_string(), text[at..].to_string())
    }

    #[track_caller]
    fn check(text: &str, new: &str) {
        let (old, got) = cut(text);
        assert_eq!(got, new, "old side: {old:?}");
    }

    #[test]
    fn the_sentence_in_progress_ends_in_the_old_block() {
        check("The quick bro^wn fox jumps. The dog sleeps.", "The dog sleeps.");
        check("The quick brown fox jumps.^ The dog sleeps.", "The dog sleeps.");
        check("The quick brown fox jumps^. The dog sleeps.", "The dog sleeps.");
        check("One. T^wo. Three.", "Three.");
        check("Is it? ^Yes! Good.", "Yes! Good.");
        check("He said \"st^op.\" Then he left.", "Then he left.");
        check("It is **do^ne.** Next step.", "Next step.");
        check("(See th^e notes.) Next step.", "Next step.");
        check("Let me ch^eck... Found it.", "Found it.");
        check("終わ^りました。次に進みます。", "次に進みます。");
        check("「終わ^りました。」次に進みます。", "次に進みます。");
        // No end yet: everything stays.
        check("The quick bro^wn fox jumps over the", "");
        check("The quick bro^wn fox jumps.  \n", "");
    }

    #[test]
    fn a_full_stop_is_not_always_the_end() {
        check("We us^e tools, e.g. Ripgrep. Then we stop.", "Then we stop.");
        check("We us^e approx. five. Then we stop.", "Then we stop.");
        check("As^k Dr. Smith. Then go on.", "Then go on.");
        check("Versio^n 3.5 is out. Then go on.", "Then go on.");
        check("Se^e main.rs. Then go on.", "Then go on.");
        check("The U.^S. Army came. Then it left.", "Then it left.");
        check("No^te: This is one sentence. Two.", "Two.");
    }

    #[test]
    fn spans_are_never_torn() {
        check("a^ **bold. Still bold** end. Next.", "Next.");
        check("a^ [link. Still link](https://x.y/a.b) end. Next.", "Next.");
        check("a^ `code. Still code` end. Next.", "Next.");
        check("a^ ``co`de. Still code`` end. Next.", "Next.");
        check("a^ ~~gone. Still gone~~ end. Next.", "Next.");
        check("a^ (one. Two.) end. Next.", "Next.");
        check("a^ snake_case_name end. Next.", "Next.");
        // An asterisk nobody closes: the paragraph stays whole.
        check("a^ *open end. Next.\n\nPara.", "Para.");
        check("a^ \\*literal end. Next.", "Next.");
    }

    #[test]
    fn paragraphs_and_lines() {
        check("one tw^o three\n\nfour five", "four five");
        check("one tw^o three\nfour five. Six.", "Six.");
        check("One tw^o.\nThree four.", "Three four.");
        check("# Head^ing. Still heading\nText.", "Text.");
        check("Tex^t:\n```rust\nfn x() {}\n```\n", "```rust\nfn x() {}\n```\n");
        check("Tex^t:\n- a\n- b\n", "- a\n- b\n");
        check("Tex^t\n\n---\n\nMore", "---\n\nMore");
    }

    #[test]
    fn code_fences_stay_whole() {
        check("```rust\nlet a^ = 1;\n\nlet b = 2. Two;\n```\nAfter.", "After.");
        check("```\na^\n~~~\n\nb\n```\n\nAfter.", "After.");
        check("````\na^\n```\n\nb\n````\nAfter.", "After.");
        check("```\na^\n\nB. C.", "");
        check("a^b\n\n```x``` is code. Next.", "```x``` is code. Next.");
        check("    co^de. More\n\n    code. More\n\nAfter.", "After.");
    }

    #[test]
    fn tables_and_quotes_stay_whole() {
        check("| a^ | b |\n|---|---|\n| 1. X | 2 |\n\nAfter.", "After.");
        check("a^ | b\n---|---\n1. | 2\n\nAfter.", "After.");
        check("> quo^te. More.\n> again\n\nAfter.", "After.");
        check("Results^:\n| a | b |\n|---|---|\n| 1 | 2 |\n\nAfter.", "After.");
    }

    #[test]
    fn lists_are_divided_between_items_only() {
        check("- on^e. Still one\n- two\n- three", "- two\n- three");
        check("- on^e\n\n  still one\n\n- two", "- two");
        check("- on^e\n  - nested\n  - nested too\n- two", "- two");
        check("- on^e\nlazy. More\n- two", "- two");
        check("- on^e\n\nAfter.", "After.");
        check("- on^e\n  ```\n- not an item\n\nnot after\n  ```\n- two", "- two");
        check("- ```\n  x^\n- y\n  ```\n- two", "- two");
        check("1. on^e\n2. two\n3. three", "2. two\n3. three");
        check("1. on^e\n   more\n2. two", "2. two");
        // Numbered 1. 1. 1.: the renderer counts, so the list stays whole.
        check("1. on^e\n1. two\n1. three\n\nAfter.", "After.");
        check("  - on^e\n  - two\n    - nested", "  - two\n    - nested");
    }

    /// A line of ``` that is indented by more than three is code, not the end of it.
    #[test]
    fn an_indented_fence_in_code_does_not_close_it() {
        check("```rust\nlet a^ = 1;\n    ```\n    let b. Two\n```\nAfter it. Good.", "After it. Good.");
        check("- one^:\n  ```\n  a\n      ```\n  b. C\n  ```\n- two", "- two");
    }

    /// The end of a quotation in a block of its own reads as the writer's own words.
    #[test]
    fn a_quotation_is_not_cut_in_two() {
        check("> They s^aid. More\nof the same. And more.\n\nAfter.", "After.");
        check("> They s^aid. More\n    of the same.\n\nAfter.", "After.");
        check("> They s^aid.\n>\nAfter it.", "After it.");
        check("He sa^id \"it is. Broken. Now\" to us. We agreed.", "We agreed.");
        check("He sa^id “It is. Broken” to us. We agreed.", "We agreed.");
        check("Er sa^gte „Es ist. Kaputt“ dazu. Gut.", "Gut.");
        check("「は^い。そうです。」次に進みます。", "次に進みます。");
        check("Jes^t „Tak. Nie. Może” i idzie. Dobrze.", "Dobrze.");
        check("Er sa^gte „Es ist.“ Gut.", "Gut.");
    }

    #[test]
    fn a_quotation_in_single_marks_is_not_cut_in_two() {
        check("He sa^id 'it is. Broken. Now' to us. We agreed.", "We agreed.");
        check("He sa^id ‘it is. Broken. Now’ to us. We agreed.", "We agreed.");
        check("He sa^id 'it is.' We agreed.", "We agreed.");
        check("Er sa^gte ‚Es ist. Kaputt‘ dazu. Gut.", "Gut.");
        check("Il di^t ‹C'est. Fini› et part. Bon.", "Bon.");
        // An apostrophe in a word ends no quotation, and outside of one it begins none.
        check("He sa^id 'it isn't. Broken' to us. We agreed.", "We agreed.");
        check("He sa^id ‘it isn’t. Broken’ to us. We agreed.", "We agreed.");
        check("It isn't do^ne. The dogs' bowl isn’t. We agreed.", "The dogs' bowl isn’t. We agreed.");
        // The plural's apostrophe may be the end of a quotation or not: the next mark tells.
        check("He sa^id 'the dogs' bowl. Is empty' to us. We agreed.", "We agreed.");
        check("Sa^y 'yes' or 'no'. We agreed.", "We agreed.");
        check("Sa^y 'yes'. We agreed.", "We agreed.");
        check("Sa^y 'yes' to it. We agreed.\n\nAfter.", "After.");
    }

    #[test]
    fn full_width_brackets_are_not_cut_in_two() {
        check("（は^い。そうです。）次に進みます。", "次に進みます。");
        check("【は^い。そうです】。次に進みます。", "次に進みます。");
        check("《は^い。そうです》と言う。次に進みます。", "次に進みます。");
    }

    /// Only its first character is known when the place must be decided on: `1` may become `1.`, `10.` or `1986.`.
    #[test]
    fn a_line_with_a_number_goes_on_with_its_paragraph() {
        check("It ends he^re.\n10. is a number. Good.", "Good.");
        check("It ends he^re.\n1986. was a year. Good.", "Good.");
        check("Step^s:\n1. one\n2. two", "2. two");
        check("Step^s:\n\n1. one\n2. two", "1. one\n2. two");
    }

    #[test]
    fn a_long_list_that_the_renderer_counts_stays_whole() {
        let ones = "1. on^e\n".to_string() + &"1. more\n".repeat(11);
        check(&format!("{ones}\nAfter."), "After.");
        let counted: String = (9..=12).map(|n| format!("{n}. it^em\n").replace('^', if n == 9 { "^" } else { "" })).collect();
        check(&counted, "10. item\n11. item\n12. item\n");
    }

    #[test]
    fn html_and_spans_and_tables_are_not_cut_in_two() {
        check("<details>^\nOne. Two.\nThree.\n\nAfter.", "After.");
        check("<!-- a^. B.\n\nC. -->\nAfter.", "After.");
        check("Run `a^. B\nand. C` now. Next.", "Next.");
        check("a^ | b. C\n--- | ---\nd | e. F\n\nAfter.", "After.");
    }

    /// At the start of a block these are marks, which are not shown.
    #[test]
    fn a_sentence_that_begins_like_a_block_stays() {
        for sentence in ["# is a mark.", "#12 is next.", "> 5 is a lot.", "- 3 is less.", "+ is plus.", "* is a star.", "1. is one.", "~5 files.", "[x]: yes."] {
            check(&format!("It is do^ne. {sentence} Next one."), "Next one.");
        }
    }

    #[test]
    fn nothing_shown_moves_everything() {
        assert_eq!(settle("Hello. World.", 0), Some(0));
        assert_eq!(settle("", 0), Some(0));
        assert_eq!(settle("", 3), None);
    }

    #[test]
    fn several_cuts_in_one_pass() {
        let t = "One two. Three four. Five six.\n\nSeven.";
        assert_eq!(settle_all(t, &[0, 3, 4, 12, 30, 200]), [Some(0), Some(9), Some(9), Some(21), Some(32), None]);
        for r in 0..=t.len() {
            assert_eq!(settle_all(t, &[r, t.len()]), [settle(t, r), settle(t, t.len())]);
        }
    }
}
