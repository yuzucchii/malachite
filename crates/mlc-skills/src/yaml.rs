//! The strict YAML subset of a `SKILL.md` frontmatter (docs/specs/skills.md section 2). No YAML dependency: the
//! format is small and a full YAML parser would accept anchors, tags, merge keys and multi-document streams that a
//! skill must never use.
//!
//! Supported: `key: value` lines; plain, `'single'` and `"double"` quoted scalars; `|` and `>` block scalars; `[a, b]`
//! flow lists of scalars on one line; `- item` block lists whose items are scalars or flat `key: value` mappings
//! (the `commands` list). A plain scalar may continue on more indented lines (folded with spaces). Anything else that
//! can change the meaning of a document (anchors `&x`, aliases `*x`, tags `!x`, directives `%`, flow mappings `{}`,
//! merge keys `<<`, tabs in indentation, duplicate keys, an unterminated quote) is an error with its line number.
//!
//! Unknown top-level keys whose value is a nested block are tolerated (read as one folded string) because other
//! tools put `metadata:` blocks in the same file; they are ignored by the format.

use crate::error::SkillError;

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// 1-based line of the file where the value starts.
    pub line: usize,
    pub val: Val,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Str(String),
    List(Vec<Node>),
    Map(Vec<(String, Node)>),
}

const MAX_NEST: usize = 4;

struct Line {
    no: usize,
    indent: usize,
    /// Text after the indentation, trailing whitespace removed.
    text: String,
}

impl Line {
    fn blank(&self) -> bool { self.text.is_empty() }
    fn comment(&self) -> bool { self.text.starts_with('#') }
}

/// Parse frontmatter lines (without the `---` fences). `first_no` is the file line number of `lines[0]`.
pub fn parse(lines: &[&str], first_no: usize) -> Result<Vec<(String, Node)>, SkillError> {
    let mut ls = Vec::with_capacity(lines.len());
    for (i, raw) in lines.iter().enumerate() {
        let no = first_no + i;
        let raw = raw.trim_end_matches(['\r', ' ', '\t']);
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        if raw[indent..].starts_with('\t') || (indent > 0 && raw[..indent].contains('\t')) {
            return Err(SkillError::fm(no, "tabs cannot be used for indentation"));
        }
        if raw.contains('\0') {
            return Err(SkillError::fm(no, "NUL character"));
        }
        ls.push(Line { no, indent, text: raw[indent..].to_string() });
    }
    let mut p = P { ls, i: 0 };
    let top = p.skip_insignificant();
    match top {
        None => Ok(Vec::new()),
        Some(ix) => {
            let ind = p.ls[ix].indent;
            if ind != 0 {
                return Err(SkillError::fm(p.ls[ix].no, "the first key must start at column 1"));
            }
            let map = p.map(0, 0)?;
            if let Some(ix) = p.skip_insignificant() {
                return Err(SkillError::fm(p.ls[ix].no, "unexpected indentation"));
            }
            Ok(map)
        }
    }
}

struct P {
    ls: Vec<Line>,
    i: usize,
}

fn is_key(s: &str) -> bool {
    let mut it = s.chars();
    matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == '_') && it.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `key: rest` -> (key, rest) when the line is a plain mapping entry.
fn split_entry(text: &str) -> Option<(&str, &str)> {
    let idx = text.find(':')?;
    let key = &text[..idx];
    let rest = &text[idx + 1..];
    if is_key(key) && (rest.is_empty() || rest.starts_with(' ')) {
        Some((key, rest.trim_start()))
    } else {
        None
    }
}

impl P {
    /// Index of the next line that is not blank or a comment, without consuming. Moves `self.i` over the skipped ones.
    fn skip_insignificant(&mut self) -> Option<usize> {
        while self.i < self.ls.len() {
            let l = &self.ls[self.i];
            if l.blank() || l.comment() {
                self.i += 1;
            } else {
                return Some(self.i);
            }
        }
        None
    }

