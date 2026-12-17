//! Symbol extraction: run the per-language query over a parsed tree and turn matches
//! into [`Symbol`]s with kind, scope, line and signature.

use std::cell::RefCell;

use mlc_protocol::SymbolKind;
use serde::{Deserialize, Serialize};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Parser, QueryCursor};

use crate::lang::{Lang, collapse_ws};

/// Longest signature we keep (chars).
const MAX_SIG_CHARS: usize = 200;

/// A definition found in a file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    /// 1-based first line.
    pub line: u32,
    /// 1-based last line.
    pub end_line: u32,
    /// The definition header, whitespace-collapsed and trimmed.
    pub signature: String,
    /// Display of the nearest named enclosing scope, e.g. `impl Foo`, `class Bar`.
    pub scope: Option<String>,
    /// Bare names of all enclosing scopes joined with `::`, e.g. `outer::Foo`.
    pub qual: Option<String>,
    /// Number of enclosing containers (0 = top level).
    pub depth: u8,
    /// Defined inside a function body.
    pub local: bool,
    /// The enclosing scope is not itself a symbol (Rust `impl`, Go receiver), so it is
    /// rendered as a header line in outlines.
    pub header: bool,
}

impl Symbol {
    /// `scope::name`, used for qualified fuzzy search.
    pub fn qualified(&self) -> String {
        match &self.qual {
            Some(q) => format!("{q}::{}", self.name),
            None => self.name.clone(),
        }
    }
}

thread_local! {
    static PARSERS: RefCell<Vec<Option<Parser>>> = RefCell::new((0..Lang::ALL.len()).map(|_| None).collect());
}

/// Parse `src` as `lang` and extract its symbols in source order.
pub fn extract_symbols(lang: Lang, src: &[u8]) -> Vec<Symbol> {
    let tree = PARSERS.with(|cell| {
        let mut parsers = cell.borrow_mut();
        let slot = &mut parsers[lang as usize];
        if slot.is_none() {
            let mut p = Parser::new();
            if p.set_language(&lang.language()).is_err() {
                return None;
            }
            *slot = Some(p);
        }
        let parser = slot.as_mut()?;
        let tree = parser.parse(src, None);
        if tree.is_none() {
            parser.reset();
        }
        tree
    });
    let Some(tree) = tree else { return Vec::new() };
    let cq = lang.query();

    struct Raw<'t> {
        name: Node<'t>,
        def: Node<'t>,
        kind: SymbolKind,
        pattern: usize,
    }
    let mut raws: Vec<Raw<'_>> = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&cq.query, tree.root_node(), src);
    while let Some(m) = matches.next() {
        let mut name = None;
        let mut def = None;
        for cap in m.captures {
            if cap.index == cq.name_idx {
                name = Some(cap.node);
            }
            if let Some(Some(k)) = cq.def_kinds.get(cap.index as usize) {
                def = Some((cap.node, *k));
            }
        }
        if let (Some(name), Some((def, kind))) = (name, def) {
            raws.push(Raw { name, def, kind, pattern: m.pattern_index });
        }
    }
    raws.sort_by_key(|r| (r.name.start_byte(), r.pattern));
    raws.dedup_by_key(|r| r.name.start_byte());
    raws.sort_by_key(|r| (r.def.start_byte(), r.name.start_byte()));

    let mut out = Vec::with_capacity(raws.len());
    for r in raws {
        let name = String::from_utf8_lossy(&src[r.name.byte_range()]).trim().to_string();
        if name.is_empty() {
            continue;
        }
        let mut kind = r.kind;
        let mut scope: Option<String> = None;
        let mut quals: Vec<String> = Vec::new();
        let mut depth = 0u8;
        let mut local = false;
        let mut header = false;
        let mut nearest_type_like = None;
        let mut anc = r.def.parent();
        while let Some(n) = anc {
            if let Some(c) = lang.container(n, src) {
                depth = depth.saturating_add(1);
                if nearest_type_like.is_none() {
                    nearest_type_like = Some(c.type_like);
                }
                local |= c.fn_like;
                if let Some((display, bare)) = c.label {
                    if scope.is_none() {
                        scope = Some(display);
                        header = c.header;
                    }
                    quals.push(bare);
                }
            }
            anc = n.parent();
        }
        // Go methods: the receiver type is the scope.
        if lang == Lang::Go && r.def.kind() == "method_declaration"
            && let Some(recv) = go_receiver_type(r.def, src) {
                scope = Some(format!("type {recv}"));
                quals.push(recv);
                header = true;
                depth = depth.saturating_add(1);
            }
        if kind == SymbolKind::Function && nearest_type_like == Some(true) {
            kind = SymbolKind::Method;
        }
        let signature = signature(lang, r.def, src);
        if kind == SymbolKind::Variable {
            if local {
                continue; // local variables are noise
            }
            let is_const = signature.starts_with("const ")
                || signature.starts_with("export const ")
                || (lang == Lang::Python && is_upper_snake(&name));
            if is_const {
                kind = SymbolKind::Constant;
            }
        }
        if kind == SymbolKind::Constant && local && lang != Lang::Rust {
            continue;
        }
        quals.reverse();
        let qual = if quals.is_empty() { None } else { Some(quals.join("::")) };
        out.push(Symbol {
            name,
            kind,
            line: r.def.start_position().row as u32 + 1,
            end_line: r.def.end_position().row as u32 + 1,
            signature,
            scope,
            qual,
            depth,
            local,
            header,
        });
    }
    out
}

