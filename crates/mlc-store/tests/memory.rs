//! Memory records: schema migration, round trips, search scope, links, review flag, cascades.

use mlc_protocol::*;
use mlc_store::{SCHEMA_VERSION, Store};
use std::path::PathBuf;

fn tmp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("malachite.db")).unwrap();
    (dir, store)
}

fn category(store: &Store, name: &str) -> CategoryId {
    let c = Category { id: CategoryId::new(), name: name.into(), root: PathBuf::from(format!("/src/{name}")), position: 0, created_ms: 1 };
    store.insert_category(&c).unwrap();
    c.id
}

fn record(category: Option<CategoryId>, title: &str, created_ms: Millis) -> MemoryRecord {
    MemoryRecord {
        id: MemoryId::new(),
        category,
        tier: MemoryTier::Searchable,
        kind: MemoryKind::Decision,
        title: title.into(),
        body: format!("{title} body"),
        tags: vec!["t1".into(), "t2".into()],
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

#[test]
fn migrates_a_version_1_database() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.db");
    let cat;
    {
        let store = Store::open(&p).unwrap();
        cat = category(&store, "old");
    }
    // Turn it back into a version 1 database (as shipped before memory, agent
    // activity and channel icons).
    {
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch("ALTER TABLE channels DROP COLUMN icon_color; ALTER TABLE channels DROP COLUMN icon; ALTER TABLE agents DROP COLUMN last_active_ms; DROP TABLE memory_messages; DROP TABLE memory_edges; DROP TABLE memory_pins; DROP TABLE memory_records; PRAGMA user_version = 1;")
            .unwrap();
    }
    let store = Store::open(&p).unwrap();
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    const { assert!(SCHEMA_VERSION >= 2) };
    assert_eq!(store.get_category(cat).unwrap().unwrap().name, "old", "existing data survives");
    let r = record(Some(cat), "after migration", 5);
    store.insert_memory(&r).unwrap();
    assert_eq!(store.get_memory(r.id).unwrap().unwrap(), r);
}

#[test]
fn round_trip_with_pins_links_and_provenance() {
    let (_d, store) = tmp_store();
    let cat = category(&store, "p");
    let a = record(Some(cat), "a", 1);
    let b = record(None, "b", 2);
    store.insert_memory(&a).unwrap();
    store.insert_memory(&b).unwrap();
    let mut c = record(Some(cat), "c", 3);
    c.kind = MemoryKind::Session;
    c.tier = MemoryTier::Unindexed;
    c.author = Author::Agent(AgentId::new());
    c.session = Some(Room::channel(ChannelId::new()));
    c.changeset = Some(ChangesetId([9; 32]));
    c.needs_review = true;
    c.pins = vec![
        MemoryPin { path: "z.rs".into(), version: "v2".into() },
        MemoryPin { path: "a.rs".into(), version: "v1".into() },
    ];
    c.derived_from = vec![b.id, a.id];
    c.depends_on = vec![a.id];
    c.messages = vec![MessageId::new(), MessageId::new()];
    store.insert_memory(&c).unwrap();
    let got = store.get_memory(c.id).unwrap().unwrap();
    assert_eq!(got, c, "pins, links and messages keep their order");
    assert_eq!(store.get_memory(MemoryId::new()).unwrap(), None);
    // ids are unique
    assert!(store.insert_memory(&a).unwrap_err().is_constraint());
}

#[test]
fn scope_is_category_plus_global() {
    let (_d, store) = tmp_store();
    let mine = category(&store, "mine");
    let other = category(&store, "other");
    let r_mine = record(Some(mine), "mine", 3);
    let r_global = record(None, "global", 1);
    let r_other = record(Some(other), "other", 2);
    let mut r_unindexed = record(Some(mine), "transcript note", 4);
    r_unindexed.tier = MemoryTier::Unindexed;
    for r in [&r_mine, &r_global, &r_other, &r_unindexed] {
        store.insert_memory(r).unwrap();
    }
    let titles = |v: Vec<MemoryRecord>| v.into_iter().map(|r| r.title).collect::<Vec<_>>();
    assert_eq!(titles(store.memory_scope(Some(mine), None).unwrap()), ["global", "mine", "transcript note"]);
    assert_eq!(titles(store.memory_scope(Some(mine), Some(MemoryTier::Searchable)).unwrap()), ["global", "mine"]);
    assert_eq!(titles(store.memory_scope(Some(other), Some(MemoryTier::Searchable)).unwrap()), ["global", "other"]);
    assert_eq!(titles(store.memory_scope(None, None).unwrap()), ["global"]);
}

#[test]
fn links_must_exist_and_not_loop() {
    let (_d, store) = tmp_store();
    let mut r = record(None, "dangling", 1);
    r.derived_from = vec![MemoryId::new()];
    assert!(store.insert_memory(&r).unwrap_err().is_constraint());
    assert_eq!(store.get_memory(r.id).unwrap(), None, "nothing half-written");
    let mut s = record(None, "self", 1);
    s.depends_on = vec![s.id];
    assert!(store.insert_memory(&s).unwrap_err().is_constraint());
}

#[test]
fn review_flag() {
    let (_d, store) = tmp_store();
    let mut r = record(None, "agent wrote this", 1);
    r.needs_review = true;
    store.insert_memory(&r).unwrap();
    let got = store.set_memory_needs_review(r.id, false).unwrap();
    assert!(!got.needs_review);
    assert!(!store.get_memory(r.id).unwrap().unwrap().needs_review);
    assert!(store.set_memory_needs_review(MemoryId::new(), false).unwrap_err().is_not_found());
}

#[test]
fn review_queue_is_category_plus_global() {
    let (_d, store) = tmp_store();
    let mine = category(&store, "mine");
    let other = category(&store, "other");
    let mut flagged = Vec::new();
    for (cat, title, ms) in [(Some(mine), "mine", 2), (None, "global", 1), (Some(other), "other", 3)] {
        let mut r = record(cat, title, ms);
        r.needs_review = true;
        r.messages = vec![MessageId::new()];
        store.insert_memory(&r).unwrap();
        flagged.push(r);
    }
    store.insert_memory(&record(Some(mine), "accepted", 4)).unwrap();
    let titles = |v: Vec<MemoryRecord>| v.into_iter().map(|r| r.title).collect::<Vec<_>>();
    assert_eq!(titles(store.memory_needs_review(Some(mine)).unwrap()), ["global", "mine"]);
    assert_eq!(titles(store.memory_needs_review(None).unwrap()), ["global"]);
    let q = store.memory_needs_review(Some(other)).unwrap();
    assert_eq!(q[1], flagged[2], "rows come back whole");
    store.set_memory_needs_review(flagged[0].id, false).unwrap();
    assert_eq!(titles(store.memory_needs_review(Some(mine)).unwrap()), ["global"]);
}

#[test]
fn deletes_cascade() {
    let (_d, store) = tmp_store();
    let cat = category(&store, "gone");
    let mut in_cat = record(Some(cat), "in category", 1);
    in_cat.pins = vec![MemoryPin { path: "x".into(), version: "1".into() }];
    store.insert_memory(&in_cat).unwrap();
    let mut global = record(None, "global child", 2);
    global.derived_from = vec![in_cat.id];
    store.insert_memory(&global).unwrap();
    let mut other = record(None, "other child", 3);
    other.depends_on = vec![global.id];
    store.insert_memory(&other).unwrap();

    store.delete_category(cat).unwrap();
    assert_eq!(store.get_memory(in_cat.id).unwrap(), None);
    let g = store.get_memory(global.id).unwrap().unwrap();
    assert!(g.derived_from.is_empty(), "links to removed records go with them");

    assert!(store.delete_memory(global.id).unwrap());
    assert!(!store.delete_memory(global.id).unwrap());
    assert!(store.get_memory(other.id).unwrap().unwrap().depends_on.is_empty());
}