    fn map(&mut self, indent: usize, depth: usize) -> Result<Vec<(String, Node)>, SkillError> {
        if depth > MAX_NEST {
            return Err(SkillError::fm(self.ls.get(self.i).map(|l| l.no).unwrap_or(0), "nested too deeply"));
        }
        let mut out: Vec<(String, Node)> = Vec::new();
        loop {
            let Some(ix) = self.skip_insignificant() else { break };
            let (no, ind) = (self.ls[ix].no, self.ls[ix].indent);
            if ind < indent {
                break;
            }
            if ind > indent {
                return Err(SkillError::fm(no, "unexpected indentation"));
            }
            let text = self.ls[ix].text.clone();
            if text == "---" || text == "..." {
                return Err(SkillError::fm(no, "multi-document YAML is not supported"));
            }
            if text.starts_with("- ") || text == "-" {
                // a list item where a key was expected (the list belongs to the key above at the same indent: handled there)
                return Err(SkillError::fm(no, "unexpected list item"));
            }
            let Some((key, rest)) = split_entry(&text) else {
                return Err(SkillError::fm(no, "expected `key: value`"));
            };
            if key.starts_with('<') || key == "<<" {
                return Err(SkillError::fm(no, "merge keys are not supported"));
            }
            if out.iter().any(|(k, _)| k == key) {
                return Err(SkillError::fm(no, format!("duplicate key `{key}`")));
            }
            let rest = rest.to_string();
            self.i = ix + 1;
            let val = self.value(&rest, indent, no, depth)?;
            out.push((key.to_string(), Node { line: no, val }));
        }
        Ok(out)
    }

    /// The value after `key:` (rest of the line is `rest`); `ind` is the indent of the key's line.
    fn value(&mut self, rest: &str, ind: usize, no: usize, depth: usize) -> Result<Val, SkillError> {
        let rest = rest.trim();
        if rest.is_empty() || rest.starts_with('#') {
            let Some(ix) = self.skip_insignificant() else { return Ok(Val::Str(String::new())) };
            let (nind, ntext) = (self.ls[ix].indent, self.ls[ix].text.clone());
            let is_item = ntext.starts_with("- ") || ntext == "-";
            if is_item && nind >= ind {
                return self.list(nind, depth + 1);
            }
            if nind > ind {
                return Ok(Val::Str(self.fold_more_indented(ind, String::new())));
            }
            return Ok(Val::Str(String::new()));
        }
        let first = rest.chars().next().unwrap_or(' ');
        if first == '|' || first == '>' {
            return self.block_scalar(rest, ind, no).map(Val::Str);
        }
        match first {
            '&' => return Err(SkillError::fm(no, "YAML anchors are not supported")),
            '*' => return Err(SkillError::fm(no, "YAML aliases are not supported")),
            '!' => return Err(SkillError::fm(no, "YAML tags are not supported")),
            '%' | '@' | '`' => return Err(SkillError::fm(no, format!("`{first}` cannot start a value"))),
            '{' => return Err(SkillError::fm(no, "flow mappings `{}` are not supported")),
            '[' => return flow_list(rest, no).map(|items| Val::List(items.into_iter().map(|s| Node { line: no, val: Val::Str(s) }).collect())),
            '"' | '\'' => return quoted(rest, no).map(Val::Str),
            _ => {}
        }
        let first_line = strip_comment(rest);
        Ok(Val::Str(self.fold_more_indented(ind, first_line)))
    }

    /// Continuation lines of a plain scalar: consecutive, more indented, non-blank, non-comment lines.
    fn fold_more_indented(&mut self, ind: usize, mut acc: String) -> String {
        while self.i < self.ls.len() {
            let l = &self.ls[self.i];
            if l.blank() {
                // a blank line ends a plain scalar unless more indented text follows (then it is a paragraph break; we join with a space)
                let mut j = self.i;
                while j < self.ls.len() && self.ls[j].blank() {
                    j += 1;
                }
                if j < self.ls.len() && self.ls[j].indent > ind && !self.ls[j].comment() {
                    self.i = j;
                    continue;
                }
                break;
            }
            if l.comment() && l.indent <= ind {
                break;
            }
            if l.comment() {
                self.i += 1;
                continue;
            }
            if l.indent <= ind {
                break;
            }
            let t = strip_comment(&l.text);
            if !acc.is_empty() && !t.is_empty() {
                acc.push(' ');
            }
            acc.push_str(&t);
            self.i += 1;
        }
        acc
    }

