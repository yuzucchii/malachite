//! HTML to readable text. **Owner: package S2 (`safe-fetch`).**
//!
//! Drops `script`, `style`, `noscript`, `svg`, `iframe`, comments and hidden elements; keeps headings, paragraphs,
//! lists, links (as `text (url)`), code and tables as plain lines; collapses whitespace; decodes entities.
//! Never panics on malformed input.
//!
//! The input is hostile by default: it comes from any web page, and the output goes to a model. So the converter is
//! a single linear pass with an explicit element stack (no recursion, nothing quadratic), the input, the nesting
//! depth and the output are capped, and everything that is not visible text (scripts, styles, hidden elements,
//! zero-width and bidi control characters) is dropped rather than passed on.

/// Input beyond this is ignored (the fetcher already caps the body; this protects direct callers).
const MAX_INPUT: usize = 4 * 1024 * 1024;
/// Output stops growing here.
const MAX_OUTPUT: usize = 1024 * 1024;
/// Open elements; a document nested deeper than this is cut off there.
const MAX_DEPTH: usize = 512;
/// How far down the stack an end tag looks for its element (keeps hostile end-tag floods linear).
const CLOSE_WINDOW: usize = 64;
/// How far down the stack an implied end (`<li>` closing the previous `<li>`) looks.
const IMPLIED_WINDOW: usize = 16;
const MAX_ATTRS: usize = 64;
const MAX_URL: usize = 2000;
const MAX_TITLE_CHARS: usize = 300;

/// A converted page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub title: Option<String>,
    pub text: String,
}

/// The page's title, if it has one.
pub fn title(html: &str) -> Option<String> {
    let mut c = Conv::new(html, true);
    c.run();
    c.title
}

/// Readable text of `html`.
pub fn to_text(html: &str) -> String { extract(html).text }

/// Title and readable text in one pass.
pub fn extract(html: &str) -> Page {
    let mut c = Conv::new(html, false);
    c.run();
    let title = c.title.take();
    Page { title, text: c.out.finish() }
}

// ---------------------------------------------------------------------------------------------------------------
// Output buffer: whitespace collapsing, pending line breaks and list/heading prefixes.

struct Out {
    s: String,
    /// Line breaks wanted before the next content: 1 = new line, 2 = blank line.
    breaks: u8,
    /// A run of whitespace was seen since the last content character.
    space: bool,
    /// Written only if content follows, so empty headings and list items leave nothing behind.
    prefix: Option<String>,
    /// Non-whitespace characters written so far.
    content: usize,
    full: bool,
}

impl Out {
    fn new() -> Self { Self { s: String::new(), breaks: 0, space: false, prefix: None, content: 0, full: false } }

    fn at_line_start(&self) -> bool { self.s.is_empty() || self.s.ends_with('\n') }
    fn block(&mut self) { self.breaks = self.breaks.max(2); }
    fn line(&mut self) { self.breaks = self.breaks.max(1); }

    fn flush(&mut self) {
        if self.breaks > 0 {
            if !self.s.is_empty() {
                let have = self.s.bytes().rev().take(2).take_while(|b| *b == b'\n').count();
                for _ in have..usize::from(self.breaks) {
                    self.s.push('\n');
                }
            }
            self.breaks = 0;
            self.space = false;
        }
        if let Some(p) = self.prefix.take() {
            self.s.push_str(&p);
        }
    }

    fn push_char(&mut self, c: char, pre: bool) {
        if self.full {
            return;
        }
        if pre {
            match c {
                '\n' => {
                    self.flush();
                    self.s.push('\n');
                    self.space = false;
                    self.check_cap();
                    return;
                }
                '\r' => return,
                _ => {}
            }
        } else if c.is_whitespace() {
            self.space = true;
            return;
        }
        self.flush();
        if !pre && self.space && !self.at_line_start() {
            self.s.push(' ');
        }
        self.space = false;
        self.s.push(c);
        if !c.is_whitespace() {
            self.content = self.content.saturating_add(1);
        }
        self.check_cap();
    }

    fn push_str(&mut self, t: &str) {
        for c in t.chars() {
            self.push_char(c, false);
        }
    }

    /// A literal separator (table cells) that is not collapsed with its neighbours.
    fn sep(&mut self, t: &str) {
        if self.full {
            return;
        }
        self.flush();
        self.space = false;
        self.s.push_str(if self.at_line_start() { t.trim_start() } else { t });
        self.check_cap();
    }

    fn hard_break(&mut self) {
        if self.full {
            return;
        }
        self.flush();
        self.space = false;
        if !self.s.is_empty() {
            self.s.push('\n');
        }
        self.check_cap();
    }

    fn check_cap(&mut self) {
        if self.s.len() >= MAX_OUTPUT {
            self.full = true;
        }
    }

