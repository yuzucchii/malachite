//! Token-budgeted repo map: a directory tree plus top-level signatures per file,
//! ranked by focus relevance, then symbol centrality, then recency.

use std::collections::HashMap;

use mlc_protocol::SymbolKind;
use serde::{Deserialize, Serialize};

use crate::extract::{Symbol, fnv1a};
use crate::index::{CodeIndex, Derived, FileEntry, IndexData};

/// The rendered map.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RepoMap {
    pub text: String,
    /// [`estimate_tokens`] of `text`; always ≤ the requested budget.
    pub tokens: u32,
    /// Files rendered with their own entry.
    pub files_shown: u32,
    pub files_total: u32,
}

/// Cheap token estimate used for budgeting (≈ 4 bytes per token, rounded up).
pub fn estimate_tokens(s: &str) -> u32 {
    s.len().div_ceil(4) as u32
}

/// Max symbol lines per file at the top-level detail level.
const MAX_TOP_LINES: usize = 30;
/// Max lines per file at the members detail level.
const MAX_MEMBER_LINES: usize = 60;

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "this", "that", "from", "into", "fix", "add", "use", "make", "should",
    "when", "what", "where", "how", "why", "not", "are", "is", "in", "of", "to", "on", "it", "an", "be",
    "by", "or", "we", "can", "all", "new", "bug", "please", "code", "file", "files", "function",
];

impl CodeIndex {
    /// Compact project outline within `budget_tokens`, ranked by relevance to `focus`
    /// (free text: a task description, symbol names or paths), then by symbol
    /// centrality (how many other files mention a file's symbols), then by recency.
    pub fn repo_map(&self, budget_tokens: u32, focus: Option<&str>) -> RepoMap {
        let data = self.data();
        render(&data, budget_tokens, focus)
    }
}

struct Ranked<'a> {
    file: &'a FileEntry,
    score: f64,
}

fn render(data: &IndexData, budget: u32, focus: Option<&str>) -> RepoMap {
    let files_total = data.files.len() as u32;
    let empty = RepoMap { text: String::new(), tokens: 0, files_shown: 0, files_total };
    let header = format!(
        "# Repo map: {} files, {} symbols{}\n",
        data.files.len(),
        data.symbols,
        match focus.map(str::trim).filter(|f| !f.is_empty()) {
            Some(f) => format!(" (focus: {})", truncate_chars(f, 80)),
            None => String::new(),
        }
    );
    let header_t = estimate_tokens(&header);
    if header_t > budget {
        return empty;
    }
    let mut remaining = budget - header_t;

    // ── tree ──
    let tree = if budget >= 200 { render_tree(data, (budget as f64 * 0.15) as u32) } else { String::new() };
    let tree_t = estimate_tokens(&tree);
    let tree = if tree_t <= remaining {
        remaining -= tree_t;
        tree
    } else {
        String::new()
    };

    // ── rank ──
    let derived = data.derived();
    let terms = focus.map(focus_terms).unwrap_or_default();
    let focus_path = focus.map(str::trim).filter(|f| f.contains('/') || f.contains('.'));
    let mut by_mtime: Vec<(u64, usize)> =
        data.files.iter().enumerate().map(|(i, f)| (f.mtime_ns, i)).collect();
    by_mtime.sort_unstable();
    let n = by_mtime.len().max(1) as f64;
    let mut recency = vec![0f64; data.files.len()];
    for (rank, (_, i)) in by_mtime.iter().enumerate() {
        recency[*i] = (rank as f64 + 1.0) / n;
    }
    let mut ranked: Vec<Ranked<'_>> = data
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let focus_score = if terms.is_empty() && focus_path.is_none() {
                0.0
            } else {
                focus_relevance(f, &terms, focus_path)
            };
            let centrality = centrality(f, derived);
            let has_syms = if f.symbols.iter().any(is_map_top) { 5.0 } else { 0.0 };
            Ranked { file: f, score: focus_score * 100.0 + centrality + recency[i] * 2.0 + has_syms }
        })
        .collect();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.file.path.cmp(&b.file.path)));

    // ── allocate ──
    // Reserve room for the "more files" footer.
    let footer_reserve = 12u32;
    let mut avail = remaining.saturating_sub(footer_reserve);
    let mut chosen: Vec<(usize, u8, String)> = Vec::new(); // (rank idx, level, block)
    for (ri, r) in ranked.iter().enumerate() {
        let has = r.file.symbols.iter().any(is_map_top);
        let mut block = if has { render_file(r.file, 1) } else { render_file(r.file, 0) };
        let mut level = if has { 1 } else { 0 };
        let mut t = estimate_tokens(&block);
        if t > avail && level == 1 {
            block = render_file(r.file, 0);
            level = 0;
            t = estimate_tokens(&block);
        }
        if t > avail {
            if avail < 8 {
                break;
            }
            continue;
        }
        avail -= t;
        chosen.push((ri, level, block));
    }
    // Upgrade the best files to show members (methods) when budget remains.
    for (ri, level, block) in chosen.iter_mut() {
        if *level != 1 {
            continue;
        }
        let f = ranked[*ri].file;
        if !f.symbols.iter().any(is_map_member) {
            continue;
        }
        let richer = render_file(f, 2);
        let (old_t, new_t) = (estimate_tokens(block), estimate_tokens(&richer));
        if new_t > old_t && new_t - old_t <= avail {
            avail -= new_t - old_t;
            *block = richer;
            *level = 2;
        }
    }

    let mut text = header;
    text.push_str(&tree);
    for (_, _, block) in &chosen {
        text.push_str(block);
    }
    let hidden = data.files.len() - chosen.len();
    if hidden > 0 {
        let footer = format!("… {hidden} more files not shown\n");
        if estimate_tokens(&text) + estimate_tokens(&footer) <= budget {
            text.push_str(&footer);
        }
    }
    // Safety net: never exceed the budget.
    while estimate_tokens(&text) > budget {
        let cut = text[..text.len().saturating_sub(1)].rfind('\n').map_or(0, |i| i + 1);
        text.truncate(cut);
        if text.is_empty() {
            break;
        }
    }
    let tokens = estimate_tokens(&text);
    RepoMap { text, tokens, files_shown: chosen.len() as u32, files_total }
}