    fn block_scalar(&mut self, header: &str, ind: usize, no: usize) -> Result<String, SkillError> {
        let folded = header.starts_with('>');
        let flags = &header[1..];
        let flags = match flags.split_once('#') {
            Some((f, c)) if f.ends_with(' ') || f.is_empty() => {
                let _ = c;
                f.trim()
            }
            _ => flags.trim(),
        };
        let (mut strip, mut keep) = (false, false);
        for c in flags.chars() {
            match c {
                '-' => strip = true,
                '+' => keep = true,
                _ => return Err(SkillError::fm(no, "unsupported block scalar header")),
            }
        }
        // collect lines that are blank or more indented than the key
        let mut raw: Vec<&Line> = Vec::new();
        let mut j = self.i;
        while j < self.ls.len() && (self.ls[j].blank() || self.ls[j].indent > ind) {
            raw.push(&self.ls[j]);
            j += 1;
        }
        let block_indent = raw.iter().filter(|l| !l.blank()).map(|l| l.indent).min().unwrap_or(ind + 1);
        let mut rows: Vec<String> = raw
            .iter()
            .map(|l| if l.blank() { String::new() } else { format!("{}{}", " ".repeat(l.indent - block_indent), l.text) })
            .collect();
        self.i = j;
        while rows.last().is_some_and(|r| r.is_empty()) && !keep {
            rows.pop();
        }
        let mut s = if folded {
            let mut out = String::new();
            let mut prev_blank = true;
            for r in &rows {
                if r.is_empty() {
                    out.push('\n');
                    prev_blank = true;
                } else {
                    if !prev_blank {
                        out.push(' ');
                    }
                    out.push_str(r);
                    prev_blank = false;
                }
            }
            out
        } else {
            rows.join("\n")
        };
        if !strip && !s.is_empty() {
            s.push('\n');
        }
        Ok(s)
    }

    /// Block list at `indent`; the cursor is on its first item.
    fn list(&mut self, indent: usize, depth: usize) -> Result<Val, SkillError> {
        if depth > MAX_NEST {
            return Err(SkillError::fm(self.ls.get(self.i).map(|l| l.no).unwrap_or(0), "nested too deeply"));
        }
        let mut items = Vec::new();
        loop {
            let Some(ix) = self.skip_insignificant() else { break };
            let (no, ind, text) = (self.ls[ix].no, self.ls[ix].indent, self.ls[ix].text.clone());
            if ind < indent {
                break;
            }
            if ind > indent {
                return Err(SkillError::fm(no, "unexpected indentation"));
            }
            if !(text.starts_with("- ") || text == "-") {
                break; // the next key of the enclosing map (the list sat at the same indent as its key)
            }
            if text == "---" {
                break;
            }
            let after = text[1..].trim_start();
            if after.is_empty() {
                return Err(SkillError::fm(no, "an empty or nested list item is not supported"));
            }
            let content_indent = ind + (text.len() - after.len());
            match after.chars().next().unwrap_or(' ') {
                '&' | '*' | '!' | '{' | '%' | '@' | '`' => return Err(SkillError::fm(no, "unsupported list item")),
                '[' => return Err(SkillError::fm(no, "nested lists are not supported")),
                '"' | '\'' => {
                    self.i = ix + 1;
                    items.push(Node { line: no, val: Val::Str(quoted(after, no)?) });
                }
                _ => {
                    if let Some((key, _)) = split_entry(after) {
                        let _ = key;
                        // rewrite this line as the first line of a mapping indented at `content_indent`
                        self.ls[ix].indent = content_indent;
                        self.ls[ix].text = after.to_string();
                        self.i = ix;
                        let m = self.map(content_indent, depth)?;
                        items.push(Node { line: no, val: Val::Map(m) });
                    } else {
                        self.i = ix + 1;
                        items.push(Node { line: no, val: Val::Str(strip_comment(after)) });
                    }
                }
            }
        }
        Ok(Val::List(items))
    }
}

/// Remove ` # comment` from a plain scalar.
fn strip_comment(s: &str) -> String {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'#' && (i == 0 || b[i - 1] == b' ') {
            return s[..i].trim_end().to_string();
        }
    }
    s.trim_end().to_string()
}

