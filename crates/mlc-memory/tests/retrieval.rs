//! The tests the spec asks for (docs/specs/memory-retrieval.md "TESTS"), plus
//! aliases, hints, near-misses, scope and the weights file.

use mlc_memory::retrieval::{MAX_LIMIT, MIN_QUERY_CHARS};
use mlc_memory::*;
use mlc_protocol::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;

fn rec(title: &str, body: &str, created_ms: Millis) -> MemoryRecord {
    MemoryRecord {
        id: MemoryId::new(),
        category: None,
        tier: MemoryTier::Searchable,
        kind: MemoryKind::Decision,
        title: title.into(),
        body: body.into(),
        tags: vec![],
        author: Author::Human,
        session: None,
        created_ms,
        changeset: None,
        pins: vec![],
        needs_review: false,
        derived_from: vec![],
        depends_on: vec![],
        messages: vec![],
    }
}

/// A source double that counts loads and remembers the scope it was asked for.
struct Source {
    records: Vec<MemoryRecord>,
    loads: Cell<u32>,
    scopes: RefCell<Vec<Option<CategoryId>>>,
}

impl Source {
    fn new(records: Vec<MemoryRecord>) -> Source { Source { records, loads: Cell::new(0), scopes: RefCell::new(vec![]) } }
}

impl MemorySource for Source {
    fn load(&self, category: Option<CategoryId>) -> Result<Vec<MemoryRecord>, SourceError> {
        self.loads.set(self.loads.get() + 1);
        self.scopes.borrow_mut().push(category);
        Ok(self.records.clone())
    }
}

/// A pin resolver double: fixed current versions, and a log of what was asked.
#[derive(Default)]
struct Pins {
    current: HashMap<String, PinState>,
    asked: RefCell<Vec<String>>,
}

impl PinResolver for Pins {
    fn current_version(&self, _: Option<CategoryId>, path: &str) -> PinState {
        self.asked.borrow_mut().push(path.to_string());
        self.current.get(path).cloned().unwrap_or(PinState::Unknown)
    }
}

fn req(queries: &[&str]) -> SearchRequest {
    SearchRequest { queries: queries.iter().map(|q| q.to_string()).collect(), ..Default::default() }
}

fn run(cfg: &Config, records: Vec<MemoryRecord>, r: &SearchRequest) -> MemorySearchResult {
    search(cfg, &Source::new(records), &NoPins, r, None).unwrap()
}

fn titles(g: &MemoryResultGroup) -> Vec<&str> { g.hits.iter().map(|h| h.title.as_str()).collect() }

// ─────────────────────────────── ranking ────────────────────────────────

/// current ← derived from ← ancestor (lexically weaker); distant (lexically
/// stronger) is linked to nothing.
fn ranking_graph() -> (Vec<MemoryRecord>, MemoryId) {
    let ancestor = rec("Backoff for retries in the sync client", "Policy notes: jittered backoff on retry when the daemon is busy.", 1);
    let distant = rec("Retry backoff policy", "Retry backoff policy for the export job.", 2);
    let mut current = rec("Sync client rewrite", "Rewrite of the sync loop.", 3);
    current.derived_from = vec![ancestor.id];
    let id = current.id;
    (vec![ancestor, distant, current], id)
}

#[test]
fn closer_ancestor_outranks_lexically_stronger_distant_record() {
    let (records, current) = ranking_graph();
    let cfg = Config::default();

    // Without a current record the graph signals are neutral: lexical order wins.
    let r = run(&cfg, records.clone(), &req(&["retry backoff policy"]));
    assert_eq!(titles(&r.groups[0])[0], "Retry backoff policy", "{r:#?}");
    let strong = r.groups[0].hits.iter().find(|h| h.title == "Retry backoff policy").unwrap().score;
    let weak = r.groups[0].hits.iter().find(|h| h.title.starts_with("Backoff")).unwrap().score;
    assert!(strong > weak, "the distant record is the lexically stronger one");

    // Working from `current`, its ancestor comes first.
    let mut q = req(&["retry backoff policy"]);
    q.current = Some(current);
    let r = run(&cfg, records, &q);
    assert_eq!(
        titles(&r.groups[0])[..2],
        ["Backoff for retries in the sync client", "Retry backoff policy"],
        "{r:#?}"
    );
}

