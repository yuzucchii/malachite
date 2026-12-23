//! Here-docs, read the way bash reads them.
//!
//! tree-sitter-bash ends the body of `<<'E'` at any line that *begins* with `E` (`EPS = 1`), and does not know a line that
//! goes on with `&` or `;` after the operator. Then it reads the rest of the body as commands: a Python line `dd = …`
//! became the disk tool. The rule of the shell itself is simple: after the line that holds `<<WORD`, everything up to a line that is exactly `WORD` is text.
//! [`split`] applies it and gives the parser a text of the **same length** in which `<<WORD` is a plain `< ____` and the
//! body is blank, so every position still points at the same place of the original.
//!
//! Where the shell itself would not see an operator (`$((1<<2))`, `a[1<<2]=x`, quotes, comments) there is none here.
//! [`split`] returns `None` when it cannot be sure; the caller then says that the command cannot be fully analyzed.
//!
//! The other thing the grammar misreads is the descriptor 0 (`bash 0<<'E'`, `0</dev/null cmd`): it takes the `0` for a
//! word, and that word for the script or the program. Written as another digit it is a descriptor for the grammar too.

use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Heredoc {
    /// Where its `<<` stands.
    pub at: usize,
    /// A quoted delimiter: the body is taken as it stands, nothing in it is expanded.
    pub quoted: bool,
    pub body: Range<usize>,
}

/// Does `src` hold anything that the grammar would misread and [`split`] corrects?
pub(crate) fn needs_split(src: &str) -> bool {
    src.contains("<<") || src.contains("((") || has_odd_descriptor(src.as_bytes())
}

/// A descriptor that the grammar takes for a word: one that begins with `0`, or with a continued line behind it.
fn is_odd_descriptor(word: &[u8]) -> bool {
    !word.is_empty() && (word[0] == b'0' || word.ends_with(b"\\\n")) && digits(word).is_some_and(|d| d > 0)
}

/// How many digits a word of digits (and continued lines) has.
fn digits(word: &[u8]) -> Option<usize> {
    let (mut i, mut n) = (0, 0);
    while i < word.len() {
        match word[i] {
            b'0'..=b'9' => (i, n) = (i + 1, n + 1),
            b'\\' if word.get(i + 1) == Some(&b'\n') => i += 2,
            _ => return None,
        }
    }
    Some(n)
}

pub(crate) fn has_odd_descriptor(b: &[u8]) -> bool {
    (1..b.len()).filter(|&i| matches!(b[i], b'<' | b'>')).any(|end| {
        let mut start = end;
        while start > 0 && (b[start - 1].is_ascii_digit() || b[..start].ends_with(b"\\\n")) {
            start -= if b[start - 1].is_ascii_digit() { 1 } else { 2 };
        }
        let before = start.checked_sub(1).map(|i| b[i]);
        is_odd_descriptor(&b[start..end]) && before.is_none_or(|c| c.is_ascii_whitespace() || b";&|()<>`".contains(&c))
    })
}

/// `src` without its here-docs (same length), the here-docs, and where `((` begins two subshells (the grammar takes
/// every `((` for arithmetic). A descriptor 0 is another digit in the text, so read it from `src`.
pub(crate) fn split(src: &str) -> Option<(String, Vec<Heredoc>, Vec<usize>)> {
    let mut l = Lexer { b: src.as_bytes(), ..Lexer::default() };
    l.commands(false)?;
    let mut text = src.as_bytes().to_vec();
    for r in l.blank {
        text[r.start..r.end].iter_mut().filter(|c| **c != b'\n').for_each(|c| *c = b' ');
    }
    for r in l.words {
        text[r.start + 1] = b' ';
        text[r.start + 2..r.end].fill(b'_');
    }
    for at in l.zeros {
        text[at] = b'3';
    }
    Some((String::from_utf8(text).ok()?, l.docs, l.doubled))
}