/// A complete quoted scalar on one line (a trailing comment is allowed).
fn quoted(s: &str, no: usize) -> Result<String, SkillError> {
    let q = s.chars().next().unwrap_or('"');
    let mut out = String::new();
    let mut it = s[1..].char_indices().peekable();
    while let Some((idx, c)) = it.next() {
        if q == '\'' {
            if c == '\'' {
                if matches!(it.peek(), Some((_, '\''))) {
                    it.next();
                    out.push('\'');
                    continue;
                }
                return finish_quoted(&s[1 + idx + 1..], out, no);
            }
            out.push(c);
        } else {
            match c {
                '"' => return finish_quoted(&s[1 + idx + 1..], out, no),
                '\\' => match it.next() {
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, '"')) => out.push('"'),
                    Some((_, '\\')) => out.push('\\'),
                    Some((_, '/')) => out.push('/'),
                    Some((_, ' ')) => out.push(' '),
                    Some((_, o)) => return Err(SkillError::fm(no, format!("unsupported escape `\\{o}`"))),
                    None => return Err(SkillError::fm(no, "unterminated quoted string (multi-line quotes are not supported)")),
                },
                c => out.push(c),
            }
        }
    }
    Err(SkillError::fm(no, "unterminated quoted string (multi-line quotes are not supported)"))
}

fn finish_quoted(tail: &str, out: String, no: usize) -> Result<String, SkillError> {
    let t = tail.trim();
    if t.is_empty() || t.starts_with('#') && tail.starts_with(' ') {
        Ok(out)
    } else {
        Err(SkillError::fm(no, "unexpected text after the closing quote"))
    }
}

