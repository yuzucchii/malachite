//! A small, dependency-free syntax highlighter for code blocks and text
//! attachments: comments, strings, numbers, keywords, constants, types and
//! attributes for the common languages ([`highlight`]). It is lexical only (no
//! grammar), linear in the input and never fails; unknown languages get no
//! spans. Colors come from the theme ([`token_style`]).

use std::ops::Range;

use gpui::{FontStyle, HighlightStyle};
use mlc_ui_theme::Theme;

/// What a highlighted span is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyntaxToken {
    Comment,
    String,
    Number,
    Keyword,
    /// `true`, `false`, `null`, `None`, …
    Constant,
    /// Capitalized identifiers in languages that name types that way.
    Type,
    /// `#[derive]`, `@decorator`, a markdown heading, an XML tag name.
    Attribute,
    /// Diff lines.
    Inserted,
    Deleted,
    Hunk,
}

/// A highlighted byte range (sorted, non-overlapping, on char boundaries).
pub type SyntaxSpan = (Range<usize>, SyntaxToken);

/// Theme style of a token.
pub fn token_style(token: SyntaxToken, theme: &Theme) -> HighlightStyle {
    let c = &theme.colors;
    let color = match token {
        SyntaxToken::Comment => c.text_faint,
        SyntaxToken::String => c.success,
        SyntaxToken::Number | SyntaxToken::Constant => c.warning,
        SyntaxToken::Keyword => c.accent_hover,
        SyntaxToken::Type => c.info,
        SyntaxToken::Attribute => c.text_muted,
        SyntaxToken::Inserted => c.diff_added_text,
        SyntaxToken::Deleted => c.diff_removed_text,
        SyntaxToken::Hunk => c.info,
    };
    HighlightStyle {
        color: Some(color),
        font_style: (token == SyntaxToken::Comment).then_some(FontStyle::Italic),
        ..Default::default()
    }
}

struct Lang {
    line_comments: &'static [&'static str],
    block_comment: Option<(&'static str, &'static str)>,
    /// Quote characters that open a string.
    quotes: &'static [u8],
    /// Quotes whose strings may span lines (backticks, Python's triple quotes are handled apart).
    multiline_quotes: &'static [u8],
    triple_quotes: bool,
    keywords: &'static [&'static str],
    constants: &'static [&'static str],
    capitalized_types: bool,
    /// `#[…]` (Rust) / `@name` (Python, Java, Kotlin, TS) attributes.
    attributes: Attr,
    /// Rust: `'a` is a lifetime unless it closes as a char literal.
    rust_chars: bool,
    case_insensitive: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Attr {
    None,
    RustHash,
    At,
}

