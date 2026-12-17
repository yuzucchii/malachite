//! Small, dependency-free fuzzy matcher for pickers (command palette, model
//! lists, …). Case-insensitive subsequence matching with bonuses for word
//! starts, consecutive runs and prefixes. Whitespace in the query is ignored.

/// A successful match: higher `score` is better; `positions` are byte offsets
/// of the matched chars in the candidate (ascending) — feed them to
/// [`crate::HighlightedLabel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub score: i64,
    pub positions: Vec<usize>,
}

const SCORE_MATCH: i64 = 16;
const BONUS_CONSECUTIVE: i64 = 36;
const BONUS_WORD_START: i64 = 24;
const BONUS_FIRST_CHAR: i64 = 32;
const BONUS_CASE: i64 = 1;
const PENALTY_GAP: i64 = 3;
const PENALTY_GAP_START: i64 = 6;
const PENALTY_LEADING: i64 = 2;
const MAX_LEADING_PENALTY: i64 = 12;
const NEG: i64 = i64::MIN / 4;

fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '/' | '\\' | '_' | '-' | '.' | ':' | '#' | '(' | ')' | '[' | ']' | ',' | '@')
}

/// Score `candidate` against `query`. Returns `None` when `query` (minus
/// whitespace) is not a case-insensitive subsequence of `candidate`.
/// An empty query matches everything with score 0.
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let q: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return Some(FuzzyMatch { score: 0, positions: Vec::new() });
    }
    let cand: Vec<(usize, char)> = candidate.char_indices().collect();
    let n = cand.len();
    let m = q.len();
    if m > n {
        return None;
    }
    let ql: Vec<char> = q.iter().map(|c| lower(*c)).collect();
    let cl: Vec<char> = cand.iter().map(|(_, c)| lower(*c)).collect();

    // Quick subsequence prefilter.
    {
        let mut qi = 0;
        for &c in &cl {
            if qi < m && c == ql[qi] {
                qi += 1;
            }
        }
        if qi < m {
            return None;
        }
    }

    // Per-position bonus.
    let bonus: Vec<i64> = (0..n)
        .map(|j| {
            let c = cand[j].1;
            if j == 0 {
                BONUS_FIRST_CHAR
            } else {
                let p = cand[j - 1].1;
                if is_separator(p) && !is_separator(c) {
                    BONUS_WORD_START
                } else if p.is_lowercase() && c.is_uppercase() {
                    BONUS_WORD_START - 4
                } else if !p.is_ascii_digit() && c.is_ascii_digit() {
                    BONUS_WORD_START / 2
                } else {
                    0
                }
            }
        })
        .collect();

    // dp[i][j]: best score with q[i] matched at cand[j]; back[i][j]: previous j.
    let mut dp = vec![NEG; m * n];
    let mut back = vec![usize::MAX; m * n];
    for j in 0..n {
        if cl[j] == ql[0] {
            let leading = (j as i64 * PENALTY_LEADING).min(MAX_LEADING_PENALTY);
            let case = if cand[j].1 == q[0] { BONUS_CASE } else { 0 };
            dp[j] = SCORE_MATCH + bonus[j] + case - leading;
        }
    }
    for i in 1..m {
        // running best of dp[i-1][k] + PENALTY_GAP * k over k <= j-2
        let mut run_best = NEG;
        let mut run_arg = usize::MAX;
        for j in 1..n {
            if j >= 2 {
                let k = j - 2;
                let prev = dp[(i - 1) * n + k];
                if prev > NEG {
                    let v = prev + PENALTY_GAP * k as i64;
                    if v > run_best {
                        run_best = v;
                        run_arg = k;
                    }
                }
            }
            if cl[j] != ql[i] {
                continue;
            }
            let base = SCORE_MATCH + bonus[j] + if cand[j].1 == q[i] { BONUS_CASE } else { 0 };
            let mut best = NEG;
            let mut arg = usize::MAX;
            let adj = dp[(i - 1) * n + j - 1];
            if adj > NEG {
                best = adj + BONUS_CONSECUTIVE;
                arg = j - 1;
            }
            if run_best > NEG {
                // gap = j - k - 1  => penalty = PENALTY_GAP*(j-1) - PENALTY_GAP*k
                let v = run_best - PENALTY_GAP * (j as i64 - 1) - PENALTY_GAP_START;
                if v > best {
                    best = v;
                    arg = run_arg;
                }
            }
            if best > NEG {
                dp[i * n + j] = base + best;
                back[i * n + j] = arg;
            }
        }
    }

    let last = (m - 1) * n;
    let (mut j, score) = (0..n)
        .filter(|&j| dp[last + j] > NEG)
        .map(|j| (j, dp[last + j]))
        .max_by_key(|&(j, s)| (s, std::cmp::Reverse(j)))?;
    let mut positions = vec![0; m];
    for i in (0..m).rev() {
        positions[i] = cand[j].0;
        if i > 0 {
            j = back[i * n + j];
        }
    }
    let mut score = score;
    let qs: String = ql.iter().collect();
    let cs: String = cl.iter().collect();
    if cs == qs {
        score += 1000;
    } else if cs.starts_with(&qs) {
        score += 200;
    }
    // Prefer shorter candidates slightly.
    score -= (n as i64 - m as i64).min(64) / 4;
    Some(FuzzyMatch { score, positions })
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Filter and rank `items` by `key`. Returns `(index, match)` sorted by score
/// descending (stable: equal scores keep input order). Empty query keeps all
/// items in their original order.
pub fn fuzzy_filter<T>(
    query: &str,
    items: &[T],
    key: impl Fn(&T) -> &str,
) -> Vec<(usize, FuzzyMatch)> {
    let mut out: Vec<(usize, FuzzyMatch)> = items
        .iter()
        .enumerate()
        .filter_map(|(ix, item)| fuzzy_match(query, key(item)).map(|m| (ix, m)))
        .collect();
    out.sort_by(|a, b| b.1.score.cmp(&a.1.score).then(a.0.cmp(&b.0)));
    out
}

