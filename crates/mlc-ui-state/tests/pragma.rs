//! Pragma in the store (docs/specs/pragma.md): the settings are read on connect and written through the daemon, an
//! effort goes the way of every edit, and a workflow of an agent on Pragma is followed by events.

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::pragma::{Block, PragmaSettings};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::sync::Arc;
use std::time::Duration;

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

fn start(cx: &mut TestAppContext) -> (Arc<MockSource>, Entity<AppStore>) {
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() >= 4 && s.pragma.loaded && s.workflows.loaded);
    (src, store)
}

fn agent_named(store: &AppStore, name: &str) -> AgentInfo { store.agents.values().find(|a| a.spec.name == name).cloned().unwrap() }

fn spec() -> WorkflowSpec {
    let task = |name: &str| TaskSpec {
        name: name.into(),
        goal: format!("{name} is written down for the next phase"),
        task: format!("Read the code of {name} and write notes/{name}.md with one line per public function. Do not edit any source file."),
        acceptance: format!("notes/{name}.md exists and lists each public function."),
        ..Default::default()
    };
    let phase = |name: &str, tasks: Vec<TaskSpec>| PhaseSpec { name: name.into(), goal: "Everything in it is done.".into(), tasks, pass_results: true };
    WorkflowSpec {
        name: "survey".into(),
        goal: "The auth and billing code is documented.".into(),
        phases: vec![phase("read", vec![task("auth"), task("billing")]), phase("check", vec![task("review")])],
        ..Default::default()
    }
}

#[gpui::test]
fn settings_are_read_on_connect_and_written_through_the_daemon(cx: &mut TestAppContext) {
    let (_src, store) = start(cx);
    store.read_with(cx, |s, _| assert!(s.can_pragma() && s.pragma.settings == PragmaSettings::default()));
    let model = HelperModel::new(ProviderId::OpenRouter, "z-ai/glm-5.2").with_label("GLM");
    let t = store.update(cx, |s, cx| s.set_pragma_model(Some(model.clone()), cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.set_pragma_parallel(40, cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.set_pragma_ask(false, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!((s.pragma.settings.max_parallel, s.pragma.settings.ask), (16, false)));
    // What the daemon holds is what comes back.
    let t = store.update(cx, |s, cx| s.refresh_pragma_settings(cx));
    let read = run(cx, t).unwrap();
    assert_eq!(read, PragmaSettings { model: Some(HelperModel::new(ProviderId::OpenRouter, "z-ai/glm-5.2")), max_parallel: 16, ask: false });
    let t = store.update(cx, |s, cx| s.set_pragma_model(None, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.pragma.settings.model, None));
}

#[gpui::test]
fn a_workflow_of_an_agent_on_pragma_is_followed_and_cancelled(cx: &mut TestAppContext) {
    let (src, store) = start(cx);
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    store.read_with(cx, |s, _| assert_eq!(s.pragma_block(&atlas), None));
    let mut chord = atlas.clone();
    chord.spec.name = "chordinator".into();
    store.read_with(cx, |s, _| assert_eq!(s.pragma_block(&chord), Some(Block::Coordinator)));

    // Not on Pragma: refused.
    let t = store.update(cx, |s, cx| s.start_workflow(atlas.category, atlas.id, spec(), cx));
    assert!(run(cx, t).unwrap_err().contains("Pragma"));

    let t = store.update(cx, |s, cx| s.set_effort(atlas.id, Some("pragma".into()), cx));
    assert_eq!(run(cx, t).unwrap().spec.reasoning_effort.as_deref(), Some("pragma"));
    let t = store.update(cx, |s, cx| s.start_workflow(atlas.category, atlas.id, spec(), cx));
    let w = run(cx, t).unwrap();
    pump(cx, &store, |s| s.running_workflow(atlas.id).is_some_and(|w| w.phases[0].state == PhaseState::Running));
    store.read_with(cx, |s, _| {
        let w = s.running_workflow(atlas.id).unwrap();
        assert_eq!((w.max_parallel, w.worker_model.clone()), (Some(8), Some(format!("{}:{}", atlas.spec.provider, atlas.spec.model))));
    });

    // Both tasks of the first phase, then the second one starts.
    assert!(src.step_workflow(&w.id) && src.step_workflow(&w.id));
    pump(cx, &store, |s| s.running_workflow(atlas.id).is_some_and(|w| w.current_phase == 1 && w.progress() == (2, 3)));

    let t = store.update(cx, |s, cx| s.cancel_workflow(w.id.clone(), cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.workflow(&w.id).is_some_and(|w| w.state == WorkflowState::Cancelled));
    store.read_with(cx, |s, _| assert!(s.running_workflow(atlas.id).is_none()));
}