/// What an unquoted body (or another text read like one) expands: whether anything at all, and the scripts of its
/// `$(…)` and backticks. `None` when it cannot be read.
pub(crate) fn expansions(body: &str) -> Option<(bool, Vec<String>)> {
    let mut l = Lexer { b: body.as_bytes(), ..Lexer::default() };
    l.quoted_text(None)?;
    let scripts = l.scripts.into_iter().map(|(r, backticks)| {
        let s = &body[r];
        if backticks { s.replace("\\`", "`").replace("\\$", "$").replace("\\\\", "\\") } else { s.to_string() }
    });
    Some((l.expands, scripts.collect()))
}

/// A here-doc whose body has not begun yet.
struct Pending {
    at: usize,
    delimiter: Vec<u8>,
    quoted: bool,
    /// `<<-`: tabs before the delimiter do not count.
    tabs: bool,
}

#[derive(Default)]
struct Lexer<'s> {
    b: &'s [u8],
    i: usize,
    docs: Vec<Heredoc>,
    /// `<<WORD` operators with their word.
    words: Vec<Range<usize>>,
    /// Bodies with their closing line.
    blank: Vec<Range<usize>>,
    /// The second parenthesis of each `((` that is no arithmetic.
    doubled: Vec<usize>,
    /// Descriptors that begin with `0`.
    zeros: Vec<usize>,
    /// Outermost command substitutions, and whether each is written with backticks.
    scripts: Vec<(Range<usize>, bool)>,
    /// How many command substitutions we are in, and how many there were.
    nested: usize,
    substitutions: usize,
    /// A variable or substitution was seen.
    expands: bool,
}

#[derive(PartialEq)]
enum Open {
    Paren,
    /// `case … esac`: a `)` in it ends a pattern.
    Case,
}

