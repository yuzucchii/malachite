//! Fuzzy symbol and file search (nucleo-matcher) with ranking boosts.

use mlc_protocol::{SymbolHit, SymbolKind};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::extract::Symbol;
use crate::index::{CodeIndex, FileEntry, to_hit};

/// A fuzzy file-path match.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileHit {
    pub path: String,
    pub score: u32,
}

fn kind_boost(kind: SymbolKind) -> i64 {
    match kind {
        SymbolKind::Struct
        | SymbolKind::Class
        | SymbolKind::Trait
        | SymbolKind::Interface
        | SymbolKind::Enum
        | SymbolKind::Type => 40,
        SymbolKind::Function | SymbolKind::Method | SymbolKind::Macro => 35,
        SymbolKind::Module => 25,
        SymbolKind::Constant => 15,
        SymbolKind::Variable => 5,
        SymbolKind::Field | SymbolKind::Other => 0,
    }
}

fn is_test_path(p: &str) -> bool {
    p.contains("/tests/")
        || p.starts_with("tests/")
        || p.contains("/test/")
        || p.contains("_test.")
        || p.contains(".test.")
        || p.contains(".spec.")
        || p.rsplit('/').next().is_some_and(|f| f.starts_with("test_"))
}

struct Query {
    pattern: Pattern,
    /// Lowercased normalized query (for exact/prefix boosts).
    lower: String,
    raw: String,
    qualified: bool,
}

impl Query {
    fn new(q: &str) -> Option<Query> {
        let q = q.trim();
        if q.is_empty() {
            return None;
        }
        let qualified = q.contains("::") || (q.contains('.') && !q.starts_with('.'));
        let norm = if qualified { q.replace("::", ".").replace('.', "::") } else { q.to_string() };
        let pattern = Pattern::new(&norm, CaseMatching::Smart, Normalization::Smart, AtomKind::Fuzzy);
        if pattern.atoms.is_empty() {
            return None;
        }
        Some(Query { pattern, lower: norm.to_lowercase(), raw: norm, qualified })
    }

    fn score(&self, matcher: &mut Matcher, buf: &mut Vec<char>, qual_buf: &mut String, path: &str, s: &Symbol) -> Option<u32> {
        let hay: &str = if self.qualified {
            qual_buf.clear();
            if let Some(q) = &s.qual {
                qual_buf.push_str(q);
                qual_buf.push_str("::");
            }
            qual_buf.push_str(&s.name);
            qual_buf.as_str()
        } else {
            &s.name
        };
        let base = self.pattern.score(Utf32Str::new(hay, buf), matcher)? as i64;
        let mut score = base;
        let target: &str = if self.qualified { hay } else { &s.name };
        if target == self.raw {
            score += 400;
        } else if target.len() == self.lower.len() && target.eq_ignore_ascii_case(&self.lower) {
            score += 300;
        } else if starts_with_ci(target, &self.lower) {
            score += 150;
        } else if self.qualified && ends_with_ci(target, &self.lower) {
            score += 120;
        } else if contains_ci(target, &self.lower) {
            score += 50;
        }
        score += kind_boost(s.kind);
        if s.local {
            score -= 60;
        }
        if s.depth == 0 {
            score += 10;
        }
        score -= (s.name.len().saturating_sub(self.lower.len())).min(30) as i64;
        if is_test_path(path) {
            score -= 25;
        }
        Some(score.max(1) as u32)
    }
}

fn starts_with_ci(hay: &str, needle_lower: &str) -> bool {
    hay.len() >= needle_lower.len()
        && hay.is_char_boundary(needle_lower.len())
        && hay[..needle_lower.len()].eq_ignore_ascii_case(needle_lower)
}

fn ends_with_ci(hay: &str, needle_lower: &str) -> bool {
    hay.len() >= needle_lower.len() && {
        let start = hay.len() - needle_lower.len();
        hay.is_char_boundary(start) && hay[start..].eq_ignore_ascii_case(needle_lower)
    }
}

fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.len() > hay.len() {
        return false;
    }
    hay.to_ascii_lowercase().contains(needle_lower)
}

fn matcher_config() -> Config {
    let mut cfg = Config::DEFAULT;
    cfg.prefer_prefix = true;
    cfg
}

impl CodeIndex {
    /// Fuzzy search over symbol names (and `scope::name` when the query contains `::`
    /// or `.`), boosted for exact/prefix matches and definition kinds. Best first.
    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<SymbolHit> {
        let Some(q) = Query::new(query) else { return Vec::new() };
        let limit = if limit == 0 { 50 } else { limit };
        let data = self.data();
        let files: &[std::sync::Arc<FileEntry>] = &data.files;
        let mut hits: Vec<(u32, u32, u32)> = files
            .par_iter()
            .enumerate()
            .fold(
                || (Matcher::new(matcher_config()), Vec::new(), String::new(), Vec::new()),
                |(mut m, mut buf, mut qb, mut out), (fi, f)| {
                    for (si, s) in f.symbols.iter().enumerate() {
                        if let Some(score) = q.score(&mut m, &mut buf, &mut qb, &f.path, s) {
                            out.push((score, fi as u32, si as u32));
                        }
                    }
                    (m, buf, qb, out)
                },
            )
            .map(|(_, _, _, out)| out)
            .reduce(Vec::new, |mut a, mut b| {
                a.append(&mut b);
                a
            });
        let cmp = |a: &(u32, u32, u32), b: &(u32, u32, u32)| {
            b.0.cmp(&a.0).then_with(|| {
                let sa = &files[a.1 as usize].symbols[a.2 as usize];
                let sb = &files[b.1 as usize].symbols[b.2 as usize];
                sa.name.len().cmp(&sb.name.len()).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
            })
        };
        if hits.len() > limit {
            hits.select_nth_unstable_by(limit - 1, cmp);
            hits.truncate(limit);
        }
        hits.sort_unstable_by(cmp);
        hits.into_iter()
            .map(|(score, fi, si)| {
                let f = &files[fi as usize];
                to_hit(&f.path, &f.symbols[si as usize], score)
            })
            .collect()
    }

    /// Fuzzy search over indexed file paths. Best first.
    pub fn search_files(&self, query: &str, limit: usize) -> Vec<FileHit> {
        let query = query.trim();
        if query.is_empty() {
            return Vec::new();
        }
        let limit = if limit == 0 { 50 } else { limit };
        let pattern = Pattern::new(query, CaseMatching::Smart, Normalization::Smart, AtomKind::Fuzzy);
        let data = self.data();
        let lower = query.to_lowercase();
        let mut hits: Vec<(u32, usize)> = data
            .files
            .par_iter()
            .enumerate()
            .fold(
                || (Matcher::new(Config::DEFAULT.match_paths()), Vec::new(), Vec::new()),
                |(mut m, mut buf, mut out), (i, f)| {
                    if let Some(s) = pattern.score(Utf32Str::new(&f.path, &mut buf), &mut m) {
                        let file_name = f.path.rsplit('/').next().unwrap_or(&f.path);
                        let mut s = s as i64;
                        if file_name.eq_ignore_ascii_case(&lower) {
                            s += 200;
                        } else if starts_with_ci(file_name, &lower) {
                            s += 80;
                        }
                        s -= (f.path.len() / 8) as i64;
                        out.push((s.max(1) as u32, i));
                    }
                    (m, buf, out)
                },
            )
            .map(|(_, _, out)| out)
            .reduce(Vec::new, |mut a, mut b| {
                a.append(&mut b);
                a
            });
        hits.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        hits.truncate(limit);
        hits.into_iter().map(|(score, i)| FileHit { path: data.files[i].path.clone(), score }).collect()
    }
}