fn is_upper_snake(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn go_receiver_type(def: Node<'_>, src: &[u8]) -> Option<String> {
    let recv = def.child_by_field_name("receiver")?;
    let mut cursor = recv.walk();
    for param in recv.named_children(&mut cursor) {
        if let Some(ty) = param.child_by_field_name("type") {
            let t = crate::lang::text(ty, src);
            let t = t.trim_start_matches('*');
            let t = t.split('[').next().unwrap_or(t).trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// The definition header: from the definition (or a same-line wrapper such as
/// `export`) up to its body, whitespace-collapsed; the first line when there is no body.
fn signature(lang: Lang, def: Node<'_>, src: &[u8]) -> String {
    let row = def.start_position().row;
    let mut start = def.start_byte();
    // Skip leading decorators / attributes that are children of the definition.
    {
        let mut cursor = def.walk();
        for child in def.children(&mut cursor) {
            if matches!(child.kind(), "decorator" | "attribute_item" | "comment" | "line_comment" | "block_comment") {
                start = child.end_byte();
            } else {
                break;
            }
        }
    }
    if start == def.start_byte() {
        let mut node = def;
        while let Some(p) = node.parent() {
            if p.start_position().row == row && lang.is_sig_wrapper(p.kind()) {
                start = p.start_byte();
                node = p;
            } else {
                break;
            }
        }
    }
    // C `typedef struct { … } name;` → keep both ends, elide the body.
    if lang == Lang::C && def.kind() == "type_definition"
        && let Some(body) = def.child_by_field_name("type").and_then(|t| t.child_by_field_name("body")) {
            let head = collapse_ws(&String::from_utf8_lossy(&src[start..body.start_byte()]));
            let tail = collapse_ws(&String::from_utf8_lossy(&src[body.end_byte()..def.end_byte()]));
            let tail = tail.trim_end_matches(';').trim();
            return truncate_sig(format!("{head} {{ … }} {tail}"));
        }
    let body = def.child_by_field_name("body").filter(|b| b.start_byte() > start);
    let raw: &[u8] = match body {
        Some(b) => &src[start..b.start_byte()],
        None => {
            let rest = &src[start..def.end_byte().max(start)];
            let end = memchr::memchr(b'\n', rest).unwrap_or(rest.len());
            &rest[..end]
        }
    };
    let s = collapse_ws(&String::from_utf8_lossy(raw));
    let mut s = s.trim_end_matches(['{', ':', ',', ';', ' ']).trim_end().to_string();
    if lang == Lang::Go {
        let prefix = match def.kind() {
            "type_spec" | "type_alias" => "type ",
            "const_spec" => "const ",
            "var_spec" => "var ",
            _ => "",
        };
        if !prefix.is_empty() && !s.starts_with(prefix) {
            s = format!("{prefix}{s}");
        }
    }
    truncate_sig(s)
}

fn truncate_sig(mut s: String) -> String {
    if s.chars().count() > MAX_SIG_CHARS {
        s = s.chars().take(MAX_SIG_CHARS).collect::<String>();
        s.push('…');
    }
    s
}

/// Collect hashes of distinct identifier-like words (length ≥ 3) in `src`,
/// sorted and deduplicated. Used for centrality ("how many files mention X").
pub(crate) fn ident_hashes(src: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut i = 0;
    let n = src.len();
    while i < n {
        let c = src[i];
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            i += 1;
            while i < n && (src[i].is_ascii_alphanumeric() || src[i] == b'_') {
                i += 1;
            }
            if i - start >= 3 {
                out.push(fnv1a(&src[start..i]));
            }
        } else if c.is_ascii_digit() {
            // skip numbers (and their suffixes) entirely
            while i < n && (src[i].is_ascii_alphanumeric() || src[i] == b'_') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// FNV-1a 64-bit (stable across runs; stored in snapshots).
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