    fn finish(self) -> String {
        let mut lines: Vec<&str> = Vec::new();
        let mut blank = false;
        for line in self.s.split('\n') {
            let l = line.trim_end();
            if l.is_empty() {
                if !lines.is_empty() && !blank {
                    lines.push("");
                }
                blank = true;
            } else {
                lines.push(l);
                blank = false;
            }
        }
        while lines.last() == Some(&"") {
            lines.pop();
        }
        // The title is emitted as a heading; most pages repeat it as their first <h1>.
        if let Some(first) = lines.first().copied()
            && first.starts_with("# ")
            && let Some(j) = lines.iter().skip(1).position(|l| !l.is_empty())
            && lines.get(j + 1) == Some(&first)
        {
            lines.remove(j + 1);
            lines.dedup_by(|a, b| a.is_empty() && b.is_empty());
        }
        lines.join("\n")
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Elements.

enum Kind {
    Plain,
    Block,
    Line,
    Heading,
    Item,
    List,
    Pre,
    Tr,
    Link(Box<LinkInfo>),
}

struct LinkInfo {
    url: String,
    start: usize,
    content: usize,
}

struct Entry {
    name: String,
    kind: Kind,
}

const VOID: &[&str] = &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];
/// Elements whose content is dropped.
const SKIPPED: &[&str] = &[
    "noscript", "svg", "iframe", "template", "head", "object", "canvas", "audio", "video", "math", "frameset", "frame", "applet", "datalist",
];
/// Elements whose content is raw text up to the end tag, never markup. Their content is dropped.
const RAW: &[&str] = &["script", "style", "textarea", "xmp", "noembed", "noframes", "iframe"];
/// Start tags that end an open `<p>`.
const CLOSES_P: &[&str] = &[
    "address", "article", "aside", "blockquote", "details", "div", "dl", "fieldset", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6",
    "header", "main", "nav", "ol", "p", "pre", "section", "table", "ul", "li", "dd", "dt",
];
/// Start tags that can only be in the body: they end an unclosed `<head>`.
const ENDS_HEAD: &[&str] = &[
    "body", "div", "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "table", "section", "article", "main", "header", "footer", "nav", "form",
    "pre", "blockquote", "span", "a", "img",
];
const BLOCKS: &[&str] = &["p", "blockquote", "section", "article", "table", "figure", "fieldset", "details", "hgroup", "dl", "form", "caption"];
const LINES: &[&str] =
    &["div", "dd", "dt", "header", "footer", "nav", "main", "aside", "address", "summary", "figcaption", "center", "option", "legend", "thead", "tbody", "tfoot", "body"];

struct Attrs {
    href: Option<String>,
    hidden: bool,
}

struct Conv<'a> {
    src: &'a str,
    out: Out,
    stack: Vec<Entry>,
    /// Stack index of the element whose content is being dropped.
    skip_from: Option<usize>,
    /// The dropped element is `<head>`: its `<title>` is still read.
    skip_head: bool,
    pre_depth: usize,
    pre_first: bool,
    list_depth: usize,
    tr_cells: Vec<u32>,
    title: Option<String>,
    title_only: bool,
    done: bool,
}

