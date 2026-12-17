//! Fuzzy-first, graph-aware retrieval over memory records.
//!
//! A search is: load the records of the scope (category + global tier) from a
//! caller-supplied [`MemorySource`], fuzzy-match every query against them with
//! the code search's matcher ([`mlc_index::fuzzy`]), rank the matches, and
//! return a small, triaged result set. There is no index, no embedding and no
//! file scan: matching runs over the rows at call time, and pin versions are
//! looked up only for the hits that are returned ([`PinResolver`]).
//!
//! Ranking is a weighted sum of signals in 0‥1 (weights below, overridable in
//! `$MLC_HOME/memory/weights.toml`). A signal that is unavailable for a record
//! (no current record, nothing to compare against) counts as [`NEUTRAL`]. The
//! non-lexical weights add up to half the lexical one: closeness to the current
//! record reorders comparable matches, but cannot lift a weak match over a
//! strong one.

use crate::config::Config;
use mlc_index::{FuzzyMatcher, FuzzyQuery};
use mlc_protocol::{
    CategoryId, ChangesetId, MemoryHit, MemoryId, MemoryProvenance, MemoryRecord, MemoryResultGroup, MemorySearchResult, MemoryTier,
};
use std::collections::{HashMap, HashSet, VecDeque};

// ─────────────────────────── ranking weights ────────────────────────────

/// Fuzzy relevance of the query (title and tags full weight, body discounted).
pub const W_LEXICAL: f32 = 1.0;
/// Graph closeness to the current record: `1 / (1 + hops)`, 0 when unreachable.
pub const W_PROXIMITY: f32 = 0.2;
/// Newer is higher: depth in the derivation chain and write time, relative to the other hits.
pub const W_RECENCY: f32 = 0.1;
/// Fan-in + fan-out (records linking to or from this one): hot spots rank higher.
pub const W_FAN: f32 = 0.05;
/// The hit is an ancestor (derived-from or depends-on, transitively) of the current record.
pub const W_ANCESTRY: f32 = 0.15;

/// Value of a signal that is unavailable for a record.
pub const NEUTRAL: f32 = 0.5;

// ───────────────────────────── thresholds ───────────────────────────────

/// Lexical relevance (0‥1) a record needs to be a hit.
pub const MIN_RELEVANCE: f32 = 0.5;
/// Lower bar for near-misses (only shown, low-confidence, when nothing is a hit).
pub const NEAR_MISS_RELEVANCE: f32 = 0.2;
/// A term scoring below this (relative to a perfect match) does not count as matched.
pub const TERM_FLOOR: f32 = 0.3;
/// Matches through an alias count this much.
pub const ALIAS_DISCOUNT: f32 = 0.9;
/// Matches in the body (not the title or tags) count this much.
pub const BODY_DISCOUNT: f32 = 0.85;

// ─────────────────────────────── limits ─────────────────────────────────

/// Hits per query when the caller gives no limit.
pub const DEFAULT_LIMIT: usize = 10;
/// Hard cap on hits per query. Past it the answer says "narrow your query"; there are no pages.
pub const MAX_LIMIT: usize = 10;
/// Near-misses per query (when nothing is a hit).
pub const NEAR_MISS_LIMIT: usize = 5;
/// Queries per call; the rest are ignored (with a hint).
pub const MAX_QUERIES: usize = 8;
/// A query needs this many characters in words of two or more characters,
/// after case and edge punctuation are dropped (unless it is an alias-map key).
pub const MIN_QUERY_CHARS: usize = 3;
/// Snippet length in characters (plus ellipses).
pub const SNIPPET_CHARS: usize = 160;
/// Characters of context kept before the first match in a snippet.
pub const SNIPPET_LEAD: usize = 40;
/// Titles in hits are cut to this many characters.
pub const TITLE_CHARS: usize = 120;
/// Graph distance is searched this far; farther counts as unreachable.
pub const MAX_HOPS: u32 = 6;
/// Fan signal: `degree / (degree + FAN_HALF)`.
pub const FAN_HALF: f32 = 3.0;
/// Query variants (original + alias expansions) per query.
pub const MAX_VARIANTS: usize = 8;