#[test]
fn weights_file_overrides_the_constants() {
    let (records, current) = ranking_graph();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("weights.toml"), "proximity = 0.0\nancestry = 0.0\n").unwrap();
    let cfg = Config::load(dir.path());
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    let mut q = req(&["retry backoff policy"]);
    q.current = Some(current);
    let r = run(&cfg, records, &q);
    assert_eq!(titles(&r.groups[0])[0], "Retry backoff policy", "graph weights off: lexical order again");

    std::fs::write(dir.path().join("weights.toml"), "proximity = \"lots\"\n").unwrap();
    let cfg = Config::load(dir.path());
    let r = run(&cfg, vec![rec("anything", "", 1)], &req(&["anything"]));
    assert_eq!(r.warnings.len(), 1, "a broken weights file is reported with the results");
}

#[test]
fn scattered_letters_are_not_a_match() {
    let records = vec![
        rec("Carefully avoid computing hashes everywhere", "", 1),
        rec("The cache is warm", "", 2),
        rec("Notes", "When the store is busy, the read cache keeps the last page.", 3),
    ];
    let r = run(&Config::default(), records, &req(&["cache"]));
    let mut t = titles(&r.groups[0]);
    t.sort();
    assert_eq!(t, ["Notes", "The cache is warm"], "{r:#?}");
    assert_eq!(r.groups[0].hits[0].title, "The cache is warm", "title matches beat body matches");
}

// ───────────────────────────────── cap ──────────────────────────────────

#[test]
fn broad_query_returns_exactly_the_cap_and_a_narrow_hint() {
    let records: Vec<_> = (0..25).map(|i| rec(&format!("Cache note {i}"), "about the cache", i)).collect();
    let r = run(&Config::default(), records.clone(), &req(&["cache"]));
    let g = &r.groups[0];
    assert_eq!(g.hits.len(), DEFAULT_LIMIT);
    assert!(g.truncated);
    assert_eq!(g.omitted, 15);
    assert!(g.hint.as_deref().unwrap().contains("narrow the query"), "{:?}", g.hint);

    // A bigger limit is still capped; a smaller one is honoured.
    let mut q = req(&["cache"]);
    q.limit = 50;
    assert_eq!(run(&Config::default(), records.clone(), &q).groups[0].hits.len(), MAX_LIMIT);
    q.limit = 3;
    let g = &run(&Config::default(), records.clone(), &q).groups[0];
    assert_eq!((g.hits.len(), g.omitted), (3, 22));

    // Under the cap: no hint.
    let g = &run(&Config::default(), records[..4].to_vec(), &req(&["cache"])).groups[0];
    assert_eq!(g.hits.len(), 4);
    assert!(!g.truncated && g.hint.is_none());
}

#[test]
fn hits_carry_bounded_snippets_and_provenance() {
    let mut r = rec("Long one", &format!("{} the needle is here {}", "filler ".repeat(100), "tail ".repeat(100)), 7);
    r.changeset = Some(ChangesetId([3; 32]));
    r.author = Author::Agent(AgentId::new());
    r.needs_review = true;
    r.pins = vec![MemoryPin { path: "src/a.rs".into(), version: "v1".into() }];
    let res = run(&Config::default(), vec![r.clone()], &req(&["needle"]));
    let h = &res.groups[0].hits[0];
    assert_eq!(h.id, r.id);
    assert!(h.snippet.contains("needle") && h.snippet.chars().count() <= retrieval::SNIPPET_CHARS + 2, "{}", h.snippet);
    assert_eq!(h.provenance.changeset, r.changeset);
    assert_eq!(h.provenance.author, r.author);
    assert_eq!(h.provenance.pins, r.pins);
    assert!(h.needs_review && !h.stale && !h.low_confidence);
}

// ────────────────────────────── staleness ───────────────────────────────