/// Symbols shown at level 1 (file API surface).
fn is_map_top(s: &Symbol) -> bool {
    // `mod foo;` / namespaces add little; their contents are listed under their own files.
    s.depth == 0 && !s.local && !matches!(s.kind, SymbolKind::Field | SymbolKind::Module)
}

/// Symbols added at level 2 (members of types/impls).
fn is_map_member(s: &Symbol) -> bool {
    s.depth == 1
        && !s.local
        && matches!(
            s.kind,
            SymbolKind::Method | SymbolKind::Function | SymbolKind::Type | SymbolKind::Constant | SymbolKind::Macro
        )
}

/// Level 0: path only. Level 1: + top-level signatures. Level 2: + members.
fn render_file(f: &FileEntry, level: u8) -> String {
    let n_syms = f.symbols.iter().filter(|s| is_map_top(s) || is_map_member(s)).count();
    if level == 0 {
        return if n_syms > 0 { format!("{} ({} symbols)\n", f.path, n_syms) } else { format!("{}\n", f.path) };
    }
    let mut out = format!("{}:\n", f.path);
    let cap = if level >= 2 { MAX_MEMBER_LINES } else { MAX_TOP_LINES };
    let mut lines = 0usize;
    let mut omitted = 0usize;
    let mut last_header: Option<&str> = None;
    for s in &f.symbols {
        let top = is_map_top(s);
        let member = level >= 2 && is_map_member(s);
        if !top && !member {
            continue;
        }
        if lines >= cap {
            omitted += 1;
            continue;
        }
        if top {
            last_header = None;
            out.push_str("  ");
        } else {
            if s.header
                && let Some(scope) = s.scope.as_deref()
                    && last_header != Some(scope) {
                        out.push_str("  ");
                        out.push_str(scope);
                        out.push_str(":\n");
                        last_header = Some(scope);
                        lines += 1;
                    }
            out.push_str("    ");
        }
        out.push_str(&s.signature);
        out.push('\n');
        lines += 1;
    }
    if omitted > 0 {
        out.push_str(&format!("  … +{omitted} more\n"));
    }
    out
}