impl<'a> Conv<'a> {
    fn new(src: &'a str, title_only: bool) -> Self {
        let mut end = src.len().min(MAX_INPUT);
        while !src.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            src: src.get(..end).unwrap_or(""),
            out: Out::new(),
            stack: Vec::new(),
            skip_from: None,
            skip_head: false,
            pre_depth: 0,
            pre_first: false,
            list_depth: 0,
            tr_cells: Vec::new(),
            title: None,
            title_only,
            done: false,
        }
    }

    fn run(&mut self) {
        let src = self.src;
        let b = src.as_bytes();
        let n = b.len();
        let mut i = 0usize;
        while i < n && !self.done && !self.out.full {
            let lt = b.get(i..).and_then(|r| r.iter().position(|&x| x == b'<')).map_or(n, |p| i + p);
            if lt > i {
                self.text(src.get(i..lt).unwrap_or(""));
                i = lt;
            }
            if i >= n {
                break;
            }
            match b.get(i + 1).copied() {
                Some(b'!') => {
                    i = if b.get(i..).is_some_and(|r| r.starts_with(b"<!--")) {
                        find(b, i + 2, b"-->").map_or(n, |p| p + 3)
                    } else {
                        skip_past_gt(b, i)
                    };
                }
                Some(b'?') => i = skip_past_gt(b, i),
                Some(b'/') => match b.get(i + 2).copied() {
                    Some(c) if c.is_ascii_alphabetic() => {
                        let mut j = i + 2;
                        while j < n && !is_name_end(b[j]) {
                            j += 1;
                        }
                        let name = lower_name(src.get(i + 2..j).unwrap_or(""));
                        i = skip_past_gt(b, j);
                        self.end_tag(&name);
                    }
                    Some(b'>') => i += 3,
                    Some(_) => i = skip_past_gt(b, i),
                    None => i = n,
                },
                Some(c) if c.is_ascii_alphabetic() => self.start_tag(&mut i),
                _ => {
                    self.text("<");
                    i += 1;
                }
            }
        }
        self.pop_to(0);
    }

    fn start_tag(&mut self, i: &mut usize) {
        let src = self.src;
        let b = src.as_bytes();
        let n = b.len();
        let name_start = *i + 1;
        let mut j = name_start;
        while j < n && !is_name_end(b[j]) {
            j += 1;
        }
        let name = lower_name(src.get(name_start..j).unwrap_or(""));
        let Some(gt) = find_tag_end(b, j) else {
            // An unterminated tag swallows the rest of the document, as in a browser.
            *i = n;
            return;
        };
        let attr_src = src.get(j..gt).unwrap_or("");
        let self_closing = attr_src.trim_end().ends_with('/');
        *i = gt + 1;

        if RAW.contains(&name.as_str()) {
            *i = find_end_tag(b, *i, &name).1;
            return;
        }
        if name == "plaintext" {
            *i = n;
            return;
        }
        if name == "title" {
            let (end, after) = find_end_tag(b, *i, "title");
            let raw = src.get(*i..end).unwrap_or("");
            *i = after;
            self.set_title(raw);
            return;
        }
        self.open_element(name, attr_src, self_closing);
    }

    fn set_title(&mut self, raw: &str) {
        if self.title.is_some() || (self.skip_from.is_some() && !self.skip_head) {
            return;
        }
        let clipped: String = raw.chars().take(MAX_TITLE_CHARS * 8).collect();
        let mut decoded = String::new();
        decode_into(&clipped, &mut decoded);
        let t: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| keep_char(*c)).take(MAX_TITLE_CHARS).collect();
        if t.is_empty() {
            return;
        }
        if !self.title_only {
            self.out.block();
            self.out.prefix = Some("# ".into());
            self.out.push_str(&t);
            self.out.block();
        }
        self.title = Some(t);
        if self.title_only {
            self.done = true;
        }
    }

    fn open_element(&mut self, name: String, attr_src: &str, self_closing: bool) {
        if self.skip_head
            && ENDS_HEAD.contains(&name.as_str())
            && let Some(h) = self.skip_from
        {
            self.pop_to(h);
        }
        if self.title_only && name == "body" {
            self.done = true;
            return;
        }
        if VOID.contains(&name.as_str()) {
            if self.skip_from.is_none() && !self.title_only {
                match name.as_str() {
                    "br" => self.out.hard_break(),
                    "hr" => {
                        self.out.block();
                        self.out.push_str("---");
                        self.out.block();
                    }
                    _ => {}
                }
            }
            return;
        }
        self.implied_close(&name);
        if self.stack.len() >= MAX_DEPTH {
            self.done = true;
            return;
        }
        if self_closing && (name == "svg" || name == "math") {
            return;
        }
        let idx = self.stack.len();
        if self.skip_from.is_some() {
            self.stack.push(Entry { name, kind: Kind::Plain });
            return;
        }
        let attrs = parse_attrs(attr_src);
        if attrs.hidden || SKIPPED.contains(&name.as_str()) {
            self.skip_from = Some(idx);
            self.skip_head = name == "head";
            self.stack.push(Entry { name, kind: Kind::Plain });
            return;
        }
        let kind = self.open_effects(&name, &attrs);
        self.stack.push(Entry { name, kind });
    }

    fn open_effects(&mut self, name: &str, attrs: &Attrs) -> Kind {
        if self.title_only {
            return Kind::Plain;
        }
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = usize::from(name.as_bytes().get(1).copied().unwrap_or(b'1').saturating_sub(b'0')).clamp(1, 6);
                self.out.block();
                self.out.prefix = Some(format!("{} ", "#".repeat(level)));
                Kind::Heading
            }
            "ul" | "ol" | "menu" => {
                if self.list_depth == 0 {
                    self.out.block();
                } else {
                    self.out.line();
                }
                self.list_depth += 1;
                Kind::List
            }
            "li" => {
                self.out.line();
                self.out.prefix = Some(format!("{}- ", "  ".repeat(self.list_depth.saturating_sub(1).min(8))));
                Kind::Item
            }
            "pre" => {
                self.out.block();
                self.pre_depth += 1;
                self.pre_first = true;
                Kind::Pre
            }
            "tr" => {
                self.out.line();
                self.tr_cells.push(0);
                Kind::Tr
            }
            "td" | "th" => {
                if let Some(c) = self.tr_cells.last_mut() {
                    if *c > 0 {
                        self.out.sep(" | ");
                    }
                    *c = c.saturating_add(1);
                }
                Kind::Plain
            }
            "a" => match attrs.href.as_deref().and_then(http_url) {
                Some(url) => Kind::Link(Box::new(LinkInfo { url, start: self.out.s.len(), content: self.out.content })),
                None => Kind::Plain,
            },
            _ if BLOCKS.contains(&name) => {
                self.out.block();
                Kind::Block
            }
            _ if LINES.contains(&name) => {
                self.out.line();
                Kind::Line
            }
            _ => Kind::Plain,
        }
    }

    fn implied_close(&mut self, name: &str) {
        let (targets, stops): (&[&str], &[&str]) = match name {
            "li" => (&["li"], &["ul", "ol", "menu"]),
            "dt" | "dd" => (&["dt", "dd"], &["dl"]),
            "tr" => (&["tr"], &["table", "thead", "tbody", "tfoot"]),
            "td" | "th" => (&["td", "th"], &["tr", "table"]),
            "thead" | "tbody" | "tfoot" => (&["thead", "tbody", "tfoot"], &["table"]),
            "option" => (&["option"], &["select", "datalist", "optgroup"]),
            _ => {
                if CLOSES_P.contains(&name) && self.stack.last().is_some_and(|e| e.name == "p") {
                    let len = self.stack.len();
                    self.pop_to(len.saturating_sub(1));
                }
                return;
            }
        };
        let len = self.stack.len();
        for idx in (len.saturating_sub(IMPLIED_WINDOW)..len).rev() {
            let Some(e) = self.stack.get(idx) else { return };
            if targets.contains(&e.name.as_str()) {
                self.pop_to(idx);
                return;
            }
            if stops.contains(&e.name.as_str()) {
                return;
            }
        }
    }

    fn end_tag(&mut self, name: &str) {
        let len = self.stack.len();
        let lo = len.saturating_sub(CLOSE_WINDOW);
        let found = self.stack.get(lo..).and_then(|w| w.iter().rposition(|e| e.name == name));
        if let Some(pos) = found {
            self.pop_to(lo + pos);
        }
    }

    fn pop_to(&mut self, new_len: usize) {
        while self.stack.len() > new_len {
            match self.stack.pop() {
                Some(e) => self.close(e),
                None => break,
            }
        }
    }

    fn close(&mut self, e: Entry) {
        let idx = self.stack.len();
        if self.skip_from == Some(idx) {
            self.skip_from = None;
            self.skip_head = false;
            return;
        }
        if self.skip_from.is_some() {
            return;
        }
        match e.kind {
            Kind::Plain => {}
            Kind::Block => self.out.block(),
            Kind::Line => self.out.line(),
            Kind::Heading => {
                self.out.prefix = None;
                self.out.block();
            }
            Kind::Item => {
                self.out.prefix = None;
                self.out.line();
            }
            Kind::List => {
                self.list_depth = self.list_depth.saturating_sub(1);
                if self.list_depth == 0 {
                    self.out.block();
                } else {
                    self.out.line();
                }
            }
            Kind::Pre => {
                self.pre_depth = self.pre_depth.saturating_sub(1);
                self.out.block();
            }
            Kind::Tr => {
                self.tr_cells.pop();
                self.out.line();
            }
            Kind::Link(l) => {
                if self.out.content > l.content {
                    let seen = self.out.s.get(l.start..).unwrap_or("").trim_end();
                    let bare = l.url.trim_start_matches("https://").trim_start_matches("http://");
                    // The text already is the address (or ends with it): repeating it would only add noise.
                    let repeats = seen.ends_with(l.url.as_str()) || seen.ends_with(bare);
                    if !repeats {
                        self.out.push_str(&format!(" ({})", l.url));
                    }
                }
            }
        }
    }

    fn text(&mut self, seg: &str) {
        if self.skip_from.is_some() || self.title_only {
            return;
        }
        let mut rest = seg;
        while let Some(pos) = rest.find('&') {
            self.emit_str(rest.get(..pos).unwrap_or(""));
            rest = rest.get(pos..).unwrap_or("");
            match decode_entity(rest) {
                Some((c, len)) => {
                    self.emit_char(c);
                    rest = rest.get(len..).unwrap_or("");
                }
                None => {
                    self.emit_char('&');
                    rest = rest.get(1..).unwrap_or("");
                }
            }
        }
        self.emit_str(rest);
    }

    fn emit_str(&mut self, s: &str) {
        for c in s.chars() {
            self.emit_char(c);
        }
    }

    fn emit_char(&mut self, c: char) {
        let pre = self.pre_depth > 0;
        if pre && self.pre_first {
            self.pre_first = false;
            // A newline right after <pre> is not part of the content.
            if c == '\n' {
                return;
            }
        }
        let c = if c == '\u{a0}' { ' ' } else { c };
        if !keep_char(c) {
            return;
        }
        self.out.push_char(c, pre);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Tokenizer helpers.

fn is_name_end(b: u8) -> bool { b.is_ascii_whitespace() || b == b'/' || b == b'>' }

fn lower_name(s: &str) -> String { s.chars().take(32).map(|c| c.to_ascii_lowercase()).collect() }

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

/// Index just after the next `>` at or after `from`, or the end of the input.
fn skip_past_gt(b: &[u8], from: usize) -> usize {
    b.get(from..).and_then(|r| r.iter().position(|&x| x == b'>')).map_or(b.len(), |p| from + p + 1)
}

/// The `>` that ends a start tag. Quotes only open after `=`, so `<a title=it's>` ends where it should.
fn find_tag_end(b: &[u8], from: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut prev = 0u8;
    for (i, &c) in b.iter().enumerate().skip(from) {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                    prev = c;
                }
            }
            None => {
                if c == b'>' {
                    return Some(i);
                }
                if (c == b'"' || c == b'\'') && prev == b'=' {
                    quote = Some(c);
                }
                if !c.is_ascii_whitespace() {
                    prev = c;
                }
            }
        }
    }
    None
}