#[test]
fn records_pinned_to_an_old_version_are_flagged_and_kept() {
    let pin = |path: &str, v: &str| MemoryPin { path: path.into(), version: v.into() };
    let mut old = rec("Parser decision old", "", 1);
    old.pins = vec![pin("src/parse.rs", "v1"), pin("src/lex.rs", "v7")];
    let mut fresh = rec("Parser decision fresh", "", 2);
    fresh.pins = vec![pin("src/lex.rs", "v7")];
    let mut gone = rec("Parser decision gone", "", 3);
    gone.pins = vec![pin("src/removed.rs", "v1")];
    let mut unknown = rec("Parser decision unknown", "", 4);
    unknown.pins = vec![pin("elsewhere.rs", "v1")];

    let pins = Pins {
        current: HashMap::from([
            ("src/parse.rs".to_string(), PinState::Current("v2".into())),
            ("src/lex.rs".to_string(), PinState::Current("v7".into())),
            ("src/removed.rs".to_string(), PinState::Missing),
        ]),
        ..Default::default()
    };
    let src = Source::new(vec![old.clone(), fresh, gone, unknown]);
    let r = search(&Config::default(), &src, &pins, &req(&["parser decision"]), None).unwrap();
    let by_title: HashMap<&str, &MemoryHit> = r.groups[0].hits.iter().map(|h| (h.title.as_str(), h)).collect();
    assert_eq!(by_title.len(), 4, "stale hits are never dropped");
    assert!(by_title["Parser decision old"].stale);
    assert_eq!(by_title["Parser decision old"].stale_paths, ["src/parse.rs"]);
    assert!(!by_title["Parser decision fresh"].stale);
    assert!(by_title["Parser decision gone"].stale, "a pinned path that disappeared is stale");
    assert!(!by_title["Parser decision unknown"].stale, "unknown is not flagged");
    let asked = pins.asked.borrow();
    assert_eq!(asked.iter().filter(|p| *p == "src/lex.rs").count(), 1, "each path is resolved once per call: {asked:?}");
}

// ──────────────────────────────── dedupe ────────────────────────────────

#[test]
fn a_session_gets_each_record_in_full_once() {
    let a = rec("Use WAL for the store", "write-ahead log", 1);
    let b = rec("Store readers are query only", "", 2);
    let src = Source::new(vec![a.clone(), b.clone()]);
    let cfg = Config::default();
    let mut session = Session::default();

    let r1 = search(&cfg, &src, &NoPins, &req(&["store"]), Some(&mut session)).unwrap();
    assert_eq!(r1.groups[0].hits.len(), 2);
    assert!(r1.groups[0].already_seen.is_empty());

    let r2 = search(&cfg, &src, &NoPins, &req(&["store"]), Some(&mut session)).unwrap();
    assert!(r2.groups[0].hits.is_empty(), "no full payload twice: {r2:#?}");
    let mut seen = r2.groups[0].already_seen.clone();
    seen.sort();
    let mut want = vec![a.id, b.id];
    want.sort();
    assert_eq!(seen, want, "repeats are listed by id");
    assert_eq!(session.seen().len(), 2);

    // Within one batch too: the second query does not resend what the first sent.
    let mut s2 = Session::default();
    let r = search(&cfg, &src, &NoPins, &req(&["WAL", "store"]), Some(&mut s2)).unwrap();
    assert_eq!(titles(&r.groups[0]), ["Use WAL for the store"]);
    assert_eq!(titles(&r.groups[1]), ["Store readers are query only"]);
    assert_eq!(r.groups[1].already_seen, [a.id]);

    // Without a session (UI, CLI) nothing is suppressed.
    let r3 = search(&cfg, &src, &NoPins, &req(&["store"]), None).unwrap();
    assert_eq!(r3.groups[0].hits.len(), 2);
}

// ──────────────────────────────── batch ─────────────────────────────────