const C_KEYWORDS: &[&str] = &[
    "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else", "enum", "extern", "float",
    "for", "goto", "if", "inline", "int", "long", "register", "return", "short", "signed", "sizeof", "static", "struct",
    "switch", "typedef", "union", "unsigned", "void", "volatile", "while", "class", "namespace", "template", "typename",
    "public", "private", "protected", "virtual", "override", "using", "new", "delete", "this", "throw", "try", "catch",
    "constexpr", "noexcept", "operator", "friend", "mutable", "explicit", "bool", "nullptr", "include", "define",
    "ifdef", "ifndef", "endif", "pragma", "import", "interface", "implementation", "end", "property", "self", "id",
];
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "fn", "for", "if",
    "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static",
    "struct", "super", "trait", "type", "unsafe", "use", "where", "while", "yield", "macro_rules", "union",
];
const JS_KEYWORDS: &[&str] = &[
    "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do",
    "else", "export", "extends", "finally", "for", "from", "function", "if", "import", "in", "instanceof", "let", "new",
    "of", "return", "static", "super", "switch", "this", "throw", "try", "typeof", "var", "void", "while", "with",
    "yield", "type", "interface", "enum", "implements", "private", "protected", "public", "readonly", "declare",
    "namespace", "abstract", "as", "keyof", "satisfies",
];
const GO_KEYWORDS: &[&str] = &[
    "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto",
    "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type", "var",
];
const JAVA_KEYWORDS: &[&str] = &[
    "abstract", "assert", "break", "case", "catch", "class", "const", "continue", "default", "do", "else", "enum",
    "extends", "final", "finally", "for", "if", "implements", "import", "instanceof", "interface", "native", "new",
    "package", "private", "protected", "public", "return", "static", "super", "switch", "synchronized", "this", "throw",
    "throws", "try", "void", "volatile", "while", "var", "val", "fun", "object", "when", "is", "in", "override",
    "open", "data", "sealed", "companion", "lateinit", "suspend", "internal", "func", "let", "struct", "protocol",
    "extension", "guard", "init", "deinit", "inout", "mutating", "self", "Self", "throws", "rethrows", "async", "await",
    "namespace", "using", "readonly", "ref", "out", "get", "set", "def", "trait", "match", "with", "yield", "lazy",
    "case", "sealed", "implicit", "typealias", "where", "dynamic", "base", "virtual", "partial",
];
const PY_KEYWORDS: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except",
    "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise",
    "return", "try", "while", "with", "yield", "match", "case", "self",
];
const RUBY_KEYWORDS: &[&str] = &[
    "alias", "and", "begin", "break", "case", "class", "def", "defined?", "do", "else", "elsif", "end", "ensure", "for",
    "if", "in", "module", "next", "not", "or", "redo", "rescue", "retry", "return", "self", "super", "then", "unless",
    "until", "when", "while", "yield", "require", "attr_reader", "attr_accessor", "puts",
];
const PHP_KEYWORDS: &[&str] = &[
    "abstract", "and", "array", "as", "break", "case", "catch", "class", "const", "continue", "declare", "default", "do",
    "echo", "else", "elseif", "empty", "extends", "final", "finally", "fn", "for", "foreach", "function", "global", "if",
    "implements", "include", "instanceof", "interface", "isset", "match", "namespace", "new", "or", "private",
    "protected", "public", "require", "return", "static", "switch", "throw", "trait", "try", "use", "var", "while",
];
const SH_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "case", "esac", "for", "while", "until", "do", "done", "in", "function", "select",
    "return", "exit", "export", "local", "readonly", "declare", "set", "unset", "shift", "source", "alias", "echo", "cd",
    "test", "trap", "eval", "exec",
];
const SQL_KEYWORDS: &[&str] = &[
    "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create", "table", "index", "view",
    "drop", "alter", "add", "column", "primary", "key", "foreign", "references", "not", "null", "and", "or", "in", "is",
    "like", "between", "join", "inner", "left", "right", "outer", "full", "on", "as", "group", "by", "order", "having",
    "limit", "offset", "distinct", "union", "all", "case", "when", "then", "else", "end", "exists", "with", "returning",
    "begin", "commit", "rollback", "transaction", "unique", "default", "integer", "text", "real", "blob", "varchar",
    "if", "asc", "desc", "count", "cascade", "trigger", "pragma",
];
const LUA_KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "for", "function", "goto", "if", "in", "local", "not", "or", "repeat",
    "return", "then", "until", "while",
];
const CSS_KEYWORDS: &[&str] = &["important", "inherit", "initial", "auto", "none"];
const COMMON_CONSTANTS: &[&str] = &["true", "false", "null", "undefined", "nil", "None", "True", "False", "NaN", "Infinity"];

const fn lang(line_comments: &'static [&'static str], keywords: &'static [&'static str]) -> Lang {
    Lang {
        line_comments,
        block_comment: None,
        quotes: b"\"'",
        multiline_quotes: &[],
        triple_quotes: false,
        keywords,
        constants: COMMON_CONSTANTS,
        capitalized_types: false,
        attributes: Attr::None,
        rust_chars: false,
        case_insensitive: false,
    }
}

const C_LIKE: Lang = Lang { block_comment: Some(("/*", "*/")), capitalized_types: true, ..lang(&["//"], C_KEYWORDS) };