// ─────────────────────────────── seams ──────────────────────────────────

pub type SourceError = Box<dyn std::error::Error + Send + Sync>;

/// Where records come from: called once per search call, after the queries
/// were checked, never before (mlcd: the store's rows).
pub trait MemorySource {
    /// Records of `category`'s scope: its own plus the global tier
    /// (`None` = global only). Unindexed records may be included; they are skipped.
    fn load(&self, category: Option<CategoryId>) -> Result<Vec<MemoryRecord>, SourceError>;
}

impl<F> MemorySource for F
where
    F: Fn(Option<CategoryId>) -> Result<Vec<MemoryRecord>, SourceError>,
{
    fn load(&self, category: Option<CategoryId>) -> Result<Vec<MemoryRecord>, SourceError> { self(category) }
}

/// What a pinned path looks like now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinState {
    /// The path's current version.
    Current(String),
    /// The path no longer exists.
    Missing,
    /// Cannot tell (no project, history unavailable…): not flagged.
    Unknown,
}

/// "Current version of `path` in `category`". Asked only for the pins of
/// returned hits (mlcd: a lookup in the project's history).
pub trait PinResolver {
    fn current_version(&self, category: Option<CategoryId>, path: &str) -> PinState;

    /// Is `change` (the one a record was written on) part of the history the
    /// current versions come from? If not (mlcd: an agent's change not yet on
    /// `main`), the record's pins are newer than "current", not older, and it
    /// is not flagged stale. Asked once per change per call, for returned hits.
    fn includes(&self, _category: Option<CategoryId>, _change: ChangesetId) -> bool { true }
}

/// A resolver that knows nothing: no hit is ever flagged stale.
pub struct NoPins;

impl PinResolver for NoPins {
    fn current_version(&self, _: Option<CategoryId>, _: &str) -> PinState { PinState::Unknown }
}

/// Per-agent-session state: which records were already sent in full, and
/// which of their pinned paths were flagged stale when they were.
#[derive(Clone, Debug, Default)]
pub struct Session {
    seen: HashMap<MemoryId, Vec<String>>,
    order: Vec<MemoryId>,
}

impl Session {
    pub fn has_seen(&self, id: MemoryId) -> bool { self.seen.contains_key(&id) }

    /// Remember that `id` reached the caller in full (it wrote or fetched the
    /// record) without a staleness flag. Keeps what an earlier send recorded.
    pub fn note(&mut self, id: MemoryId) {
        if let std::collections::hash_map::Entry::Vacant(e) = self.seen.entry(id) {
            e.insert(Vec::new());
            self.order.push(id);
        }
    }

    /// Remember that `id` was sent in full, flagged stale for `stale_paths`.
    pub fn note_sent(&mut self, id: MemoryId, stale_paths: &[String]) {
        if self.seen.insert(id, stale_paths.to_vec()).is_none() {
            self.order.push(id);
        }
    }

    /// `id` was sent, but `stale_paths` names a path it was not flagged for
    /// then: the caller does not know the record is stale, so it is no repeat.
    fn went_stale(&self, id: MemoryId, stale_paths: &[String]) -> bool {
        self.seen.get(&id).is_some_and(|sent| stale_paths.iter().any(|p| !sent.contains(p)))
    }

    /// Records sent in full, in the order they were first sent.
    pub fn seen(&self) -> &[MemoryId] { &self.order }
}

/// One search call.
#[derive(Clone, Debug, Default)]
pub struct SearchRequest {
    /// Search the category's records plus the global tier (`None` = global only).
    pub category: Option<CategoryId>,
    /// One result group per query, in order.
    pub queries: Vec<String>,
    /// Hits per query (0 = [`DEFAULT_LIMIT`]; capped at [`MAX_LIMIT`]).
    pub limit: usize,
    /// The record the caller works from (graph signals); `None` = neutral.
    pub current: Option<MemoryId>,
}

// ─────────────────────────────── search ─────────────────────────────────