#[test]
fn a_batch_returns_one_group_per_query_in_order() {
    let records = vec![
        rec("Merges premerge line edits", "conflict engine", 1),
        rec("Reasoning is never kept", "streamed, not persisted", 2),
        rec("Conflicts are picked by a human", "conflict resolution", 3),
    ];
    let src = Source::new(records);
    let r = search(&Config::default(), &src, &NoPins, &req(&["reasoning", "conflict"]), None).unwrap();
    assert_eq!(src.loads.get(), 1, "one load per call, not per query");
    assert_eq!(r.groups.len(), 2);
    assert_eq!(r.groups[0].query, "reasoning");
    assert_eq!(titles(&r.groups[0]), ["Reasoning is never kept"]);
    assert_eq!(r.groups[1].query, "conflict");
    let mut t = titles(&r.groups[1]);
    t.sort();
    assert_eq!(t, ["Conflicts are picked by a human", "Merges premerge line edits"]);

    let many: Vec<String> = (0..12).map(|i| format!("query {i}")).collect();
    let r = search(&Config::default(), &src, &NoPins, &SearchRequest { queries: many, ..Default::default() }, None).unwrap();
    assert_eq!(r.groups.len(), retrieval::MAX_QUERIES);
    assert!(r.hint.unwrap().contains("4 more were ignored"));
}

// ─────────────────────────── aliases & hints ────────────────────────────

#[test]
fn aliases_expand_queries_before_scoring() {
    let records = vec![rec("Garbage collection never blocks commits", "storage upkeep waits", 1)];
    let cfg = Config { aliases: AliasMap::from_pairs([("gc", vec!["garbage collection"])]), ..Default::default() };
    let r = run(&cfg, records.clone(), &req(&["gc"]));
    let g = &r.groups[0];
    assert_eq!(g.expanded, ["garbage collection"]);
    assert_eq!(titles(g), ["Garbage collection never blocks commits"], "{g:#?}");
    assert!(!g.hits[0].low_confidence);

    // Inside a longer query, per word.
    let r = run(&cfg, records.clone(), &req(&["gc blocks"]));
    assert_eq!(r.groups[0].expanded, ["garbage collection blocks"]);
    assert_eq!(r.groups[0].hits.len(), 1);

    // Without the alias, `gc` is too short to search at all.
    let r = run(&Config::default(), records, &req(&["gc"]));
    assert!(r.groups[0].hits.is_empty());
    assert!(r.groups[0].hint.as_deref().unwrap().contains("too short"));
}

#[test]
fn empty_and_short_queries_get_a_hint_not_a_dump() {
    let records: Vec<_> = (0..30).map(|i| rec(&format!("record {i}"), "", i)).collect();
    let src = Source::new(records);
    let r = search(&Config::default(), &src, &NoPins, &req(&[]), None).unwrap();
    assert!(r.groups.is_empty() && r.hint.as_deref().unwrap().contains("No query"));
    let r = search(&Config::default(), &src, &NoPins, &req(&["  "]), None).unwrap();
    assert!(r.hint.is_some());
    let short = "r".repeat(MIN_QUERY_CHARS - 1);
    let r = search(&Config::default(), &src, &NoPins, &req(&[&short, ""]), None).unwrap();
    assert_eq!(r.groups.len(), 2);
    assert!(r.groups.iter().all(|g| g.hits.is_empty() && g.hint.is_some()));
    assert_eq!(src.loads.get(), 0, "nothing loaded for queries that cannot be searched");

    // A short query next to a good one: the good one is searched.
    let r = search(&Config::default(), &src, &NoPins, &req(&["r", "record 7"]), None).unwrap();
    assert!(r.groups[0].hits.is_empty() && r.groups[0].hint.is_some());
    assert_eq!(r.groups[1].hits[0].title, "record 7");
}

#[test]
fn no_hits_returns_low_confidence_near_misses_and_alias_suggestions() {
    let records = vec![
        rec("Sandbox profile for claude", "Seatbelt writes only to the workdir", 1),
        rec("Unrelated note", "nothing here", 2),
    ];
    let cfg = Config { aliases: AliasMap::from_pairs([("seatbelt", vec!["sandbox"])]), ..Default::default() };
    // `quarantine` matches nothing; `sandbox` matches one record: a near-miss.
    let r = run(&cfg, records.clone(), &req(&["sandbox quarantine"]));
    let g = &r.groups[0];
    assert!(!g.hits.is_empty(), "{g:#?}");
    assert!(g.hits.iter().all(|h| h.low_confidence));
    assert_eq!(g.hits[0].title, "Sandbox profile for claude");
    assert!(g.hint.as_deref().unwrap().contains("confidently"), "{:?}", g.hint);
    assert!(g.suggestions.contains(&"seatbelt".to_string()), "{:?}", g.suggestions);

    // Nothing at all: a hint pointing at the alias file.
    let r = run(&Config::default(), records, &req(&["zzzzqqq"]));
    let g = &r.groups[0];
    assert!(g.hits.is_empty());
    assert!(g.hint.as_deref().unwrap().contains("aliases.toml"), "{:?}", g.hint);
}