fn lang_for(name: &str) -> Option<Lang> {
    let n = name.trim().to_ascii_lowercase();
    Some(match n.as_str() {
        "rust" | "rs" => Lang {
            quotes: b"\"",
            rust_chars: true,
            attributes: Attr::RustHash,
            multiline_quotes: b"\"",
            ..C_LIKE
        }
        .with_keywords(RUST_KEYWORDS),
        "c" | "h" | "cpp" | "c++" | "cc" | "hpp" | "objc" | "objective-c" | "m" | "mm" => C_LIKE,
        "javascript" | "js" | "jsx" | "mjs" | "cjs" | "typescript" | "ts" | "tsx" => Lang {
            quotes: b"\"'`",
            multiline_quotes: b"`",
            attributes: Attr::At,
            ..C_LIKE
        }
        .with_keywords(JS_KEYWORDS),
        "go" | "golang" => Lang { quotes: b"\"'`", multiline_quotes: b"`", ..C_LIKE }.with_keywords(GO_KEYWORDS),
        "java" | "kotlin" | "kt" | "swift" | "csharp" | "cs" | "c#" | "scala" | "dart" => {
            Lang { attributes: Attr::At, triple_quotes: true, ..C_LIKE }.with_keywords(JAVA_KEYWORDS)
        }
        "php" => Lang { line_comments: &["//", "#"], ..C_LIKE }.with_keywords(PHP_KEYWORDS),
        "python" | "py" => Lang { triple_quotes: true, capitalized_types: true, attributes: Attr::At, ..lang(&["#"], PY_KEYWORDS) },
        "ruby" | "rb" => Lang { capitalized_types: true, ..lang(&["#"], RUBY_KEYWORDS) },
        "bash" | "sh" | "shell" | "zsh" | "fish" | "console" => lang(&["#"], SH_KEYWORDS),
        "sql" => Lang { block_comment: Some(("/*", "*/")), case_insensitive: true, ..lang(&["--"], SQL_KEYWORDS) },
        "lua" => Lang { block_comment: Some(("--[[", "]]")), ..lang(&["--"], LUA_KEYWORDS) },
        "json" | "jsonc" | "json5" | "jsonl" => Lang { quotes: b"\"", block_comment: Some(("/*", "*/")), ..lang(&["//"], &[]) },
        "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" | "dockerfile" | "makefile" | "make" | "cmake" | "r" => lang(&["#"], &[]),
        // `//` is not a comment in plain CSS (`url(http://…)`).
        "css" | "scss" | "less" => Lang { block_comment: Some(("/*", "*/")), attributes: Attr::At, ..lang(&[], CSS_KEYWORDS) },
        "kdl" => Lang { block_comment: Some(("/*", "*/")), quotes: b"\"", ..lang(&["//"], &[]) },
        _ => return None,
    })
}

impl Lang {
    const fn with_keywords(mut self, keywords: &'static [&'static str]) -> Lang {
        self.keywords = keywords;
        self
    }
}

/// Highlight `code` as `language` (a fence tag or [`mlc_protocol`]-style
/// language name such as `rust`, `py`, `ts`, `diff`, `xml`, `markdown`).
/// Unknown languages answer no spans.
pub fn highlight(code: &str, language: &str) -> Vec<SyntaxSpan> {
    let l = language.trim().to_ascii_lowercase();
    match l.as_str() {
        "diff" | "patch" => return highlight_diff(code),
        "markdown" | "md" => return highlight_markdown(code),
        "xml" | "svg" | "plist" => return highlight_xml(code),
        _ => {}
    }
    match lang_for(&l) {
        Some(lang) => scan(code, &lang),
        None => Vec::new(),
    }
}

thread_local! {
    /// What [`highlighted`] answered last, by a hash of the text and its language.
    static LAST: std::cell::RefCell<std::collections::HashMap<(u64, usize), std::sync::Arc<[SyntaxSpan]>>> = Default::default();
}

/// How many texts [`highlighted`] remembers.
const REMEMBERED: usize = 64;