/// Run a search. `session`: already-sent records are listed by id only
/// (`already_seen`) and the returned ones are noted.
pub fn search(
    cfg: &Config,
    source: &dyn MemorySource,
    pins: &dyn PinResolver,
    req: &SearchRequest,
    mut session: Option<&mut Session>,
) -> Result<MemorySearchResult, SourceError> {
    let mut result = MemorySearchResult { warnings: cfg.warnings.clone(), ..Default::default() };
    let limit = if req.limit == 0 { DEFAULT_LIMIT } else { req.limit.min(MAX_LIMIT) };

    if req.queries.iter().all(|q| q.trim().is_empty()) {
        result.hint = Some(
            "No query given: pass `query` or `queries` (several specific queries in one call beat many small calls).".into(),
        );
        return Ok(result);
    }
    let taken = &req.queries[..req.queries.len().min(MAX_QUERIES)];
    if req.queries.len() > MAX_QUERIES {
        result.hint = Some(format!(
            "Only the first {MAX_QUERIES} queries were searched; {} more were ignored.",
            req.queries.len() - MAX_QUERIES
        ));
    }

    // Check every query before touching the records.
    let mut plans: Vec<Option<Vec<Variant>>> = Vec::with_capacity(taken.len());
    for q in taken {
        plans.push(plan(cfg, q));
    }
    if plans.iter().all(Option::is_none) {
        result.groups = taken.iter().map(|q| short_group(q)).collect();
        return Ok(result);
    }

    // Every record of the scope takes part in the graph (an unindexed record
    // can be the current one, or a link between two others); only searchable
    // ones are matched.
    let records: Vec<MemoryRecord> = source.load(req.category)?;
    let graph = Graph::new(&records, req.current);
    let mut matcher = FuzzyMatcher::prose();
    let mut pin_cache = PinCache::default();

    for (q, plan) in taken.iter().zip(plans) {
        let Some(variants) = plan else {
            result.groups.push(short_group(q));
            continue;
        };
        let group = search_one(cfg, &records, &graph, &mut matcher, q, &variants, limit, &mut session, &mut |rec| {
            staleness(pins, &mut pin_cache, rec)
        });
        result.groups.push(group);
    }
    Ok(result)
}

fn short_group(q: &str) -> MemoryResultGroup {
    let hint = if q.trim().is_empty() {
        "Empty query: say what you are looking for (a title word, a tag or a path).".to_string()
    } else {
        format!(
            "`{}` is too short to search: use at least {MIN_QUERY_CHARS} characters in words of two or more letters (a title word, a tag or a path), or batch several specific queries.",
            q.trim()
        )
    };
    MemoryResultGroup { query: q.to_string(), hint: Some(hint), ..Default::default() }
}

/// A query to match: the original or an alias expansion.
struct Variant {
    text: String,
    query: FuzzyQuery,
    discount: f32,
}