fn render_tree(data: &IndexData, budget: u32) -> String {
    const MAX_DEPTH: usize = 3;
    const MAX_CHILDREN: usize = 8;
    // dir path components → recursive file count
    let mut counts: HashMap<Vec<&str>, u32> = HashMap::new();
    for f in &data.files {
        let comps: Vec<&str> = f.path.split('/').collect();
        for d in 1..comps.len().min(MAX_DEPTH + 1) {
            *counts.entry(comps[..d].to_vec()).or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return String::new();
    }
    let mut cands: Vec<(Vec<&str>, u32)> = counts.into_iter().collect();
    // Shallow first, then biggest first.
    cands.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then(b.1.cmp(&a.1)).then(a.0.cmp(&b.0)));
    let title = "Directories (file counts):\n";
    let mut used = estimate_tokens(title) + 1;
    let mut included: HashMap<Vec<&str>, u32> = HashMap::new();
    let mut children: HashMap<Vec<&str>, (usize, u32)> = HashMap::new(); // parent → (shown, omitted)
    for (comps, count) in cands {
        let parent = comps[..comps.len() - 1].to_vec();
        if !parent.is_empty() && !included.contains_key(&parent) {
            continue;
        }
        let entry = children.entry(parent).or_insert((0, 0));
        let line_len = 2 * (comps.len() - 1) + comps.last().map_or(0, |c| c.len()) + 6 + digits(count);
        let t = (line_len as u32).div_ceil(4);
        if (comps.len() > 1 && entry.0 >= MAX_CHILDREN) || used + t + 6 > budget {
            if entry.1 == 0 {
                used += 6; // reserve the "… +N more" line
            }
            entry.1 += 1;
            continue;
        }
        entry.0 += 1;
        used += t;
        included.insert(comps, count);
    }
    if included.is_empty() {
        return String::new();
    }
    // Lines keyed by sort path; the "more" line sorts after its siblings.
    let mut lines: Vec<(Vec<&str>, String)> = included
        .iter()
        .map(|(comps, count)| {
            let line = format!("{}{}/ ({count})\n", "  ".repeat(comps.len() - 1), comps.last().copied().unwrap_or(""));
            (comps.clone(), line)
        })
        .collect();
    for (parent, (_, omitted)) in &children {
        if *omitted == 0 || (!parent.is_empty() && !included.contains_key(parent)) {
            continue;
        }
        let mut key = parent.clone();
        key.push("\u{10FFFF}");
        lines.push((key, format!("{}… +{omitted} more\n", "  ".repeat(parent.len()))));
    }
    lines.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from(title);
    for (_, l) in lines {
        out.push_str(&l);
    }
    out.push('\n');
    if estimate_tokens(&out) > budget { String::new() } else { out }
}

fn digits(n: u32) -> usize {
    n.to_string().len()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

/// Sum of log-damped reference counts of the file's top 10 symbols, where a reference
/// is another file mentioning the symbol's name.
fn centrality(f: &FileEntry, d: &Derived) -> f64 {
    let mut vals: Vec<f64> = f
        .symbols
        .iter()
        .filter(|s| (is_map_top(s) || is_map_member(s)) && s.name.len() >= 3)
        .map(|s| {
            let h = fnv1a(s.name.as_bytes());
            let df = d.df.get(&h).copied().unwrap_or(0);
            let others = df.saturating_sub(u32::from(f.mentions(h)));
            (1.0 + others as f64).ln()
        })
        .collect();
    vals.sort_by(|a, b| b.total_cmp(a));
    vals.iter().take(10).sum()
}

fn focus_terms(focus: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut push = |t: &str| {
        let t = t.to_lowercase();
        if t.len() >= 2 && !STOPWORDS.contains(&t.as_str()) && !terms.contains(&t) {
            terms.push(t);
        }
    };
    for tok in focus.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if tok.is_empty() {
            continue;
        }
        push(tok);
        if tok.contains('_') {
            for p in tok.split('_').filter(|p| p.len() >= 3) {
                push(p);
            }
        }
        // camelCase / PascalCase parts
        let mut part = String::new();
        let mut parts = Vec::new();
        for c in tok.chars() {
            if c.is_uppercase() && !part.is_empty() {
                parts.push(std::mem::take(&mut part));
            }
            if c != '_' {
                part.push(c);
            } else if !part.is_empty() {
                parts.push(std::mem::take(&mut part));
            }
        }
        if !part.is_empty() {
            parts.push(part);
        }
        if parts.len() > 1 {
            for p in parts.iter().filter(|p| p.len() >= 3) {
                push(p);
            }
        }
    }
    terms
}

fn focus_relevance(f: &FileEntry, terms: &[String], focus_path: Option<&str>) -> f64 {
    let path = f.path.to_lowercase();
    let file_name = path.rsplit('/').next().unwrap_or(&path);
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let mut score = 0.0;
    if let Some(fp) = focus_path {
        let fp = fp.trim_start_matches("./").to_lowercase();
        if path == fp || path.ends_with(&format!("/{fp}")) || fp.ends_with(&path) {
            score += 50.0;
        }
    }
    for t in terms {
        if stem == t {
            score += 6.0;
        } else if path.contains(t.as_str()) {
            score += 2.0;
        }
        let mut exact = false;
        let mut partial = 0usize;
        for s in &f.symbols {
            if s.local {
                continue;
            }
            if s.name.len() == t.len() && s.name.eq_ignore_ascii_case(t) {
                exact = true;
            } else if t.len() >= 4 && s.name.len() > t.len() && s.name.to_lowercase().contains(t.as_str()) {
                partial += 1;
            }
        }
        if exact {
            score += 5.0;
        }
        if partial > 0 {
            score += 1.0 + (partial.min(5) as f64) * 0.2;
        }
    }
    score
}
