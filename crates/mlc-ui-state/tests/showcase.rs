//! The showcase and empty mock seeds through an AppStore (gpui's
//! TestAppContext), and the explorer's file requests on them.

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::lifecycle::DEFAULT_MAX_ONLINE;
use mlc_ui_state::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn source(seed: MockSeed) -> Arc<MockSource> {
    Arc::new(MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }, seed))
}

#[gpui::test]
fn showcase_loads_into_the_store(cx: &mut TestAppContext) {
    let started = Instant::now();
    let src = source(MockSeed::Showcase);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 226 && s.agents.len() == 285 && !s.models.is_empty() && !s.prefs.favorite_models.is_empty());
    eprintln!("showcase seeded and loaded in {:?}", started.elapsed());
    store.read_with(cx, |s, _| {
        assert_eq!(s.channels.values().map(Vec::len).sum::<usize>(), 680);
        assert_eq!(s.categories[0].name, "malachite");
        assert!(s.channels_of(s.categories[0].id).iter().any(|c| c.name == "code-review"));
        // Bolt's, plus Sage's command asked three times (one card in the chat).
        assert_eq!(s.pending_permissions(None).len(), 4);
        assert_eq!(s.agents.values().filter(|a| a.state.lifecycle().is_online()).count(), DEFAULT_MAX_ONLINE as usize);
        assert_eq!(s.prefs.favorite_models, ["opus-5.5", "gpt-6.3-astra"]);
        assert!(s.prefs.favorite_models.iter().all(|f| s.models.iter().any(|m| &m.id == f)), "favorites resolve to listed models");
    });

    // A library project: the explorer reads its snapshot plus its commits.
    let (cat, agent) = store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "transit-api").expect("library project").clone();
        let agent = s.agents.values().find(|a| a.category == cat.id && a.room.thread.is_none()).expect("library agent").clone();
        (cat, agent)
    });
    let t = store.update(cx, |s, cx| s.list_files(cat.id, None, cx));
    let files = run(cx, t).unwrap();
    assert!(files.iter().any(|f| f.path == "config/api.toml") && files.iter().any(|f| f.path == "package.json"), "{files:?}");
    let t = store.update(cx, |s, cx| s.read_file(cat.id, "config/api.toml".into(), None, None, cx));
    assert_eq!(run(cx, t).unwrap().text.as_deref(), Some("[preview]\nexclusive_cursor = false\n"));
    let t = store.update(cx, |s, cx| s.read_file(cat.id, "config/api.toml".into(), Some(agent.branch.clone()), None, cx));
    assert_eq!(run(cx, t).unwrap().text.as_deref(), Some("[preview]\nexclusive_cursor = true\n"), "the agent's branch has its change");
    let t = store.update(cx, |s, cx| s.grep(cat.id, "exclusive_cursor".into(), 10, cx));
    let hits = run(cx, t).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].path.as_str(), hits[0].line), ("config/api.toml", 2));
    let t = store.update(cx, |s, cx| s.outline(cat.id, "src/components/Header.tsx".into(), cx));
    assert_eq!(run(cx, t).unwrap()[0].name, "Header");
    // Library `cli` / `worker` folders hold the Rust workspace.
    let rust = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.root.ends_with("cli")).expect("a cli project").id);
    let t = store.update(cx, |s, cx| s.list_files(rust, None, cx));
    assert!(run(cx, t).unwrap().iter().any(|f| f.path == "Cargo.toml"));
    let t = store.update(cx, |s, cx| s.search_symbols(cat.id, "PlaceholderWidget".into(), 5, cx));
    assert_eq!(run(cx, t).unwrap()[0].name, "PlaceholderWidget", "the symbol catalog");
    store.read_with(cx, |s, _| assert!(s.last_error.is_none(), "{:?}", s.last_error));
}

/// `malachite --mock`: the card and the folded row of a big swarm are there without a daemon.
#[gpui::test]
fn the_mock_app_starts_with_the_demo_workflow_at_work(cx: &mut TestAppContext) {
    let src = Arc::new(MockSource::showcase());
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.workflows.loaded && !s.agents.is_empty());
    let (id, owner) = store.read_with(cx, |s, _| {
        let w = s.workflows.list.first().expect("a workflow");
        assert!(!w.state.is_finished());
        let owner = &s.agents[&w.owner.unwrap()];
        assert!(mlc_protocol::pragma::is_pragma(owner.spec.reasoning_effort.as_deref()));
        assert_eq!((owner.spec.name.as_str(), s.category(owner.category).unwrap().name.as_str()), ("Atlas", "malachite"), "in the first project");
        (w.id.clone(), owner.id)
    });
    let workers = |s: &AppStore| s.agents.values().filter(|a| a.id != owner && a.meta.workflow.as_ref().is_some_and(|w| w.id == id)).count();
    while store.read_with(cx, |s, _| s.workflow(&id).unwrap().current_phase == 0 || workers(s) < 2) {
        assert!(src.step_workflow(&id), "the demo goes on");
        cx.run_until_parked();
    }
}

#[gpui::test]
fn empty_seed_starts_blank_and_new_projects_have_files(cx: &mut TestAppContext) {
    let src = source(MockSeed::Empty);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && !s.models.is_empty());
    store.read_with(cx, |s, _| assert!(s.categories.is_empty() && s.agents.is_empty() && s.channels.is_empty()));
    let t = store.update(cx, |s, cx| s.create_category("shop".into(), "/Users/demo/src/shop".into(), cx));
    let cat = run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.read_file(cat.id, "README.md".into(), None, None, cx));
    assert_eq!(run(cx, t).unwrap().text.as_deref().and_then(|t| t.lines().next()), Some("# shop"));
}