/// `(end of the raw content, index after the end tag)` for a raw-text element whose start tag ended at `from`.
fn find_end_tag(b: &[u8], from: usize, name: &str) -> (usize, usize) {
    let n = b.len();
    let nb = name.as_bytes();
    let mut i = from;
    while let Some(p) = b.get(i..).and_then(|r| r.iter().position(|&x| x == b'<')) {
        let at = i + p;
        if b.get(at + 1) == Some(&b'/') {
            let cand = b.get(at + 2..at + 2 + nb.len());
            let after = b.get(at + 2 + nb.len()).copied();
            if cand.is_some_and(|c| c.eq_ignore_ascii_case(nb)) && after.is_none_or(is_name_end) {
                return (at, skip_past_gt(b, at));
            }
        }
        i = at + 1;
    }
    (n, n)
}

fn parse_attrs(s: &str) -> Attrs {
    let b = s.as_bytes();
    let len = b.len();
    let mut a = Attrs { href: None, hidden: false };
    let mut i = 0usize;
    let mut count = 0usize;
    while i < len && count < MAX_ATTRS {
        while i < len && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let ns = i;
        while i < len && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if ns == i {
            i += 1;
            continue;
        }
        let name = s.get(ns..i).unwrap_or("");
        while i < len && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = "";
        if i < len && b[i] == b'=' {
            i += 1;
            while i < len && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let start = i + 1;
                let end = b.get(start..).and_then(|r| r.iter().position(|&x| x == q)).map_or(len, |p| start + p);
                val = s.get(start..end).unwrap_or("");
                i = end + 1;
            } else {
                let start = i;
                while i < len && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = s.get(start..i).unwrap_or("");
            }
        }
        count += 1;
        if name.eq_ignore_ascii_case("href") {
            if a.href.is_none() && val.len() <= MAX_URL * 2 {
                let mut d = String::new();
                decode_into(val, &mut d);
                a.href = Some(d);
            }
        } else if name.eq_ignore_ascii_case("hidden") {
            a.hidden = true;
        } else if name.eq_ignore_ascii_case("aria-hidden") {
            if val.trim().eq_ignore_ascii_case("true") {
                a.hidden = true;
            }
        } else if name.eq_ignore_ascii_case("style") && style_hides(val) {
            a.hidden = true;
        }
    }
    a
}