/// `[a, "b c", 'd']` on one line.
fn flow_list(s: &str, no: usize) -> Result<Vec<String>, SkillError> {
    let inner_end = {
        // find the closing bracket outside quotes
        let mut q: Option<char> = None;
        let mut end = None;
        let mut prev = ' ';
        for (i, c) in s.char_indices().skip(1) {
            match q {
                Some(qc) => {
                    if c == qc && !(qc == '"' && prev == '\\') {
                        q = None;
                    }
                }
                None => match c {
                    '"' | '\'' => q = Some(c),
                    ']' => {
                        end = Some(i);
                        break;
                    }
                    _ => {}
                },
            }
            prev = c;
        }
        end.ok_or_else(|| SkillError::fm(no, "a flow list must close with `]` on the same line"))?
    };
    let tail = s[inner_end + 1..].trim();
    if !(tail.is_empty() || tail.starts_with('#')) {
        return Err(SkillError::fm(no, "unexpected text after `]`"));
    }
    let inner = &s[1..inner_end];
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut q: Option<char> = None;
    let mut prev = ' ';
    for c in inner.chars() {
        match q {
            Some(qc) => {
                cur.push(c);
                if c == qc && !(qc == '"' && prev == '\\') {
                    q = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    q = Some(c);
                    cur.push(c);
                }
                ',' => items.push(std::mem::take(&mut cur)),
                '[' | '{' => return Err(SkillError::fm(no, "nested lists and mappings are not supported")),
                c => cur.push(c),
            },
        }
        prev = c;
    }
    if !cur.trim().is_empty() || !items.is_empty() {
        items.push(cur);
    }
    let mut out = Vec::new();
    for it in items {
        let t = it.trim();
        if t.is_empty() {
            return Err(SkillError::fm(no, "empty item in a flow list"));
        }
        match t.chars().next().unwrap_or(' ') {
            '"' | '\'' => out.push(quoted(t, no)?),
            '&' | '*' | '!' => return Err(SkillError::fm(no, "anchors, aliases and tags are not supported")),
            _ => out.push(t.to_string()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(src: &str) -> Result<Vec<(String, Node)>, SkillError> {
        let lines: Vec<&str> = src.lines().collect();
        parse(&lines, 2)
    }
    fn s(v: &Val) -> &str {
        match v {
            Val::Str(s) => s,
            other => panic!("not a string: {other:?}"),
        }
    }
    fn get<'a>(m: &'a [(String, Node)], k: &str) -> &'a Val { &m.iter().find(|(n, _)| n == k).unwrap().1.val }

    #[test]
    fn scalars_and_quotes() {
        let m = p("name: pdf-tools\ndescription: \"Say \\\"hi\\\": ok\"  # trailing\nother: 'it''s'\nplain: a: b # comment\nempty:\n").unwrap();
        assert_eq!(s(get(&m, "name")), "pdf-tools");
        assert_eq!(s(get(&m, "description")), "Say \"hi\": ok");
        assert_eq!(s(get(&m, "other")), "it's");
        assert_eq!(s(get(&m, "plain")), "a: b");
        assert_eq!(s(get(&m, "empty")), "");
        assert_eq!(m[0].1.line, 2, "line numbers are file lines");
    }

    #[test]
    fn block_and_folded_scalars() {
        let m = p("a: |\n  one\n  two\n\n  three\nb: >-\n  fold\n  me\n\n  new para\nc: x\n").unwrap();
        assert_eq!(s(get(&m, "a")), "one\ntwo\n\nthree\n");
        assert_eq!(s(get(&m, "b")), "fold me\nnew para");
        assert_eq!(s(get(&m, "c")), "x");
    }

    #[test]
    fn plain_scalar_continues_on_indented_lines() {
        let m = p("description: first part\n  second part\nname: x\n").unwrap();
        assert_eq!(s(get(&m, "description")), "first part second part");
    }

    #[test]
    fn lists() {
        let m = p("flow: [a, \"b, c\", 'd']\nblock:\n  - x\n  - y # c\nsame:\n- p\n- q\nafter: 1\nnone: []\n").unwrap();
        let strs = |v: &Val| match v {
            Val::List(l) => l.iter().map(|n| s(&n.val).to_string()).collect::<Vec<_>>(),
            _ => panic!(),
        };
        assert_eq!(strs(get(&m, "flow")), vec!["a", "b, c", "d"]);
        assert_eq!(strs(get(&m, "block")), vec!["x", "y"]);
        assert_eq!(strs(get(&m, "same")), vec!["p", "q"]);
        assert_eq!(s(get(&m, "after")), "1");
        assert!(strs(get(&m, "none")).is_empty());
    }

    #[test]
    fn list_of_mappings() {
        let m = p("commands:\n  - name: scan\n    description: Scan it\n    run: scripts/scan.sh\n  - name: help\n    prompt: |\n      Do this\n      and that\n    args: <file>\nnext: 1\n").unwrap();
        let Val::List(items) = get(&m, "commands") else { panic!() };
        assert_eq!(items.len(), 2);
        let Val::Map(first) = &items[0].val else { panic!() };
        assert_eq!(s(&first[2].1.val), "scripts/scan.sh");
        let Val::Map(second) = &items[1].val else { panic!() };
        assert_eq!(s(&second[1].1.val), "Do this\nand that\n");
        assert_eq!(s(&second[2].1.val), "<file>");
        assert_eq!(s(get(&m, "next")), "1");
    }

    #[test]
    fn rejected_features_name_the_line() {
        let cases: &[(&str, usize)] = &[
            ("a: &anchor x\n", 2),
            ("a: *alias\n", 2),
            ("a: !!str x\n", 2),
            ("a: {b: 1}\n", 2),
            ("x: 1\n<<: *d\n", 3),
            ("a: 1\na: 2\n", 3),
            ("a: \"open\n", 2),
            ("a: 'open\n", 2),
            ("a: [x, y\n", 2),
            ("a: [x, [y]]\n", 2),
            ("a: 1\n\tb: 2\n", 3),
            ("not a mapping\n", 2),
            ("a:\n  - &x y\n", 3),
            ("a: |9\n  x\n", 2),
            ("a: \"x\" tail\n", 2),
            ("a: \"x\\q\"\n", 2),
            ("  a: 1\n", 2),
            ("a: 1\n...\n", 3),
        ];
        for (src, line) in cases {
            match p(src) {
                Err(SkillError::Frontmatter { line: l, .. }) => assert_eq!(l, *line, "{src:?}"),
                Ok(v) => {
                    // a continuation line of a plain scalar is legal: only the cases above that are not that
                    panic!("accepted {src:?}: {v:?}")
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn nested_unknown_blocks_are_tolerated() {
        let m = p("name: x\nmetadata:\n  author: someone\n  tags:\n    - a\nhooks:\n  Pre:\n    - run: y\nlast: z\n").unwrap();
        assert_eq!(s(get(&m, "last")), "z");
    }

    #[test]
    fn crlf_and_blank_lines() {
        let m = p("name: x\r\n\r\n# comment\r\ndescription: y\r\n").unwrap();
        assert_eq!(s(get(&m, "description")), "y");
    }
}