#[test]
fn unindexed_records_are_never_matched_and_scope_is_passed_through() {
    let mut hidden = rec("Full transcript of the session", "search me", 1);
    hidden.tier = MemoryTier::Unindexed;
    let visible = rec("Session summary", "search me", 2);
    let src = Source::new(vec![hidden, visible]);
    let cat = CategoryId::new();
    let q = SearchRequest { category: Some(cat), queries: vec!["search me".into()], ..Default::default() };
    let r = search(&Config::default(), &src, &NoPins, &q, None).unwrap();
    assert_eq!(titles(&r.groups[0]), ["Session summary"]);
    assert_eq!(*src.scopes.borrow(), [Some(cat)], "the source is asked for category + global");
}

// ───────────────────────────── no-index guard ───────────────────────────

fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p.display().to_string());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn search_needs_no_index_and_scans_nothing_up_front() {
    let home = tempfile::tempdir().unwrap();
    let mem_dir = home.path().join("memory");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(mem_dir.join("aliases.toml"), "vcs = [\"version control\"]\n").unwrap();
    let before = files_under(home.path());

    let mut pinned_hit = rec("Version control at the edge", "git only at the edge", 1);
    pinned_hit.pins = vec![MemoryPin { path: "docs/hit.md".into(), version: "v1".into() }];
    let mut pinned_miss = rec("Unrelated decision", "about colours", 2);
    pinned_miss.pins = vec![MemoryPin { path: "docs/miss.md".into(), version: "v1".into() }];
    let src = Source::new(vec![pinned_hit, pinned_miss]);
    let pins = Pins::default();

    // Setting up touches nothing: no records, no pins.
    let cfg = Config::load(&mem_dir);
    let mut session = Session::default();
    assert_eq!(src.loads.get(), 0);
    assert!(pins.asked.borrow().is_empty());

    // The first query is the first time records are read; there is no warm-up.
    let r = search(&cfg, &src, &pins, &req(&["vcs"]), Some(&mut session)).unwrap();
    assert_eq!(r.groups[0].hits.len(), 1, "{r:#?}");
    assert_eq!(src.loads.get(), 1);
    // Only the returned hit's pins were looked up: no pre-scan of pinned files.
    assert_eq!(*pins.asked.borrow(), ["docs/hit.md"]);

    // Every call matches afresh (nothing cached between calls).
    let _ = search(&cfg, &src, &pins, &req(&["colours"]), None).unwrap();
    assert_eq!(src.loads.get(), 2);
    assert_eq!(*pins.asked.borrow(), ["docs/hit.md", "docs/miss.md"]);

    // Nothing was written: no index, cache or embedding file appeared.
    assert_eq!(files_under(home.path()), before);
}

// ───────────────────────── review fixes (B4) ─────────────────────────────

#[test]
fn capitalised_and_punctuated_queries_match_like_plain_ones() {
    let records = vec![
        rec("the database journal runs in wal mode", "", 1),
        rec("Readers", "the cache keeps the last page", 2),
    ];
    for q in ["database journal", "Database journal", "database, journal", "journal mode?", "`WAL` mode!", "Cache"] {
        let r = run(&Config::default(), records.clone(), &req(&[q]));
        let g = &r.groups[0];
        assert_eq!(g.hits.len(), 1, "`{q}`: {g:#?}");
        assert!(!g.hits[0].low_confidence, "`{q}` is a confident match: {g:#?}");
        assert!(g.hint.is_none(), "`{q}`: {:?}", g.hint);
    }
    // Punctuation alone is not a query.
    let r = run(&Config::default(), records, &req(&["?!,."]));
    assert!(r.groups[0].hits.is_empty() && r.groups[0].hint.as_deref().unwrap().contains("too short"));
}