/// Convenience: filter plain strings, returning indices in ranked order.
pub fn fuzzy_filter_strs<S: AsRef<str>>(query: &str, items: &[S]) -> Vec<usize> {
    fuzzy_filter(query, items, |s| s.as_ref()).into_iter().map(|(ix, _)| ix).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence_required() {
        assert!(fuzzy_match("abc", "a_b_c").is_some());
        assert!(fuzzy_match("abd", "abc").is_none());
        assert!(fuzzy_match("ABC", "xaxbxc").is_some());
        assert!(fuzzy_match("toolong", "short").is_none());
    }

    #[test]
    fn empty_query_matches_all() {
        let m = fuzzy_match("  ", "anything").unwrap();
        assert_eq!(m.score, 0);
        assert!(m.positions.is_empty());
        assert_eq!(fuzzy_filter_strs("", &["b", "a"]), vec![0, 1]);
    }

    #[test]
    fn positions_are_byte_offsets() {
        let m = fuzzy_match("éb", "aébc").unwrap();
        assert_eq!(m.positions, vec![1, 3]);
    }

    #[test]
    fn prefers_word_starts_and_consecutive() {
        let m = fuzzy_match("gen", "general").unwrap();
        assert_eq!(m.positions, vec![0, 1, 2]);
        // "fb" should pick the word start 'b' in foo_bar over the inner 'b'.
        let m = fuzzy_match("fb", "fabfoo_bar").unwrap();
        assert_eq!(m.positions, vec![0, 7]);
    }

    #[test]
    fn ranking() {
        let items = ["mlc/#random", "mlc/#general", "other/#gen-chat", "g-e-n"];
        let ranked = fuzzy_filter_strs("gen", &items);
        assert_eq!(ranked[0], 1, "{ranked:?}");
        assert!(ranked.contains(&2));
        assert!(ranked.contains(&3));
        assert!(!ranked.contains(&0));
        // exact match wins
        let ranked = fuzzy_filter_strs("main", &["domain", "main", "maintenance"]);
        assert_eq!(ranked[0], 1);
        assert_eq!(ranked[1], 2);
    }

    #[test]
    fn camel_case_bonus() {
        let a = fuzzy_match("cp", "CommandPalette").unwrap();
        assert_eq!(a.positions, vec![0, 7]);
    }
}
