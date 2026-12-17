//! The fuzzy matcher (nucleo) behind Malachite's searches: code symbols and
//! paths in this crate, memory records in `mlc-memory`. Queries are parsed and
//! matched the same way everywhere: one fuzzy atom per whitespace-separated
//! word, smart case, smart Unicode normalization.
//!
//! Nothing here is an index. A [`FuzzyQuery`] is built per query and scored
//! against haystacks the caller hands over at call time.

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// Parse a query the way every Malachite search does.
pub(crate) fn parse(q: &str) -> Pattern { Pattern::new(q, CaseMatching::Smart, Normalization::Smart, AtomKind::Fuzzy) }

/// Matcher settings for identifiers (symbol search): matches near the start win.
pub(crate) fn symbol_config() -> Config {
    let mut cfg = Config::DEFAULT;
    cfg.prefer_prefix = true;
    cfg
}

/// A parsed fuzzy query: one term (nucleo atom) per word.
#[derive(Debug)]
pub struct FuzzyQuery {
    pattern: Pattern,
    terms: Vec<String>,
}

impl FuzzyQuery {
    /// `None` for a query without any term (empty or whitespace).
    pub fn new(q: &str) -> Option<FuzzyQuery> {
        let pattern = parse(q.trim());
        if pattern.atoms.is_empty() {
            return None;
        }
        let terms = pattern.atoms.iter().map(|a| a.needle_text().to_string()).collect();
        Some(FuzzyQuery { pattern, terms })
    }

    /// The query's terms, as the matcher sees them (case-folded when the query is lowercase).
    pub fn terms(&self) -> &[String] { &self.terms }

    fn atoms(&self) -> &[Atom] { &self.pattern.atoms }
}

/// Reusable matcher state (allocation + configuration). Not `Sync`: use one per thread.
pub struct FuzzyMatcher {
    matcher: Matcher,
    buf: Vec<char>,
    indices: Vec<u32>,
}

impl Default for FuzzyMatcher {
    fn default() -> Self { Self::prose() }
}

impl FuzzyMatcher {
    /// For prose (titles, notes, tags): no preference for matches at the start.
    pub fn prose() -> FuzzyMatcher { FuzzyMatcher { matcher: Matcher::new(Config::DEFAULT), buf: Vec::new(), indices: Vec::new() } }

    /// For identifiers, as the symbol search scores them.
    pub fn symbols() -> FuzzyMatcher { FuzzyMatcher { matcher: Matcher::new(symbol_config()), buf: Vec::new(), indices: Vec::new() } }

    /// Score of the whole query: every term must match. Higher is better.
    pub fn score(&mut self, q: &FuzzyQuery, hay: &str) -> Option<u32> {
        q.pattern.score(Utf32Str::new(hay, &mut self.buf), &mut self.matcher)
    }

    /// Score of each term on its own (`None` where a term does not match).
    pub fn term_scores(&mut self, q: &FuzzyQuery, hay: &str) -> Vec<Option<u16>> {
        let hay = Utf32Str::new(hay, &mut self.buf);
        q.atoms().iter().map(|a| a.score(hay, &mut self.matcher)).collect()
    }

    /// Each term on its own: its score and the span of the haystack it
    /// matched (characters from its first to its last matched character), or
    /// `None` where it does not match. A span much longer than the term means
    /// its letters were picked from far apart (e.g. word initials).
    pub fn term_matches(&mut self, q: &FuzzyQuery, hay: &str) -> Vec<Option<(u16, u32)>> {
        let hay = Utf32Str::new(hay, &mut self.buf);
        q.atoms()
            .iter()
            .map(|a| {
                self.indices.clear();
                let score = a.indices(hay, &mut self.matcher, &mut self.indices)?;
                let lo = self.indices.iter().copied().min().unwrap_or(0);
                let hi = self.indices.iter().copied().max().unwrap_or(0);
                Some((score, hi - lo + 1))
            })
            .collect()
    }

    /// The best score each term can get: the term matched against itself.
    /// Divide [`Self::term_scores`] by it for a 0‥1 relevance.
    pub fn term_best(&mut self, q: &FuzzyQuery) -> Vec<u16> {
        q.atoms()
            .iter()
            .zip(&q.terms)
            .map(|(a, t)| a.score(Utf32Str::new(t, &mut self.buf), &mut self.matcher).unwrap_or(1).max(1))
            .collect()
    }

    /// Char index of the first character any term matched in `hay`.
    pub fn first_match(&mut self, q: &FuzzyQuery, hay: &str) -> Option<usize> {
        let hay = Utf32Str::new(hay, &mut self.buf);
        let mut first: Option<u32> = None;
        for a in q.atoms() {
            self.indices.clear();
            if a.indices(hay, &mut self.matcher, &mut self.indices).is_some() {
                let m = self.indices.iter().copied().min();
                first = match (first, m) {
                    (Some(f), Some(m)) => Some(f.min(m)),
                    (f, m) => f.or(m),
                };
            }
        }
        first.map(|i| i as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_scores_and_best() {
        let q = FuzzyQuery::new("  cache eviction ").unwrap();
        assert_eq!(q.terms(), ["cache", "eviction"]);
        assert!(FuzzyQuery::new("   ").is_none());
        let mut m = FuzzyMatcher::prose();
        let best = m.term_best(&q);
        let exact = m.term_scores(&q, "cache eviction");
        assert_eq!(exact.iter().map(|s| s.unwrap()).collect::<Vec<_>>(), best);
        let partial = m.term_scores(&q, "the cache is warm");
        assert!(partial[0].is_some() && partial[1].is_none());
        assert!(m.score(&q, "the cache is warm").is_none(), "every term must match");
        assert!(m.score(&q, "eviction of the cache").is_some());
        assert_eq!(m.first_match(&q, "xx cache"), Some(3));
        let spans = m.term_matches(&q, "a cache; every vice tion");
        assert_eq!(spans[0].map(|s| s.1), Some(5));
        assert!(spans[1].unwrap().1 > 8, "{spans:?}");
    }
}