#[test]
fn one_letter_words_do_not_count_toward_the_minimum() {
    let records: Vec<_> = (0..30).map(|i| rec(&format!("about records {i}"), "a body of text", i)).collect();
    let src = Source::new(records);
    let r = search(&Config::default(), &src, &NoPins, &req(&["a b o t"]), None).unwrap();
    let g = &r.groups[0];
    assert!(g.hits.is_empty(), "{g:#?}");
    assert!(g.hint.as_deref().unwrap().contains("too short"), "{:?}", g.hint);
    assert_eq!(src.loads.get(), 0);
    // One-letter words next to real ones are fine.
    let r = search(&Config::default(), &src, &NoPins, &req(&["records 7"]), None).unwrap();
    assert_eq!(r.groups[0].hits[0].title, "about records 7");
}

/// A pin resolver whose answers can change between calls.
struct MovingPins(RefCell<HashMap<String, PinState>>);

impl PinResolver for MovingPins {
    fn current_version(&self, _: Option<CategoryId>, path: &str) -> PinState {
        self.0.borrow().get(path).cloned().unwrap_or(PinState::Unknown)
    }
}

#[test]
fn a_record_that_goes_stale_after_it_was_sent_comes_back_flagged() {
    let mut r = rec("Parser keeps spans", "", 1);
    r.pins = vec![MemoryPin { path: "src/p.rs".into(), version: "v1".into() }];
    let src = Source::new(vec![r.clone()]);
    let pins = MovingPins(RefCell::new(HashMap::from([("src/p.rs".to_string(), PinState::Current("v1".into()))])));
    let cfg = Config::default();
    let mut session = Session::default();

    let g = search(&cfg, &src, &pins, &req(&["parser spans"]), Some(&mut session)).unwrap().groups.remove(0);
    assert_eq!(g.hits.len(), 1);
    assert!(!g.hits[0].stale);
    // Unchanged: a repeat, listed by id.
    let g = search(&cfg, &src, &pins, &req(&["parser spans"]), Some(&mut session)).unwrap().groups.remove(0);
    assert_eq!((g.hits.len(), g.already_seen.as_slice()), (0, [r.id].as_slice()));

    // The pinned file moves on: the record is sent again, flagged.
    pins.0.borrow_mut().insert("src/p.rs".into(), PinState::Current("v2".into()));
    let g = search(&cfg, &src, &pins, &req(&["parser spans"]), Some(&mut session)).unwrap().groups.remove(0);
    assert_eq!(g.hits.len(), 1, "a record that went stale is not a silent repeat: {g:#?}");
    assert!(g.hits[0].stale && g.hits[0].stale_paths == ["src/p.rs"]);
    assert!(g.already_seen.is_empty());
    // Once the agent knows, it is a repeat again.
    let g = search(&cfg, &src, &pins, &req(&["parser spans"]), Some(&mut session)).unwrap().groups.remove(0);
    assert_eq!((g.hits.len(), g.already_seen.as_slice()), (0, [r.id].as_slice()));

    // A record noted without a staleness (written or fetched by the agent) that reads stale is sent flagged.
    let mut s2 = Session::default();
    s2.note(r.id);
    let g = search(&cfg, &src, &pins, &req(&["parser spans"]), Some(&mut s2)).unwrap().groups.remove(0);
    assert!(g.hits.len() == 1 && g.hits[0].stale, "{g:#?}");
}

#[test]
fn already_seen_is_capped() {
    let records: Vec<_> = (0..25).map(|i| rec(&format!("Cache note {i}"), "about the cache", i)).collect();
    let mut session = Session::default();
    for r in &records {
        session.note(r.id);
    }
    let src = Source::new(records);
    let g = search(&Config::default(), &src, &NoPins, &req(&["cache"]), Some(&mut session)).unwrap().groups.remove(0);
    assert!(g.hits.is_empty());
    assert_eq!((g.already_seen.len(), g.already_seen_omitted), (DEFAULT_LIMIT, 15), "{g:#?}");
    let mut q = req(&["cache"]);
    q.limit = 3;
    let g = search(&Config::default(), &src, &NoPins, &q, Some(&mut session)).unwrap().groups.remove(0);
    assert_eq!((g.already_seen.len(), g.already_seen_omitted), (3, 22));
}