impl Lexer<'_> {
    fn at(&self, i: usize) -> Option<u8> {
        self.b.get(i).copied()
    }

    fn starts(&self, s: &[u8]) -> bool {
        self.b[self.i.min(self.b.len())..].starts_with(s)
    }

    /// Shell text up to its end, or up to the `)` that closes a substitution.
    fn commands(&mut self, substitution: bool) -> Option<()> {
        let mut pending: Vec<Pending> = Vec::new();
        let mut open: Vec<Open> = Vec::new();
        let mut word = self.i; // where the current word begins
        let mut command = true; // a command may begin here
        loop {
            let Some(c) = self.at(self.i) else {
                if substitution {
                    return None;
                }
                return self.bodies(&mut pending, false);
            };
            if matches!(c, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')') && word < self.i {
                match &self.b[word..self.i] {
                    b"case" if command => open.push(Open::Case),
                    b"esac" if command && open.last() == Some(&Open::Case) => {
                        open.pop();
                    }
                    _ => {}
                }
                command = command && matches!(&self.b[word..self.i], b"then" | b"do" | b"else" | b"elif" | b"if" | b"while" | b"until" | b"!" | b"{" | b"time");
            }
            let start = self.i;
            if matches!(c, b'<' | b'>') && self.at(start + 1) != Some(b'(') && is_odd_descriptor(&self.b[word..start]) {
                if self.b[word..start].contains(&b'\\') {
                    return None;
                }
                self.zeros.push(word);
            }
            match c {
                b'\\' => {
                    self.i += 2;
                    if self.at(start + 1) == Some(b'\n') && word == start {
                        word = self.i; // a continued line: still before the word
                    }
                    continue;
                }
                b'\'' => {
                    self.i += 1;
                    self.until(b'\'')?;
                    continue;
                }
                b'#' if word == self.i => {
                    while self.at(self.i).is_some_and(|c| c != b'\n') {
                        self.i += 1;
                    }
                    word = self.i;
                    continue;
                }
                b'"' | b'$' | b'`' => {
                    let before = self.substitutions;
                    match c {
                        b'"' => {
                            self.i += 1;
                            self.quoted_text(Some(b'"'))?;
                        }
                        b'`' => self.backticks()?,
                        _ => self.dollar(false)?,
                    }
                    // Whose body begins at a line end inside a substitution is a question bash versions answer differently.
                    if !pending.is_empty() && self.substitutions > before && self.b[start..self.i].contains(&b'\n') {
                        return None;
                    }
                    continue;
                }
                // `name[…]=`: arithmetic, no operators.
                b'[' if std::str::from_utf8(&self.b[word..self.i]).is_ok_and(crate::vars::is_name) => {
                    let before = self.mark();
                    self.i += 1;
                    if self.balanced(b'[', b']').is_none() || self.b[start..self.i].contains(&b'\n') {
                        self.back_to(before);
                        self.i += 1; // an ordinary character
                    }
                    continue;
                }
                // `<(…)`, `>(…)`, zsh's `=(…)`, an array: read on its own, as `$(…)` is. No body begins in there or after
                // it for a here-doc that was opened on the other side.
                b'<' | b'>' | b'(' if self.at(start + 1) == Some(b'(') && c != b'(' || c == b'(' && word < start => {
                    self.i += if c == b'(' { 1 } else { 2 };
                    self.commands(true)?;
                    if !pending.is_empty() && self.b[start..self.i].contains(&b'\n') {
                        return None;
                    }
                    command = c == b'('; // `f() case …`
                }
                b'(' => {
                    self.i += 1;
                    if self.at(self.i) == Some(b'(') {
                        if self.arithmetic(self.i + 1) {
                            word = self.i;
                            command = false;
                            continue;
                        }
                        self.doubled.push(self.i);
                    }
                    open.push(Open::Paren);
                    command = true;
                }
                b')' => {
                    self.i += 1;
                    match open.last() {
                        Some(Open::Paren) => {
                            open.pop();
                        }
                        Some(Open::Case) => {}
                        None if substitution => return if pending.is_empty() { Some(()) } else { None },
                        None => {}
                    }
                    command = true;
                }
                b'<' if self.starts(b"<<<") => self.i += 3,
                b'<' if self.starts(b"<<") => {
                    self.i += 2;
                    let tabs = self.at(self.i) == Some(b'-');
                    self.i += tabs as usize;
                    while matches!(self.at(self.i), Some(b' ' | b'\t')) {
                        self.i += 1;
                    }
                    let (delimiter, quoted) = self.delimiter()?;
                    self.words.push(start..self.i);
                    pending.push(Pending { at: start, delimiter, quoted, tabs });
                }
                b'\n' => {
                    self.i += 1;
                    self.bodies(&mut pending, substitution)?;
                    command = true;
                }
                b';' | b'&' | b'|' => {
                    self.i += 1;
                    command = true;
                }
                b' ' | b'\t' | b'<' | b'>' => self.i += 1,
                _ => {
                    self.i += 1;
                    continue;
                }
            }
            word = self.i;
        }
    }

    /// The bodies that begin at the current line.
    fn bodies(&mut self, pending: &mut Vec<Pending>, substitution: bool) -> Option<()> {
        for p in pending.drain(..) {
            let start = self.i.min(self.b.len());
            self.i = start;
            let mut joined = false;
            let end = loop {
                if self.i >= self.b.len() {
                    if substitution {
                        return None;
                    }
                    break self.b.len(); // bash takes all of the rest, with a warning
                }
                let line = self.i;
                let len = self.b[line..].iter().position(|c| *c == b'\n').unwrap_or(self.b.len() - line);
                let text = &self.b[line..line + len];
                let bare = if p.tabs { &text[text.iter().take_while(|c| **c == b'\t').count()..] } else { text };
                self.i = (line + len + 1).min(self.b.len());
                if !joined && bare == p.delimiter {
                    break line;
                }
                joined = !p.quoted && text.iter().rev().take_while(|c| **c == b'\\').count() % 2 == 1;
            };
            self.blank.push(start..self.i);
            self.docs.push(Heredoc { at: p.at, quoted: p.quoted, body: start..end });
        }
        Some(())
    }

    /// The word after `<<` without its quotes, and whether it had any.
    fn delimiter(&mut self) -> Option<(Vec<u8>, bool)> {
        let (mut out, mut quoted) = (Vec::new(), false);
        while let Some(c) = self.at(self.i) {
            match c {
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => break,
                b'$' | b'`' => return None,
                b'\\' => {
                    quoted = true;
                    out.push(self.at(self.i + 1).filter(|c| *c != b'\n')?);
                    self.i += 2;
                }
                b'\'' | b'"' => {
                    quoted = true;
                    let start = self.i + 1;
                    self.i = start;
                    self.until(c)?;
                    let inner = &self.b[start..self.i - 1];
                    if inner.contains(&b'\n') || (c == b'"' && inner.iter().any(|c| matches!(c, b'\\' | b'$' | b'`'))) {
                        return None;
                    }
                    out.extend_from_slice(inner);
                }
                _ => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
        (quoted || !out.is_empty()).then_some((out, quoted))
    }

    /// Past the next `end`.
    fn until(&mut self, end: u8) -> Option<()> {
        self.i += self.b.get(self.i..)?.iter().position(|c| *c == end)? + 1;
        Some(())
    }

    /// Text between double quotes, or (with no `end`) all of it as in the body of a here-doc.
    fn quoted_text(&mut self, end: Option<u8>) -> Option<()> {
        loop {
            match self.at(self.i) {
                None => return if end.is_none() { Some(()) } else { None },
                c if c == end => {
                    self.i += 1;
                    return Some(());
                }
                Some(b'\\') => self.i += 2,
                Some(b'`') => self.backticks()?,
                Some(b'$') => self.dollar(true)?,
                Some(_) => self.i += 1,
            }
        }
    }

    /// `$…`, at the `$`.
    fn dollar(&mut self, quoted: bool) -> Option<()> {
        let Some(c) = self.at(self.i + 1) else {
            self.i += 1;
            return Some(());
        };
        match c {
            b'(' => {
                self.expands = true;
                if self.at(self.i + 2) == Some(b'(') {
                    if self.arithmetic(self.i + 3) {
                        return Some(());
                    }
                    self.doubled.push(self.i + 2);
                }
                self.i += 2;
                let start = self.i;
                self.nested += 1;
                let read = self.commands(true);
                self.nested -= 1;
                read?;
                self.script(start..self.i - 1, false);
            }
            b'{' => {
                self.expands = true;
                self.i += 2;
                loop {
                    match self.at(self.i)? {
                        b'}' => break,
                        b'\\' => self.i += 2,
                        b'\'' if !quoted => {
                            self.i += 1;
                            self.until(b'\'')?;
                        }
                        b'"' => {
                            self.i += 1;
                            self.quoted_text(Some(b'"'))?;
                        }
                        b'`' => self.backticks()?,
                        b'$' => self.dollar(quoted)?,
                        _ => self.i += 1,
                    }
                }
                self.i += 1;
            }
            b'[' => {
                self.expands = true;
                self.i += 2;
                self.balanced(b'[', b']')?;
            }
            b'\'' if !quoted => {
                self.i += 2;
                loop {
                    match self.at(self.i)? {
                        b'\'' => break,
                        b'\\' => self.i += 2,
                        _ => self.i += 1,
                    }
                }
                self.i += 1;
            }
            b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' | b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => {
                self.expands = true;
                self.i += 2;
            }
            _ => self.i += 1,
        }
        Some(())
    }

    fn script(&mut self, r: Range<usize>, backticks: bool) {
        self.substitutions += 1;
        if self.nested == 0 {
            self.scripts.push((r, backticks));
        }
    }

    fn backticks(&mut self) -> Option<()> {
        self.expands = true;
        self.i += 1;
        let start = self.i;
        loop {
            match self.at(self.i)? {
                b'`' => break,
                b'\\' => self.i += 2,
                _ => self.i += 1,
            }
        }
        // They would have to be read with one level of `\` removed.
        let script = &self.b[start..self.i];
        if script.windows(2).any(|w| w == b"<<") || has_odd_descriptor(script) {
            return None;
        }
        self.script(start..self.i, true);
        self.i += 1;
        Some(())
    }

    /// Past the `close` that belongs to an `open` already read.
    fn balanced(&mut self, open: u8, close: u8) -> Option<()> {
        let mut depth = 1;
        while depth > 0 {
            match self.at(self.i)? {
                b'\\' => self.i += 2,
                b'\'' => {
                    self.i += 1;
                    self.until(b'\'')?;
                }
                b'"' => {
                    self.i += 1;
                    self.quoted_text(Some(b'"'))?;
                }
                b'`' => self.backticks()?,
                b'$' => self.dollar(false)?,
                c => {
                    self.i += 1;
                    depth += (c == open) as i32 - (c == close) as i32;
                }
            }
        }
        Some(())
    }

    fn mark(&self) -> [usize; 7] {
        [self.i, self.docs.len(), self.words.len(), self.blank.len(), self.scripts.len(), self.doubled.len(), self.zeros.len()]
    }

    fn back_to(&mut self, [i, docs, words, blank, scripts, doubled, zeros]: [usize; 7]) {
        self.i = i;
        self.docs.truncate(docs);
        self.words.truncate(words);
        self.blank.truncate(blank);
        self.scripts.truncate(scripts);
        self.doubled.truncate(doubled);
        self.zeros.truncate(zeros);
    }

    /// Reads `((…))` from behind its second parenthesis. `false` (and nothing read) when the two do not close together:
    /// then it is a subshell in a subshell.
    fn arithmetic(&mut self, from: usize) -> bool {
        let before = self.mark();
        self.i = from;
        if self.balanced(b'(', b')').is_some() && self.at(self.i) == Some(b')') {
            self.i += 1;
            return true;
        }
        self.back_to(before);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text without its here-docs (blank lines and trailing spaces dropped) and the bodies.
    fn read(src: &str) -> Option<(String, Vec<&str>)> {
        let (text, docs, _) = split(src)?;
        assert_eq!(text.len(), src.len());
        let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
        Some((lines.join("\n"), docs.into_iter().map(|d| &src[d.body]).collect()))
    }

    #[test]
    fn bodies_end_where_the_shell_ends_them() {
        for (src, text, bodies) in [
            ("a <<E\nx\nE\nb", "a < _\nb", vec!["x\n"]),
            ("a <<'E' &\ndd=1\nE\nwait", "a < ___ &\nwait", vec!["dd=1\n"]),
            ("a <<-E | b 2>&1\n\tx\n\tE\nc", "a < __ | b 2>&1\nc", vec!["\tx\n"]),
            ("a << \"E F\" && b\nE\n E F\nE F\nc", "a < ______ && b\nc", vec!["E\n E F\n"]),
            ("a <<X; b <<'Y'\n1\nX\n2\nY\nc", "a < _; b < ___\nc", vec!["1\n", "2\n"]),
            // a line that goes on is not the end, unless nothing in the body is special
            ("a <<E\nx\\\nE\nrm y\nE\nc", "a < _\nc", vec!["x\\\nE\nrm y\n"]),
            ("a <<'E'\nx\\\nE\nc", "a < ___\nc", vec!["x\\\n"]),
            // to the end of the text
            ("a <<E\nx", "a < _", vec!["x"]),
            ("a <<E", "a < _", vec![""]),
            ("a <<'E'\n# it's \"\nE\nb 'c'", "a < ___\nb 'c'", vec!["# it's \"\n"]),
            ("a \"$(b <<E\n)\nE\n)\"", "a \"$(b < _\n)\"", vec![")\n"]),
            ("a \"$(case x in y) b;; esac; c <<E\n1\nE\n)\"", "a \"$(case x in y) b;; esac; c < _\n)\"", vec!["1\n"]),
            ("a <<E \\\n b\nx\nE\nc", "a < _ \\\n b\nc", vec!["x\n"]),
            ("a <<E \"1\n2\"\nx\nE\nc", "a < _ \"1\n2\"\nc", vec!["x\n"]),
            // a substitution, an array and a function are read on their own
            ("a <(b <<E\nx\nE\n) <<F\ny\nF\nc", "a <(b < _\n) < _\nc", vec!["x\n", "y\n"]),
            ("a <<E <(b) >(c)\nx\nE\nd", "a < _ <(b) >(c)\nd", vec!["x\n"]),
            ("a=(1 2); f() { b; }; c <<E\nx\nE\nd", "a=(1 2); f() { b; }; c < _\nd", vec!["x\n"]),
            ("( a <<E )\nx\nE\nb", "( a < _ )\nb", vec!["x\n"]),
        ] {
            assert_eq!(read(src), Some((text.to_string(), bodies)), "{src:?}");
        }
    }

    #[test]
    fn what_is_no_operator_hides_nothing() {
        for src in [
            "echo $((1<<2))\nrm x\n2",
            "((a=1<<2))\nrm x\n2",
            "echo $[1<<2]\nrm x\n2",
            "a[1<<2]=3\nrm x\n2",
            "echo \"<<E\"\nrm x\nE",
            "echo '<<E'\nrm x\nE",
            "echo $'\\'<<E'\nrm x\nE",
            "echo \\<\\<E\nrm x\nE",
            "# <<E\nrm x\nE",
            "a;# <<E\nrm x\nE",
            "a \\\n# <<E\nrm x\nE",
            "a <<<E\nrm x\nE",
            "echo ${a:-<<E}\nrm x\nE",
            "echo a[ b\nrm x\n]",
        ] {
            let (text, bodies) = read(src).unwrap_or_else(|| panic!("{src:?}"));
            assert!(bodies.is_empty() && text.contains("rm x"), "{src:?}: {text:?} {bodies:?}");
        }
        // `a#` is a word, no comment: the operator counts.
        assert_eq!(read("a# <<E\nrm x\nE").unwrap().1, ["rm x\n"]);
        assert_eq!(split("((a) & b); $((c); d); echo $((1+(2))) ((3))").unwrap().2, [1, 13]);
        // two subshells, no arithmetic
        assert_eq!(read("((a <<E); b)\nx\nE").unwrap().1, ["x\n"]);
    }

    #[test]
    fn unsure_is_said() {
        for src in [
            // both shells end this here-doc at the `)` and run what follows
            "a <(b <<'E')\nx\nE", "a >(b <<'E')\nx\nE", "a < <(b <<'E')\nx\nE", "a <((b <<'E'))\nx\nE", "x=<(b <<'E')\nx\nE", "a =(b <<'E')\nx\nE", "a=(b <<'E')\nx\nE",
            "a <(b <<'A') <(c <<'B')\nx\nA\ny\nB", "while a; do b; done < <(c <<'E')\nx\nE", "a <<'E' <(b\nx\nE\n)", "a \"$(b <(c <<'E'))\"\nx\nE",
            "0\\\n<a b", "`0<a b`",
        ] {
            assert_eq!(split(src), None, "{src:?}");
        }
        for src in ["a <<$E\nx\n$E", "a `b <<E\nx\nE\n`", "a \"$(b <<E\nx\n)\"", "a <<\n", "a <<E $(b\n)\nx\nE", "a 'b <<E"] {
            assert_eq!(split(src), None, "{src:?}");
        }
    }

    #[test]
    fn descriptor_zero_is_one() {
        for (src, text) in [
            ("a 0<b", "a 3<b"),
            ("0<b a 0 1<c", "3<b a 0 1<c"),
            ("a 0<<'E'\nx\nE", "a 3< ___"),
            ("a;00>b c", "a;30>b c"),
            ("a \"$(0<b c)\" <(0<b c)", "a \"$(3<b c)\" <(3<b c)"),
            // these are words
            ("a x0<b \"0\"<c '0<d' 10<e $0<f 0 <g", "a x0<b \"0\"<c '0<d' 10<e $0<f 0 <g"),
        ] {
            assert!(text == src || needs_split(src), "{src:?}");
            assert_eq!(read(src).unwrap().0, text, "{src:?}");
        }
        assert!(!needs_split("a 10<b 2>c x0<d"));
    }

    #[test]
    fn what_a_body_expands() {
        let of = |b: &str| expansions(b).unwrap();
        assert_eq!(of("it's \"so\" \\$(a) \\`b\\` 5$ $"), (false, vec![]));
        assert_eq!(of("$x"), (true, vec![]));
        assert_eq!(of("a $(b \"$(c)\") `d \\`e\\`` ${f:-$(g)} $((1+$(h)))"), (true, ["b \"$(c)\"", "d `e`", "g", "h"].map(String::from).to_vec()));
        assert_eq!(expansions("$(a"), None);
    }
}