/// A query as it is matched: lowercase (the matcher's smart case would make
/// a capitalised word case-sensitive), single-spaced, each word stripped of
/// leading and trailing punctuation (`mode?`, `journal,`, `` `wal` ``). Inner
/// punctuation stays (`src/db.rs`, `sub-zero`). Words of punctuation only go.
pub(crate) fn clean_query(q: &str) -> String {
    q.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The variants of a query, or `None` if it is too short to search.
fn plan(cfg: &Config, q: &str) -> Option<Vec<Variant>> {
    let norm = crate::config::normalize(q);
    let clean = clean_query(q);
    // One-letter words match nearly anything: they don't make a query specific.
    let chars: usize = clean.split(' ').map(|w| w.chars().count()).filter(|n| *n >= 2).sum();
    let alias_key = cfg.aliases.contains_key(&norm) || cfg.aliases.contains_key(&clean);
    if (chars < MIN_QUERY_CHARS && !alias_key) || clean.is_empty() {
        return None;
    }
    let mut texts: Vec<(String, f32)> = vec![(clean.clone(), 1.0)];
    let push = |t: String, texts: &mut Vec<(String, f32)>| {
        if texts.len() < MAX_VARIANTS && !texts.iter().any(|(x, _)| x.eq_ignore_ascii_case(&t)) {
            texts.push((t, cfg.weights.alias_discount));
        }
    };
    if let Some(alts) = cfg.aliases.get(&norm).or_else(|| cfg.aliases.get(&clean)) {
        for a in alts {
            push(a.clone(), &mut texts);
        }
    }
    let words: Vec<&str> = clean.split(' ').collect();
    if words.len() > 1 {
        for (i, w) in words.iter().enumerate() {
            if let Some(alts) = cfg.aliases.get(w) {
                for a in alts {
                    let mut v = words.clone();
                    v[i] = a;
                    push(v.join(" "), &mut texts);
                }
            }
        }
    }
    let variants: Vec<Variant> = texts
        .into_iter()
        .filter_map(|(text, discount)| FuzzyQuery::new(&text).map(|query| Variant { text, query, discount }))
        .collect();
    (!variants.is_empty()).then_some(variants)
}

/// Lexical relevance of one record for one query.
#[derive(Clone, Copy, Default)]
struct Lexical {
    /// Every term matched: mean term relevance (discounted). 0 otherwise.
    full: f32,
    /// Terms that matched, averaged over all terms (for near-misses).
    partial: f32,
    /// Variant that scored best (for the snippet).
    variant: usize,
}

fn lexical(cfg: &Config, m: &mut FuzzyMatcher, variants: &[Variant], best: &[Vec<u16>], r: &MemoryRecord, tags: &str) -> Lexical {
    let w = &cfg.weights;
    let mut out = Lexical::default();
    for (vi, v) in variants.iter().enumerate() {
        let fields = [(r.title.as_str(), 1.0f32), (tags, 1.0), (r.body.as_str(), w.body_discount)];
        let n = v.query.terms().len();
        let mut terms = vec![0f32; n];
        for (text, weight) in fields {
            if text.is_empty() {
                continue;
            }
            for (i, hit) in m.term_matches(&v.query, text).into_iter().enumerate() {
                if let Some((score, span)) = hit {
                    // Letters picked from far apart (word initials across a
                    // sentence) are not a match in prose: scale by compactness.
                    let len = v.query.terms()[i].chars().count() as f32;
                    let compact = (len / span.max(1) as f32).min(1.0).sqrt();
                    let rel = (score as f32 / best[vi][i] as f32).min(1.0) * compact * weight;
                    terms[i] = terms[i].max(rel);
                }
            }
        }
        for t in &mut terms {
            if *t < TERM_FLOOR {
                *t = 0.0;
            }
        }
        let mean = terms.iter().sum::<f32>() / n.max(1) as f32 * v.discount;
        let full = if terms.iter().all(|t| *t > 0.0) { mean } else { 0.0 };
        if full > out.full || (full == out.full && mean > out.partial) {
            out = Lexical { full, partial: out.partial.max(mean), variant: vi };
        } else {
            out.partial = out.partial.max(mean);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn search_one(
    cfg: &Config,
    records: &[MemoryRecord],
    graph: &Graph,
    m: &mut FuzzyMatcher,
    q: &str,
    variants: &[Variant],
    limit: usize,
    session: &mut Option<&mut Session>,
    stale: &mut dyn FnMut(&MemoryRecord) -> Vec<String>,
) -> MemoryResultGroup {
    let w = &cfg.weights;
    let best: Vec<Vec<u16>> = variants.iter().map(|v| m.term_best(&v.query)).collect();
    let lex: Vec<Lexical> = records
        .iter()
        .map(|r| match r.tier {
            MemoryTier::Searchable => lexical(cfg, m, variants, &best, r, &r.tags.join(" ")),
            MemoryTier::Unindexed => Lexical::default(),
        })
        .collect();
    let searchable = |i: usize| records[i].tier == MemoryTier::Searchable;

    let mut group = MemoryResultGroup {
        query: q.to_string(),
        expanded: variants.iter().skip(1).map(|v| v.text.clone()).collect(),
        ..Default::default()
    };

    let mut matched: Vec<usize> = (0..records.len()).filter(|&i| searchable(i) && lex[i].full >= w.min_relevance).collect();
    let low_confidence = matched.is_empty();
    if low_confidence {
        matched = (0..records.len())
            .filter(|&i| searchable(i) && lex[i].full.max(lex[i].partial) >= w.near_miss_relevance)
            .collect();
    }
    let relevance = |i: usize| if low_confidence { lex[i].full.max(lex[i].partial) } else { lex[i].full };

    // Rank.
    let recency = graph.recency(records, &matched);
    let mut ranked: Vec<(f32, usize)> = matched
        .iter()
        .zip(recency)
        .map(|(&i, rec)| {
            let score = w.lexical * relevance(i)
                + w.proximity * graph.proximity(i)
                + w.recency * rec
                + w.fan * graph.fan(i)
                + w.ancestry * graph.ancestry(i);
            (score, i)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| records[b.1].created_ms.cmp(&records[a.1].created_ms))
            .then_with(|| records[a.1].id.cmp(&records[b.1].id))
    });

    // Already sent this session: ids only, and they leave room for new hits.
    // Unless the record went stale since it was sent: then the caller does
    // not know, and it is sent again with the flag (never a silent repeat).
    let mut fresh = Vec::with_capacity(ranked.len());
    let mut stale_of: HashMap<usize, Vec<String>> = HashMap::new();
    let mut seen = Vec::new();
    for (score, i) in ranked {
        match session.as_deref() {
            Some(s) if s.has_seen(records[i].id) => {
                let paths = stale(&records[i]);
                if s.went_stale(records[i].id, &paths) {
                    fresh.push((score, i));
                } else {
                    seen.push(records[i].id);
                }
                stale_of.insert(i, paths);
            }
            _ => fresh.push((score, i)),
        }
    }
    let cap = if low_confidence { limit.min(NEAR_MISS_LIMIT) } else { limit };
    group.already_seen_omitted = seen.len().saturating_sub(cap) as u32;
    seen.truncate(cap);
    group.already_seen = seen;
    if !low_confidence && fresh.len() > cap {
        group.truncated = true;
        group.omitted = (fresh.len() - cap) as u32;
        group.hint = Some(format!(
            "{} more records match `{}`: narrow the query (add a term, a tag or a path) instead of asking for more.",
            group.omitted,
            q.trim()
        ));
    }
    fresh.truncate(cap);

    for (score, i) in fresh {
        let r = &records[i];
        let stale_paths = stale_of.remove(&i).unwrap_or_else(|| stale(r));
        let snippet = snippet(m, &variants[lex[i].variant].query, &r.body);
        if let Some(s) = session.as_deref_mut() {
            s.note_sent(r.id, &stale_paths);
        }
        group.hits.push(MemoryHit {
            id: r.id,
            kind: r.kind,
            category: r.category,
            title: cut(&r.title, TITLE_CHARS),
            snippet,
            score: (score * 1000.0).round() / 1000.0,
            provenance: MemoryProvenance {
                author: r.author,
                created_ms: r.created_ms,
                changeset: r.changeset,
                pins: r.pins.clone(),
                session: r.session,
            },
            stale: !stale_paths.is_empty(),
            stale_paths,
            needs_review: r.needs_review,
            low_confidence,
        });
    }

    if low_confidence {
        group.suggestions = suggestions(cfg, m, q, variants);
        let mut hint = if group.hits.is_empty() && group.already_seen.is_empty() {
            format!("Nothing matches `{}`.", q.trim())
        } else {
            format!("Nothing matches `{}` confidently; the closest records are listed as low-confidence.", q.trim())
        };
        if !group.suggestions.is_empty() {
            hint.push_str(&format!(" Try: {}.", group.suggestions.join(", ")));
        } else if cfg.aliases.is_empty() {
            hint.push_str(" If the records use other words, add them to memory/aliases.toml.");
        }
        group.hint = Some(hint);
    }
    group
}

/// Alias-map entries whose key or alternates look like a query term (and were not used yet).
fn suggestions(cfg: &Config, m: &mut FuzzyMatcher, q: &str, variants: &[Variant]) -> Vec<String> {
    let used: HashSet<String> = variants.iter().map(|v| v.text.to_lowercase()).collect();
    let terms: Vec<FuzzyQuery> = clean_query(q).split(' ').filter_map(FuzzyQuery::new).collect();
    let mut out: Vec<String> = Vec::new();
    for (key, alts) in cfg.aliases.iter() {
        let close = |m: &mut FuzzyMatcher, text: &str| {
            terms.iter().any(|t| {
                let best = m.term_best(t);
                m.term_scores(t, text)
                    .into_iter()
                    .zip(best)
                    .all(|(s, b)| s.is_some_and(|s| s as f32 / b as f32 >= MIN_RELEVANCE))
            })
        };
        if close(m, key) || alts.iter().any(|a| close(m, a)) {
            for t in std::iter::once(key).chain(alts) {
                if !used.contains(t) && !out.contains(t) {
                    out.push(t.clone());
                }
            }
        }
        if out.len() >= 6 {
            out.truncate(6);
            break;
        }
    }
    out
}

/// Pin lookups of one call: each path and change is resolved once.
#[derive(Default)]
struct PinCache {
    versions: HashMap<(Option<CategoryId>, String), PinState>,
    changes: HashMap<(Option<CategoryId>, ChangesetId), bool>,
}

/// Paths of `r`'s pins that changed or disappeared since it was written.
/// None when the record was written on a change that current versions do
/// not include yet: its pins are newer than current, not older.
fn staleness(pins: &dyn PinResolver, cache: &mut PinCache, r: &MemoryRecord) -> Vec<String> {
    let mut out = Vec::new();
    if r.pins.is_empty() {
        return out;
    }
    if let Some(cs) = r.changeset
        && !*cache.changes.entry((r.category, cs)).or_insert_with(|| pins.includes(r.category, cs))
    {
        return out;
    }
    for p in &r.pins {
        let state = cache
            .versions
            .entry((r.category, p.path.clone()))
            .or_insert_with(|| pins.current_version(r.category, &p.path));
        let changed = match state {
            PinState::Current(v) => *v != p.version,
            PinState::Missing => true,
            PinState::Unknown => false,
        };
        if changed {
            out.push(p.path.clone());
        }
    }
    out
}

/// Bounded excerpt of `body` around the first match (whitespace collapsed).
fn snippet(m: &mut FuzzyMatcher, q: &FuzzyQuery, body: &str) -> String {
    let flat: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= SNIPPET_CHARS {
        return flat;
    }
    let first = m.first_match(q, &flat).unwrap_or(0);
    let mut start = first.saturating_sub(SNIPPET_LEAD).min(chars.len() - SNIPPET_CHARS);
    // Start at a word boundary when one is near.
    if start > 0
        && let Some(sp) = chars[start..(start + 15).min(first.max(start))].iter().position(|c| *c == ' ')
    {
        start += sp + 1;
    }
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let mut s = String::new();
    if start > 0 {
        s.push('…');
    }
    s.extend(&chars[start..end]);
    if end < chars.len() {
        s.push('…');
    }
    s
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

// ─────────────────────────────── graph ──────────────────────────────────

/// Links among the records of one call (built per call, never kept).
struct Graph {
    /// Hops from the current record (undirected), if it is in scope.
    dist: Option<Vec<Option<u32>>>,
    /// Ancestors of the current record (following links outward), if it is in scope.
    ancestors: Option<HashSet<usize>>,
    degree: Vec<u32>,
    depth: Vec<u32>,
}

impl Graph {
    fn new(records: &[MemoryRecord], current: Option<MemoryId>) -> Graph {
        let n = records.len();
        let at: HashMap<MemoryId, usize> = records.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
        let out: Vec<Vec<usize>> = records
            .iter()
            .map(|r| r.derived_from.iter().chain(&r.depends_on).filter_map(|id| at.get(id).copied()).collect())
            .collect();
        let parents: Vec<Vec<usize>> =
            records.iter().map(|r| r.derived_from.iter().filter_map(|id| at.get(id).copied()).collect()).collect();
        let mut degree = vec![0u32; n];
        let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, outs) in out.iter().enumerate() {
            for &j in outs {
                degree[i] += 1;
                degree[j] += 1;
                undirected[i].push(j);
                undirected[j].push(i);
            }
        }
        // Depth in the derived-from chain (memoized; a cycle, which the store
        // cannot produce, just stops the walk).
        let mut depth = vec![u32::MAX; n];
        for i in 0..n {
            depth_of(i, &parents, &mut depth);
        }
        let cur = current.and_then(|c| at.get(&c).copied());
        let dist = cur.map(|c| {
            let mut d = vec![None; n];
            d[c] = Some(0);
            let mut queue = VecDeque::from([c]);
            while let Some(i) = queue.pop_front() {
                let di = d[i].unwrap_or(0);
                if di >= MAX_HOPS {
                    continue;
                }
                for &j in &undirected[i] {
                    if d[j].is_none() {
                        d[j] = Some(di + 1);
                        queue.push_back(j);
                    }
                }
            }
            d
        });
        let ancestors = cur.map(|c| {
            let mut seen = HashSet::new();
            let mut stack = out[c].clone();
            while let Some(i) = stack.pop() {
                if i != c && seen.insert(i) {
                    stack.extend(&out[i]);
                }
            }
            seen
        });
        Graph { dist, ancestors, degree, depth }
    }

    fn proximity(&self, i: usize) -> f32 {
        match &self.dist {
            None => NEUTRAL,
            Some(d) => d[i].map_or(0.0, |h| 1.0 / (1.0 + h as f32)),
        }
    }

    fn ancestry(&self, i: usize) -> f32 {
        match &self.ancestors {
            None => NEUTRAL,
            Some(a) => {
                if a.contains(&i) {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }

    fn fan(&self, i: usize) -> f32 {
        let d = self.degree[i] as f32;
        d / (d + FAN_HALF)
    }

    /// Recency of each of `among`, relative to each other (depth and write time, half each).
    fn recency(&self, records: &[MemoryRecord], among: &[usize]) -> Vec<f32> {
        let norm = |vals: Vec<f64>| -> Vec<f32> {
            let (lo, hi) = vals.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            vals.iter().map(|v| if hi > lo { ((v - lo) / (hi - lo)) as f32 } else { NEUTRAL }).collect()
        };
        let depth = norm(among.iter().map(|&i| self.depth[i] as f64).collect());
        let time = norm(among.iter().map(|&i| records[i].created_ms as f64).collect());
        depth.into_iter().zip(time).map(|(d, t)| (d + t) / 2.0).collect()
    }
}

/// Depth of `i` in the derived-from chain. Iterative (long chains don't recurse).
fn depth_of(i: usize, parents: &[Vec<usize>], depth: &mut [u32]) -> u32 {
    if depth[i] != u32::MAX {
        return depth[i];
    }
    const VISITING: u32 = u32::MAX - 1;
    let mut stack = vec![(i, false)];
    while let Some((j, expanded)) = stack.pop() {
        if expanded {
            let d = parents[j].iter().map(|&p| if depth[p] >= VISITING { 0 } else { depth[p] + 1 }).max().unwrap_or(0);
            depth[j] = d;
            continue;
        }
        if depth[j] != u32::MAX {
            continue;
        }
        depth[j] = VISITING;
        stack.push((j, true));
        for &p in &parents[j] {
            if depth[p] == u32::MAX {
                stack.push((p, false));
            }
        }
    }
    depth[i]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_are_bounded_and_centered() {
        let mut m = FuzzyMatcher::prose();
        let body = format!("{} needle here {}", "lorem ipsum ".repeat(40), "dolor sit ".repeat(40));
        let q = FuzzyQuery::new("needle").unwrap();
        let s = snippet(&mut m, &q, &body);
        assert!(s.chars().count() <= SNIPPET_CHARS + 2, "{s}");
        assert!(s.contains("needle"), "{s}");
        assert!(s.starts_with('…') && s.ends_with('…'));
        assert_eq!(snippet(&mut m, &q, "short\n\nbody"), "short body");
    }

    #[test]
    fn depth_follows_derived_from() {
        let parents = vec![vec![], vec![0], vec![1], vec![0, 2]];
        let mut depth = vec![u32::MAX; 4];
        for i in 0..4 {
            depth_of(i, &parents, &mut depth);
        }
        assert_eq!(depth, [0, 1, 2, 3]);
        // a cycle terminates
        let parents = vec![vec![1], vec![0]];
        let mut depth = vec![u32::MAX; 2];
        depth_of(0, &parents, &mut depth);
        assert!(depth.iter().all(|d| *d < 10));
    }
}