#[test]
fn an_unindexed_current_record_keeps_the_graph_signals() {
    let (mut records, current) = ranking_graph();
    let cur = records.iter_mut().find(|r| r.id == current).unwrap();
    cur.tier = MemoryTier::Unindexed;
    let mut q = req(&["retry backoff policy"]);
    q.current = Some(current);
    let r = run(&Config::default(), records, &q);
    assert_eq!(titles(&r.groups[0]), ["Backoff for retries in the sync client", "Retry backoff policy"], "{r:#?}");

    // Links through an unindexed record still connect: a ← (unindexed) u ← current.
    let a = rec("Retry backoff in the sync client", "notes", 1);
    let distant = rec("Retry backoff policy", "", 2);
    let mut u = rec("Transcript pointer", "", 3);
    u.tier = MemoryTier::Unindexed;
    u.derived_from = vec![a.id];
    let mut cur = rec("Rewrite", "", 4);
    cur.derived_from = vec![u.id];
    let mut q = req(&["retry backoff"]);
    q.current = Some(cur.id);
    let r = run(&Config::default(), vec![a, distant, u, cur], &q);
    assert_eq!(r.groups[0].hits[0].title, "Retry backoff in the sync client", "{r:#?}");
}

#[test]
fn graph_signals_cannot_lift_a_weak_match_over_a_strong_one() {
    // The non-lexical weights together stay well under the lexical one.
    let w = Weights::default();
    assert!(w.proximity + w.ancestry + w.recency + w.fan <= w.lexical / 2.0, "{w:?}");

    // A direct ancestor that matches the query only weakly (letters spread
    // out, all in the body) does not beat an exact title match.
    let ancestor = rec("zzz", "re try, p o l i c y", 1);
    let exact = rec("Retry policy", "", 2);
    let mut current = rec("Sync client rewrite", "", 3);
    current.derived_from = vec![ancestor.id];
    let mut q = req(&["retry policy"]);
    q.current = Some(current.id);
    let records = vec![ancestor, exact, current];
    let r = run(&Config::default(), records.clone(), &q);
    assert_eq!(titles(&r.groups[0]), ["Retry policy", "zzz"], "{r:#?}");

    // With graph weights larger than half the lexical one, it would.
    let heavy = Weights { proximity: 0.5, recency: 0.15, fan: 0.15, ancestry: 0.3, ..Weights::default() };
    let r = run(&Config { weights: heavy, ..Default::default() }, records, &q);
    assert_eq!(titles(&r.groups[0]), ["zzz", "Retry policy"], "{r:#?}");
}

/// Current versions from a history that holds some changes and not others.
struct Landed {
    landed: Vec<ChangesetId>,
}

impl PinResolver for Landed {
    fn current_version(&self, _: Option<CategoryId>, _: &str) -> PinState { PinState::Current("main".into()) }
    fn includes(&self, _: Option<CategoryId>, change: ChangesetId) -> bool { self.landed.contains(&change) }
}

#[test]
fn a_record_written_on_a_change_not_yet_landed_is_not_stale() {
    let (landed, pending) = (ChangesetId([1; 32]), ChangesetId([2; 32]));
    let mut on_main = rec("Journal note on main", "", 1);
    on_main.changeset = Some(landed);
    on_main.pins = vec![MemoryPin { path: "src/db.rs".into(), version: "old".into() }];
    let mut on_branch = rec("Journal note on a branch", "", 2);
    on_branch.changeset = Some(pending);
    on_branch.pins = vec![MemoryPin { path: "src/db.rs".into(), version: "newer".into() }];
    let pins = Landed { landed: vec![landed] };
    let r = search(&Config::default(), &Source::new(vec![on_main, on_branch]), &pins, &req(&["journal note"]), None).unwrap();
    let stale: HashMap<&str, bool> = r.groups[0].hits.iter().map(|h| (h.title.as_str(), h.stale)).collect();
    assert!(stale["Journal note on main"], "older than main: stale");
    assert!(!stale["Journal note on a branch"], "newer than main, not older: not stale");
}