fn style_hides(style: &str) -> bool {
    let compact: String = style.chars().take(4096).filter(|c| !c.is_whitespace()).map(|c| c.to_ascii_lowercase()).collect();
    compact.contains("display:none") || compact.contains("visibility:hidden")
}

/// The link target if it is a plain http(s) URL worth showing.
fn http_url(href: &str) -> Option<String> {
    let h = href.trim();
    let scheme_ok = h.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) || h.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"));
    if !scheme_ok || h.len() > MAX_URL || h.chars().any(|c| c.is_whitespace() || !keep_char(c)) {
        return None;
    }
    Some(h.to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Characters and entities.

/// Characters that are visible or ordinary whitespace. Controls, zero-width and bidi overrides are dropped: they
/// carry nothing for a reader and are a way to hide or reorder text from a person but not from a model.
fn keep_char(c: char) -> bool {
    if c.is_control() {
        return matches!(c, '\n' | '\t' | '\r');
    }
    !matches!(c, '\u{ad}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn decode_into(s: &str, out: &mut String) {
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(rest.get(..pos).unwrap_or(""));
        rest = rest.get(pos..).unwrap_or("");
        match decode_entity(rest) {
            Some((c, len)) => {
                out.push(c);
                rest = rest.get(len..).unwrap_or("");
            }
            None => {
                out.push('&');
                rest = rest.get(1..).unwrap_or("");
            }
        }
    }
    out.push_str(rest);
}

/// Decode the entity at the start of `s` (which starts with `&`): the character and the bytes consumed.
fn decode_entity(s: &str) -> Option<(char, usize)> {
    let b = s.as_bytes();
    if b.get(1) == Some(&b'#') {
        let (radix, start) = match b.get(2) {
            Some(b'x' | b'X') => (16, 3),
            _ => (10, 2),
        };
        let mut i = start;
        let mut v: u32 = 0;
        while let Some(d) = b.get(i).and_then(|&x| char::from(x).to_digit(radix)) {
            v = v.saturating_mul(radix).saturating_add(d);
            i += 1;
            if i - start > 10 {
                break;
            }
        }
        if i == start {
            return None;
        }
        if b.get(i) == Some(&b';') {
            i += 1;
        }
        let c = if v == 0 { '\u{fffd}' } else { char::from_u32(v).unwrap_or('\u{fffd}') };
        return Some((c, i));
    }
    let mut i = 1;
    while b.get(i).is_some_and(|x| x.is_ascii_alphanumeric()) {
        i += 1;
        if i > 12 {
            return None;
        }
    }
    let name = s.get(1..i)?;
    if b.get(i) == Some(&b';') {
        return Some((named_entity(name)?, i + 1));
    }
    // Browsers still decode a few of the oldest entities without the semicolon.
    if matches!(name, "amp" | "lt" | "gt" | "quot" | "nbsp" | "copy" | "reg") {
        return Some((named_entity(name)?, i));
    }
    None
}

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" | "thinsp" => ' ',
        "copy" => '\u{a9}',
        "reg" => '\u{ae}',
        "trade" => '\u{2122}',
        "hellip" => '\u{2026}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "sbquo" => '\u{201a}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "bdquo" => '\u{201e}',
        "laquo" => '\u{ab}',
        "raquo" => '\u{bb}',
        "bull" => '\u{2022}',
        "middot" => '\u{b7}',
        "times" => '\u{d7}',
        "divide" => '\u{f7}',
        "euro" => '\u{20ac}',
        "pound" => '\u{a3}',
        "yen" => '\u{a5}',
        "cent" => '\u{a2}',
        "sect" => '\u{a7}',
        "deg" => '\u{b0}',
        "plusmn" => '\u{b1}',
        "para" => '\u{b6}',
        "micro" => '\u{b5}',
        "iexcl" => '\u{a1}',
        "iquest" => '\u{bf}',
        "frac12" => '\u{bd}',
        "frac14" => '\u{bc}',
        "frac34" => '\u{be}',
        "larr" => '\u{2190}',
        "uarr" => '\u{2191}',
        "rarr" => '\u{2192}',
        "darr" => '\u{2193}',
        "harr" => '\u{2194}',
        "hearts" => '\u{2665}',
        "shy" => '\u{ad}',
        "aacute" => '\u{e1}',
        "agrave" => '\u{e0}',
        "auml" => '\u{e4}',
        "ccedil" => '\u{e7}',
        "eacute" => '\u{e9}',
        "egrave" => '\u{e8}',
        "iacute" => '\u{ed}',
        "ntilde" => '\u{f1}',
        "oacute" => '\u{f3}',
        "ouml" => '\u{f6}',
        "szlig" => '\u{df}',
        "uacute" => '\u{fa}',
        "uuml" => '\u{fc}',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Rust &amp; Tokio &mdash; a guide</title>
  <style>body { color: red } .x::after { content: "</p>" }</style>
  <script>var secret = "SCRIPT-BODY"; if (a < b && c > d) { document.write("<p>x</p>"); }</script>
  <link rel="stylesheet" href="https://cdn.example.com/x.css">
</head>
<body class="page">
  <!-- a comment with <b>markup</b> and a "quote -->
  <nav aria-hidden="true"><a href="https://example.com/skip">Skip me</a></nav>
  <h1>Rust &amp; Tokio</h1>
  <p>First   paragraph
     with <b>bold</b> and <a href="https://example.com/docs?a=1&amp;b=2">the docs</a>, plus a
     <a href="/relative">relative link</a> and <a href="javascript:alert(1)">js link</a>.</p>
  <div style="display: none">HIDDEN-BY-STYLE</div>
  <p hidden>HIDDEN-BY-ATTR</p>
  <h2>Steps</h2>
  <ul>
    <li>One
    <li>Two <ul><li>Nested</li></ul></li>
    <li><a href="https://example.com/x">https://example.com/x</a></li>
  </ul>
  <pre><code>fn main() {
    println!("hi");

}
</code></pre>
  <table>
    <tr><th>Name</th><th>Size</th></tr>
    <tr><td>a.txt</td><td>10&nbsp;KB</td></tr>
  </table>
  <noscript>NOSCRIPT-TEXT</noscript>
  <svg><title>SVG-TITLE</title><text>SVG-TEXT</text></svg>
  <iframe src="https://evil.example"><p>IFRAME-TEXT</p></iframe>
  <template><p>TEMPLATE-TEXT</p></template>
  <p>Caf&eacute; &#169; &#x1F600; &unknown; AT&T &amp</p>
</body></html>"#;

    #[test]
    fn realistic_page() {
        let t = to_text(ARTICLE);
        for gone in [
            "SCRIPT-BODY",
            "document.write",
            "color: red",
            "HIDDEN-BY-STYLE",
            "HIDDEN-BY-ATTR",
            "Skip me",
            "NOSCRIPT-TEXT",
            "SVG-TEXT",
            "SVG-TITLE",
            "IFRAME-TEXT",
            "TEMPLATE-TEXT",
            "comment",
            "markup",
            "javascript",
            "stylesheet",
        ] {
            assert!(!t.contains(gone), "{gone} leaked into:\n{t}");
        }
        assert!(t.starts_with("# Rust & Tokio \u{2014} a guide\n\n# Rust & Tokio\n\nFirst paragraph"), "{t}");
        assert!(t.contains("First paragraph with bold and the docs (https://example.com/docs?a=1&b=2), plus a relative link and js link."), "{t}");
        assert!(t.contains("## Steps\n\n- One\n- Two\n  - Nested\n- https://example.com/x\n"), "{t}");
        assert!(!t.contains("https://example.com/x (https://example.com/x)"), "{t}");
        assert!(t.contains("fn main() {\n    println!(\"hi\");\n\n}"), "{t}");
        assert!(t.contains("Name | Size\na.txt | 10 KB"), "{t}");
        assert!(t.contains("Caf\u{e9} \u{a9} \u{1F600} &unknown; AT&T &"), "{t}");
    }

    #[test]
    fn title_and_dedupe() {
        assert_eq!(title(ARTICLE).as_deref(), Some("Rust & Tokio \u{2014} a guide"));
        assert_eq!(title("<p>no title</p>"), None);
        assert_eq!(title("<svg><title>icon</title></svg><title> real\n title </title>").as_deref(), Some("real title"));
        let t = to_text("<head><title>Same</title></head><body><h1>Same</h1><p>body</p></body>");
        assert_eq!(t, "# Same\n\nbody");
    }

    #[test]
    fn scripts_never_leak() {
        for html in [
            "a<script>SECRET</script>b",
            "a<SCRIPT >SECRET</SCRIPT >b",
            "a<script src=x>SECRET</scr ipt></script>b",
            "a<script>SECRET<!-- </script> -->b",
            "a<script/>SECRET</script>b",
            "a<style>SECRET</style>b",
            "a<noscript><script>SECRET</script>SECRET</noscript>b",
            "a<svg><script>SECRET</script></svg>b",
            "a<svg/>b",
            "a<textarea><b>SECRET</b></textarea>b",
            "a<iframe><script>x</script>SECRET</iframe>b",
            "a<div hidden><p>SECRET<p>SECRET</div>b",
            "a<div aria-hidden=true><span>SECRET</span></div>b",
            "a<div style='color:red; DISPLAY : NONE'>SECRET</div>b",
            "a<span style=\"visibility:hidden\">SECRET</span>b",
            "a<template><div>SECRET</div></template>b",
        ] {
            let t = to_text(html);
            assert!(!t.contains("SECRET"), "leaked from {html:?}: {t:?}");
            assert!(t.starts_with('a') && t.ends_with('b'), "{html:?} -> {t:?}");
        }
        // An unterminated script swallows the rest, like a browser.
        assert_eq!(to_text("a<script>SECRET"), "a");
    }

    #[test]
    fn hidden_state_does_not_leak_into_siblings() {
        let t = to_text("<ul><li hidden>no<li>yes</ul><div hidden><div>no</div>no</div><p>after</p>");
        assert_eq!(t, "- yes\n\nafter");
    }

    #[test]
    fn links() {
        assert_eq!(to_text(r#"<a href="http://a.example/x">A</a>"#), "A (http://a.example/x)");
        assert_eq!(to_text(r#"<a href=" HTTPS://a.example/x ">A</a>"#), "A (HTTPS://a.example/x)");
        assert_eq!(to_text(r##"<a href="mailto:a@b.c">mail</a> <a href="ftp://x/y">ftp</a> <a href="#top">top</a>"##), "mail ftp top");
        assert_eq!(to_text(r#"<a href="https://x.example/a b">spaced</a>"#), "spaced");
        assert_eq!(to_text(r#"<a href="https://x.example/"><img src=i.png></a>"#), "");
        assert_eq!(to_text(r#"<a href="https://x.example/">unclosed"#), "unclosed (https://x.example/)");
        // The visible text can not claim a different address than the one shown after it.
        assert_eq!(to_text(r#"<a href="https://evil.example/">https://good.example/</a>"#), "https://good.example/ (https://evil.example/)");
    }

    #[test]
    fn whitespace_and_breaks() {
        assert_eq!(to_text("  a \n\t b  <br>c<br><br>d "), "a b\nc\n\nd");
        assert_eq!(to_text("<div>a</div><div>b</div>"), "a\nb");
        assert_eq!(to_text("<p>a</p><p></p><p>   </p><p>b</p>"), "a\n\nb");
        assert_eq!(to_text("<h3></h3><ul><li></li></ul>x"), "x");
        assert_eq!(to_text("<h3>t</h3>"), "### t");
        assert_eq!(to_text("a<hr>b"), "a\n\n---\n\nb");
        assert_eq!(to_text("<pre>\nx  y\n\n z</pre>after"), "x  y\n\n z\n\nafter");
        assert_eq!(to_text("<table><tr><td></td><td>b</td></tr></table>"), "| b");
        assert_eq!(to_text("<ul><li><p>para in item</p></li></ul>"), "- para in item");
    }

    #[test]
    fn entities() {
        assert_eq!(to_text("&lt;b&gt; &amp;amp; &quot;&apos;&nbsp;x"), "<b> &amp; \"' x");
        assert_eq!(to_text("&#65;&#x42;&#X43;&#0;&#xD800;&#x110000;&#99999999999;"), "ABC\u{fffd}\u{fffd}\u{fffd}\u{fffd}");
        assert_eq!(to_text("a&shy;b&#x200B;c&#8238;d\u{7}e"), "abcde");
        assert_eq!(to_text("&#;&#x;&;&amp&notanentity;&"), "&#;&#x;&;&&notanentity;&");
        // Decoded markup stays text.
        assert_eq!(to_text("&lt;script&gt;alert(1)&lt;/script&gt;"), "<script>alert(1)</script>");
    }

    #[test]
    fn malformed_input_is_tolerated() {
        assert_eq!(to_text("a < b and c <3 d > e"), "a < b and c <3 d > e");
        assert_eq!(to_text("<p>one<p>two<b>bold<i>both</b>x</p>y"), "one\n\ntwoboldbothx\n\ny");
        assert_eq!(to_text("text</div></span></p>more"), "textmore");
        assert_eq!(to_text("a<b"), "a");
        assert_eq!(to_text("a<!-- never closed"), "a");
        assert_eq!(to_text("a<!-->b<!--->c<!---->d"), "abcd");
        assert_eq!(to_text("a<?php echo 1 ?>b<![CDATA[x]]>c"), "abc");
        assert_eq!(to_text("a</>b</ x>c"), "abc");
        assert_eq!(to_text("<a href='x>y'>t</a>z"), "tz");
        assert_eq!(to_text("<p title=it's>quoted</p>"), "quoted");
        assert_eq!(to_text(""), "");
        assert_eq!(to_text("<html><body></body></html>"), "");
    }

    #[test]
    fn hostile_input_does_not_panic_or_blow_up() {
        // Nesting far deeper than the stack could take if this were recursive.
        let deep = format!("{}deep{}", "<div>".repeat(200_000), "</div>".repeat(200_000));
        assert_eq!(to_text(&deep), "");
        let deep_inline = format!("start{}x{}", "<span>".repeat(100_000), "</span>".repeat(100_000));
        assert!(to_text(&deep_inline).starts_with("start"));
        let deep_hidden = format!("a<div hidden>{}SECRET{}</div>b", "<div>".repeat(100_000), "</div>".repeat(100_000));
        assert!(!to_text(&deep_hidden).contains("SECRET"));
        let unclosed = "<div>".repeat(400);
        assert_eq!(to_text(&format!("{unclosed}tail")), "tail");

        // Huge attributes and attribute floods.
        let big = format!("<a href=\"https://x.example/{}\" title=\"{}\">t</a>", "a".repeat(5_000_000), "b".repeat(1_000_000));
        assert_eq!(to_text(&big), "");
        let many = format!("<div {}>x</div>", "a=1 ".repeat(500_000));
        assert_eq!(to_text(&many), "x");
        let many_hidden = format!("<div {} hidden>x</div>y", "a=1 ".repeat(500_000));
        assert_eq!(to_text(&many_hidden), "x\ny", "attributes past the cap are not read");

        // Floods of tags that trigger implied ends or stray end tags stay linear.
        let flood = "<li>".repeat(300_000) + &"</x>".repeat(300_000) + &"<td>".repeat(300_000);
        let _ = to_text(&flood);
        assert_eq!(to_text(&"</div>".repeat(1_000_000)), "");

        // Output and input are capped.
        assert!(to_text(&"word ".repeat(5_000_000)).len() <= MAX_OUTPUT + 8);
        assert!(to_text(&"<p>x</p>".repeat(2_000_000)).len() <= MAX_OUTPUT + 8);
    }

    #[test]
    fn every_truncation_and_garbage_is_safe() {
        let page = format!("{ARTICLE}\u{1F600}\u{e9}<a href=\"https://x\u{e9}.example/\">\u{4e2d}\u{6587}</a>");
        for end in 0..=page.len() {
            if page.is_char_boundary(end) {
                let _ = to_text(&page[..end]);
                let _ = title(&page[..end]);
            }
        }
        // Deterministic pseudo-random soup of tag fragments.
        let parts = [
            "<", ">", "</", "/>", "<a ", "href=", "\"", "'", "&", "&#", ";", "<script>", "</script>", "<!--", "-->", "<li>", "<td>", "<pre>", " ", "\n", "x", "\u{e9}",
            "<title>", "</title>", "<svg>", "hidden", "=", "<p", "<head>", "<body>",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..300 {
            let mut s = String::new();
            for _ in 0..200 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push_str(parts[(seed % parts.len() as u64) as usize]);
            }
            let _ = extract(&s);
        }
    }
}