/// [`highlight`] for a text that is drawn again on every frame: scanned once, then remembered.
pub(crate) fn highlighted(code: &str, language: &str) -> std::sync::Arc<[SyntaxSpan]> {
    use std::hash::{Hash as _, Hasher as _};
    let mut hash = std::hash::DefaultHasher::new();
    (code, language).hash(&mut hash);
    let key = (hash.finish(), code.len());
    LAST.with_borrow_mut(|last| {
        if let Some(spans) = last.get(&key) {
            return spans.clone();
        }
        if last.len() >= REMEMBERED {
            last.clear();
        }
        let spans: std::sync::Arc<[SyntaxSpan]> = highlight(code, language).into();
        last.insert(key, spans.clone());
        spans
    })
}

/// The language a fence label names, for [`highlight`]: `diff:path` → `diff`,
/// `src/main.rs` → `rs`, `Cargo.toml` → `toml`, `.bashrc` → `bash`,
/// `rust,ignore` → `rust`, `rust` → `rust` (labels without a path or an
/// extension are returned as they are).
pub fn fence_language(label: &str) -> &str {
    let label = label.trim();
    if label.starts_with("diff:") {
        return "diff";
    }
    let label = label.split(',').next().unwrap_or(label);
    let name = label.rsplit(['/', '\\']).next().unwrap_or(label);
    match name {
        "Makefile" | "makefile" | "GNUmakefile" => return "makefile",
        "Dockerfile" | "Containerfile" => return "dockerfile",
        "CMakeLists.txt" => return "cmake",
        ".bashrc" | ".bash_profile" | ".profile" | ".zshrc" | ".zprofile" | ".zshenv" => return "bash",
        _ => {}
    }
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext,
        _ if name.is_empty() => label,
        _ => name,
    }
}

fn is_ident_start(b: u8) -> bool { b.is_ascii_alphabetic() || b == b'_' || b == b'$' }
fn is_ident(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' || b == b'$' }

fn line_end(s: &[u8], from: usize) -> usize { s[from..].iter().position(|&b| b == b'\n').map_or(s.len(), |p| from + p) }

fn scan(code: &str, lang: &Lang) -> Vec<SyntaxSpan> {
    let s = code.as_bytes();
    let mut out: Vec<SyntaxSpan> = Vec::new();
    // Where the next `]` is (`None`: none left), for `#[` attributes: looked up
    // again only once the scan has passed it, so unclosed `#[`s stay linear.
    let mut next_close: Option<(usize, Option<usize>)> = None;
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        let rest = &s[i..];
        // Comments.
        if let Some((open, close)) = lang.block_comment
            && rest.starts_with(open.as_bytes())
        {
            let end = find(s, i + open.len(), close.as_bytes()).map_or(s.len(), |p| p + close.len());
            out.push((i..end, SyntaxToken::Comment));
            i = end;
            continue;
        }
        if lang.line_comments.iter().any(|c| rest.starts_with(c.as_bytes())) && !(b == b'#' && lang.attributes == Attr::RustHash) {
            // `$#` and `${#x}` in shells are not comments.
            if !(b == b'#' && i > 0 && matches!(s[i - 1], b'$' | b'{')) {
                let end = line_end(s, i);
                out.push((i..end, SyntaxToken::Comment));
                i = end;
                continue;
            }
        }
        // Attributes.
        if lang.attributes == Attr::RustHash && b == b'#' && matches!(s.get(i + 1), Some(b'[') | Some(b'!')) {
            let close = match next_close {
                Some((from, found)) if from <= i && found.is_none_or(|p| p >= i) => found,
                _ => {
                    let found = find(s, i, b"]");
                    next_close = Some((i, found));
                    found
                }
            };
            let end = close.map_or_else(|| line_end(s, i), |p| p + 1);
            out.push((i..end, SyntaxToken::Attribute));
            i = end;
            continue;
        }
        if lang.attributes == Attr::At && b == b'@' && s.get(i + 1).is_some_and(|&n| is_ident_start(n)) {
            let mut end = i + 1;
            while end < s.len() && (is_ident(s[end]) || s[end] == b'.' || s[end] == b'-') {
                end += 1;
            }
            out.push((i..end, SyntaxToken::Attribute));
            i = end;
            continue;
        }
        // Strings.
        if lang.triple_quotes && (rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''")) {
            let q = &rest[..3];
            let end = find(s, i + 3, q).map_or(s.len(), |p| p + 3);
            out.push((i..end, SyntaxToken::String));
            i = end;
            continue;
        }
        if lang.rust_chars && b == b'\'' {
            if let Some(end) = rust_char_end(s, i) {
                out.push((i..end, SyntaxToken::String));
                i = end;
            } else {
                // A lifetime: `'a`.
                i += 1;
                while i < s.len() && is_ident(s[i]) {
                    i += 1;
                }
            }
            continue;
        }
        if lang.quotes.contains(&b) {
            let multiline = lang.multiline_quotes.contains(&b);
            let end = string_end(s, i, b, multiline);
            out.push((i..end, SyntaxToken::String));
            i = end;
            continue;
        }
        // Numbers (not inside identifiers).
        if b.is_ascii_digit() && (i == 0 || !is_ident(s[i - 1])) {
            let mut end = i + 1;
            while end < s.len() && (s[end].is_ascii_alphanumeric() || s[end] == b'_' || (s[end] == b'.' && s.get(end + 1).is_some_and(u8::is_ascii_digit))) {
                end += 1;
            }
            out.push((i..end, SyntaxToken::Number));
            i = end;
            continue;
        }
        // Words.
        if is_ident_start(b) {
            let mut end = i + 1;
            while end < s.len() && is_ident(s[end]) {
                end += 1;
            }
            let word = &code[i..end];
            let is_kw = if lang.case_insensitive {
                lang.keywords.iter().any(|k| k.eq_ignore_ascii_case(word))
            } else {
                lang.keywords.contains(&word)
            };
            let token = if is_kw {
                Some(SyntaxToken::Keyword)
            } else if lang.constants.contains(&word) {
                Some(SyntaxToken::Constant)
            } else if lang.capitalized_types && b.is_ascii_uppercase() && word.bytes().any(|c| c.is_ascii_lowercase()) {
                Some(SyntaxToken::Type)
            } else {
                None
            };
            if let Some(t) = token {
                out.push((i..end, t));
            }
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn find(s: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= s.len() || needle.is_empty() {
        return None;
    }
    s[from..].windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

/// End (exclusive) of the string opened at `start` by `quote`. Backslash
/// escapes the next byte; a single-line string also ends at the newline.
fn string_end(s: &[u8], start: usize, quote: u8, multiline: bool) -> usize {
    let mut i = start + 1;
    while i < s.len() {
        match s[i] {
            b'\\' => i += 2,
            b'\n' if !multiline => return i,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    s.len()
}

/// `'x'`, `'\n'`, `'\u{1F600}'`, `'é'` → end of the char literal; `None` for a lifetime.
fn rust_char_end(s: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if s.get(i) == Some(&b'\\') {
        i += 2;
        while i < s.len() && s[i] != b'\'' && s[i] != b'\n' && i - start < 12 {
            i += 1;
        }
    } else {
        // One char (1–4 bytes).
        i += 1;
        while i < s.len() && (s[i] & 0xC0) == 0x80 {
            i += 1;
        }
    }
    (s.get(i) == Some(&b'\'')).then_some(i + 1)
}

fn highlight_diff(code: &str) -> Vec<SyntaxSpan> {
    let mut out = Vec::new();
    let mut at = 0;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let token = match crate::code_block::diff_line_kind(body) {
            crate::DiffLineKind::Added => Some(SyntaxToken::Inserted),
            crate::DiffLineKind::Removed => Some(SyntaxToken::Deleted),
            crate::DiffLineKind::Hunk => Some(SyntaxToken::Hunk),
            crate::DiffLineKind::Meta => Some(SyntaxToken::Attribute),
            crate::DiffLineKind::Context => None,
        };
        if let Some(t) = token.filter(|_| !body.is_empty()) {
            out.push((at..at + body.len(), t));
        }
        at += line.len();
    }
    out
}

fn highlight_markdown(code: &str) -> Vec<SyntaxSpan> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut fenced = false;
    for line in code.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let trimmed = body.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            out.push((at..at + body.len(), SyntaxToken::String));
        } else if fenced {
            if !body.is_empty() {
                out.push((at..at + body.len(), SyntaxToken::String));
            }
        } else if trimmed.starts_with('#') {
            out.push((at..at + body.len(), SyntaxToken::Keyword));
        } else if trimmed.starts_with('>') {
            out.push((at..at + body.len(), SyntaxToken::Comment));
        }
        at += line.len();
    }
    out
}

fn highlight_xml(code: &str) -> Vec<SyntaxSpan> {
    let s = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_tag = false;
    while i < s.len() {
        if s[i..].starts_with(b"<!--") {
            let end = find(s, i + 4, b"-->").map_or(s.len(), |p| p + 3);
            out.push((i..end, SyntaxToken::Comment));
            i = end;
            continue;
        }
        match s[i] {
            b'<' => {
                in_tag = true;
                let mut end = i + 1;
                while end < s.len() && matches!(s[end], b'/' | b'?' | b'!') {
                    end += 1;
                }
                while end < s.len() && (is_ident(s[end]) || matches!(s[end], b':' | b'-' | b'.')) {
                    end += 1;
                }
                out.push((i..end, SyntaxToken::Keyword));
                i = end;
            }
            b'>' => {
                in_tag = false;
                i += 1;
            }
            b'"' | b'\'' if in_tag => {
                let end = string_end(s, i, s[i], true);
                out.push((i..end, SyntaxToken::String));
                i = end;
            }
            b if in_tag && is_ident_start(b) => {
                let mut end = i + 1;
                while end < s.len() && (is_ident(s[end]) || matches!(s[end], b':' | b'-')) {
                    end += 1;
                }
                out.push((i..end, SyntaxToken::Attribute));
                i = end;
            }
            _ => i += 1,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use SyntaxToken::*;

    fn spans<'a>(code: &'a str, lang: &str) -> Vec<(&'a str, SyntaxToken)> {
        highlight(code, lang).into_iter().map(|(r, t)| (&code[r], t)).collect()
    }

    #[test]
    fn rust() {
        let code = "#[derive(Debug)]\nfn main() { let s: &'a str = \"hi \\\"x\\\"\"; // done\n let c = 'é'; 42u8 }";
        assert_eq!(
            spans(code, "rust"),
            [
                ("#[derive(Debug)]", Attribute),
                ("fn", Keyword),
                ("let", Keyword),
                ("\"hi \\\"x\\\"\"", String),
                ("// done", Comment),
                ("let", Keyword),
                ("'é'", String),
                ("42u8", Number),
            ]
        );
    }

    #[test]
    fn python_and_shell() {
        assert_eq!(
            spans("@app.route\ndef f(x=None):\n    \"\"\"doc\n    more\"\"\"\n    return 1  # one", "py"),
            [("@app.route", Attribute), ("def", Keyword), ("None", Constant), ("\"\"\"doc\n    more\"\"\"", String), ("return", Keyword), ("1", Number), ("# one", Comment)]
        );
        assert_eq!(spans("echo $# ${#a} # c", "bash"), [("echo", Keyword), ("# c", Comment)]);
    }

    #[test]
    fn json_sql_diff_markdown_xml() {
        assert_eq!(spans("{\"a\": [1, true, null]}", "json"), [("\"a\"", String), ("1", Number), ("true", Constant), ("null", Constant)]);
        assert_eq!(spans("SELECT x FROM t -- c", "sql"), [("SELECT", Keyword), ("FROM", Keyword), ("-- c", Comment)]);
        assert_eq!(spans("@@ -1 +1 @@\n-a\n+b\n c", "diff"), [("@@ -1 +1 @@", Hunk), ("-a", Deleted), ("+b", Inserted)]);
        assert_eq!(spans("# Title\ntext\n> quote", "markdown"), [("# Title", Keyword), ("> quote", Comment)]);
        assert_eq!(spans("<a href=\"x\"><!-- c --></a>", "xml"), [("<a", Keyword), ("href", Attribute), ("\"x\"", String), ("<!-- c -->", Comment), ("</a", Keyword)]);
    }

    #[test]
    fn never_panics_and_stays_on_char_boundaries() {
        let nasty = ["'", "\"", "\"\\", "'\\", "/*", "<!--", "'é", "日本語 \"日\" '本' // 語", "#", "@", "\\", "0x", "'\\u{1F600}'"];
        for lang in ["rust", "py", "js", "go", "sql", "lua", "json", "xml", "diff", "markdown", "bash", "css", "nope"] {
            for code in nasty {
                for (r, _) in highlight(code, lang) {
                    assert!(code.is_char_boundary(r.start) && code.is_char_boundary(r.end) && r.start < r.end, "{lang} {code:?} {r:?}");
                }
            }
        }
        assert!(highlight("fn x() {}", "unknown-language").is_empty());
    }

    /// Every construct that looks ahead for its end (attributes, block
    /// comments, strings, tags) stays linear when the end never comes.
    #[test]
    fn unclosed_constructs_stay_linear() {
        let cases = [
            ("rust", "#[a\n"),
            ("rust", "#![a\n"),
            ("rust", "/* a\n"),
            ("rust", "\"a\n"),
            ("py", "'''a\n"),
            ("xml", "<!-- a\n"),
            ("xml", "<a b=\"c\n"),
        ];
        for (lang, line) in cases {
            let small = line.repeat(2_000);
            let big = line.repeat(32_000);
            let t = std::time::Instant::now();
            let a = highlight(&small, lang).len();
            let small_t = t.elapsed();
            let t = std::time::Instant::now();
            let b = highlight(&big, lang).len();
            let big_t = t.elapsed();
            // 16× the input: linear is ~16× the time; quadratic would be ~256×.
            assert!(
                big_t < small_t * 64 + std::time::Duration::from_millis(50),
                "{lang} {line:?}: {small_t:?} -> {big_t:?} ({a}, {b} spans)"
            );
        }
        // An attribute still ends at its `]`, across lines, after unclosed ones.
        let code = "#[a\n#[b\nfn x() {}\n#[derive(\n  Debug,\n)]\nstruct S;";
        let attrs: Vec<&str> = highlight(code, "rust").into_iter().filter(|(_, t)| *t == Attribute).map(|(r, _)| &code[r]).collect();
        assert_eq!(attrs, ["#[a\n#[b\nfn x() {}\n#[derive(\n  Debug,\n)]"]);
        assert_eq!(spans("#[a\nlet x = 1;", "rust"), [("#[a", Attribute), ("let", Keyword), ("1", Number)]);
        assert_eq!(spans("#[a] #[b", "rust"), [("#[a]", Attribute), ("#[b", Attribute)]);
    }

    #[test]
    fn fence_labels_name_languages() {
        for (label, lang) in [
            ("rust", "rust"),
            ("Rust ", "Rust"),
            ("rust,ignore", "rust"),
            ("src/main.rs", "rs"),
            ("crates\\x\\lib.rs", "rs"),
            ("Cargo.toml", "toml"),
            (".bashrc", "bash"),
            ("c++", "c++"),
            ("objective-c", "objective-c"),
            ("diff", "diff"),
            ("diff:a/b.rs", "diff"),
            ("docker/Dockerfile", "dockerfile"),
            ("README", "README"),
            ("dir/", "dir/"),
        ] {
            assert_eq!(fence_language(label), lang, "{label:?}");
        }
        assert!(!highlight("fn x() {}", fence_language("crates/x/src/main.rs")).is_empty());
        assert!(!highlight("[a]\nb = 1", fence_language("Cargo.toml")).is_empty());
    }

    #[test]
    fn spans_are_sorted_and_disjoint() {
        let code = "fn a() { \"s\" /* c */ 1 } // e\n#[x] struct S;";
        let v = highlight(code, "rust");
        assert!(v.windows(2).all(|w| w[0].0.end <= w[1].0.start));
    }
}
