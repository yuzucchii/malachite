//! Pragma in the store (docs/specs/pragma.md): the settings are read on connect and written through the daemon, an
//! effort goes the way of every edit, and a workflow of an agent on Pragma is followed by events.

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::pragma::{Block, PragmaSettings};
use mlc_protocol::tuning::settings;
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
    let phase = |name: &str, tasks: Vec<TaskSpec>| PhaseSpec { name: name.into(), goal: "Everything in it is done.".into(), tasks, ..Default::default() };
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
    let t = store.update(cx, |s, cx| s.set_pragma_parallel(200, cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.set_pragma_ask(false, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!((s.pragma.settings.max_parallel, s.pragma.settings.ask), (64, false)));
    // What the daemon holds is what comes back.
    let t = store.update(cx, |s, cx| s.refresh_pragma_settings(cx));
    let read = run(cx, t).unwrap();
    assert_eq!(read, PragmaSettings { model: Some(HelperModel::new(ProviderId::OpenRouter, "z-ai/glm-5.2")), max_parallel: 64, ask: false, ..Default::default() });
    let t = store.update(cx, |s, cx| s.set_pragma_model(None, cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.pragma.settings.model, None));
}

/// The mock behind the wire's JSON: an unset key and a stored `null` come back as the same thing, as from mlcd.
struct Wire(MockSource);

impl DataSource for Wire {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let answer = self.0.call(request);
        Box::pin(async move { answer.await.map(|r| serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap()) })
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.0.events() }
    fn connection_state(&self) -> ConnectionState { self.0.connection_state() }
    fn name(&self) -> &'static str { "wire" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.0.daemon_build() }
}

#[gpui::test]
fn the_limits_of_a_workflow_come_back_as_they_were_written(cx: &mut TestAppContext) {
    let src = Arc::new(Wire(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 })));
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.pragma.loaded && s.subzero.budget.is_some());
    store.read_with(cx, |s, _| assert_eq!((s.pragma.settings.clone(), s.automatic_builds()), (PragmaSettings::default(), Some(2))));
    let written = |cx: &mut TestAppContext, tasks: Vec<Task<Result<(), String>>>| {
        for t in tasks {
            run(cx, t).unwrap();
        }
        let held = store.read_with(cx, |s, _| s.pragma.settings.clone());
        let t = store.update(cx, |s, cx| s.refresh_pragma_settings(cx));
        assert_eq!(run(cx, t).unwrap(), held, "what is shown is what the daemon holds");
        held
    };
    let tasks = store.update(cx, |s, cx| {
        vec![s.set_pragma_max_agents(5_000, cx), s.set_pragma_budget(Some(12_500_000), cx), s.set_pragma_review_rounds(0, cx), s.set_pragma_builds(Some(3), cx)]
    });
    let s = written(cx, tasks);
    assert_eq!((s.max_agents, s.budget_micro_usd, s.review_rounds, s.builds), (1_000, Some(12_500_000), 0, Some(3)));
    let tasks = store.update(cx, |s, cx| vec![s.set_pragma_budget(None, cx), s.set_pragma_builds(None, cx)]);
    let s = written(cx, tasks);
    assert_eq!((s.budget_micro_usd, s.builds), (None, None));
}

/// `mlc setting …` in the terminal: what the open app offers follows.
#[gpui::test]
fn a_setting_written_elsewhere_reaches_the_app(cx: &mut TestAppContext) {
    let (src, store) = start(cx);
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    pump(cx, &store, |s| s.pragma.loaded && s.spawn_on() == Some(true));
    let write = |key: &str, value: serde_json::Value| futures::executor::block_on(src.call(Request::SetSetting { key: key.into(), value })).unwrap();
    write(settings::SPAWN_ENABLED, false.into());
    pump(cx, &store, |s| s.pragma_block(&atlas) == Some(Block::SpawnOff));
    write(settings::SPAWN_ENABLED, true.into());
    pump(cx, &store, |s| s.pragma_block(&atlas).is_none());
    write(settings::PRAGMA_MAX_AGENTS, 77.into());
    pump(cx, &store, |s| s.pragma.settings.max_agents == 77);
}

#[gpui::test]
fn a_workflow_of_an_agent_on_pragma_is_followed_and_cancelled(cx: &mut TestAppContext) {
    let (src, store) = start(cx);
    let atlas = store.read_with(cx, |s, _| agent_named(s, "Atlas"));
    store.read_with(cx, |s, _| assert_eq!(s.pragma_block(&atlas), None));
    let mut chord = atlas.clone();
    chord.spec.name = "chordinator".into();
    store.read_with(cx, |s, _| assert_eq!(s.pragma_block(&chord), Some(Block::Coordinator)));
    // Spawning is switched off and on again in the settings.
    for (on, block) in [(false, Some(Block::SpawnOff)), (true, None)] {
        let t = store.update(cx, |s, cx| s.set_setting(settings::SPAWN_ENABLED.into(), on.into(), cx));
        run(cx, t).unwrap();
        pump(cx, &store, |s| s.pragma_block(&atlas) == block);
    }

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
        assert_eq!((w.max_parallel, w.worker_model.clone()), (Some(40), Some(format!("{}:{}", atlas.spec.provider, atlas.spec.model))));
    });

    // Both tasks of the first phase, then the second one starts.
    assert!(src.step_workflow(&w.id) && src.step_workflow(&w.id));
    pump(cx, &store, |s| s.running_workflow(atlas.id).is_some_and(|w| w.current_phase == 1 && w.progress() == (2, 3)));

    let t = store.update(cx, |s, cx| s.cancel_workflow(w.id.clone(), cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.workflow(&w.id).is_some_and(|w| w.state == WorkflowState::Cancelled));
    store.read_with(cx, |s, _| assert!(s.running_workflow(atlas.id).is_none()));
}

/// The terms state facts: the real limits, the model the workers run on, and how it is paid when that is known.
#[gpui::test]
fn the_terms_name_the_limits_the_model_and_who_pays(cx: &mut TestAppContext) {
    let (_src, store) = start(cx);
    let price = |input, output| Some(ModelPrice { input: Some(input), output: Some(output), cache_read: None });
    let mut s = store.read_with(cx, |s, _| s.pragma.clone());
    let mut state = StoreState::default();
    let model = |id: &str, provider: ProviderId, price: Option<ModelPrice>| ModelInfo {
        provider,
        id: id.into(),
        display_name: id.to_uppercase(),
        context_window: 1000,
        supports_reasoning: true,
        caps: ModelCaps { price, ..Default::default() },
    };
    state.models = vec![
        model("glm", ProviderId::OpenRouter, price(0.6, 2.2)),
        model("free", ProviderId::OpenRouter, price(0., 0.)),
        model("odd", ProviderId::OpenRouter, None),
        model("odd", ProviderId::Xai, None),
        model("opus", ProviderId::ClaudeCode, price(5., 25.)),
    ];
    let line = |state: &StoreState, p: &ProviderId, m: &str| state.pragma_terms("Atlas", p, m).lines[1].clone();
    let t = state.pragma_terms("Atlas", &ProviderId::OpenRouter, "glm");
    assert_eq!(t.title, "Turn on Pragma for @atlas?");
    assert!(t.lines[0].contains("up to 40 at a time and up to 300 in one workflow"), "{}", t.lines[0]);
    assert!(t.lines[0].ends_with("in one workflow, fresh agents that check the work included."), "{}", t.lines[0]);
    assert_eq!(
        t.lines[2],
        "A swarm can use up a plan's limits or cost a lot. On API keys a workflow pauses at $50 (Settings); your spend caps and usage limits still apply."
    );
    assert!(t.lines[3].contains("Cancel"));
    assert_eq!(line(&state, &ProviderId::OpenRouter, "glm"), "The agents run on GLM (OpenRouter), a copy of @atlas's own model. It costs $0.6 in and $2.2 out per million tokens, billed to your API key.");
    assert!(line(&state, &ProviderId::OpenRouter, "free").ends_with("That model is free to use."));
    assert!(line(&state, &ProviderId::OpenRouter, "odd").ends_with("Its price is not known here."));
    // OpenRouter says what each request cost. On another key without a price nothing is counted, and nothing pauses.
    let costs = |p: ProviderId| state.pragma_terms("Atlas", &p, "odd").lines[2].clone();
    assert_eq!(costs(ProviderId::OpenRouter), t.lines[2]);
    assert_eq!(
        costs(ProviderId::Xai),
        "A swarm can use up a plan's limits or cost a lot. What it costs on that model cannot be counted, so neither a budget nor a spend cap stops it."
    );
    assert!(line(&state, &ProviderId::OpenAi, "codex").starts_with("The agents run on codex (OpenAI, ChatGPT sign-in), a copy"), "no brackets in brackets");
    // A subscription: no dollars, even when the list has a price.
    assert!(line(&state, &ProviderId::ClaudeCode, "opus").ends_with("Their work counts against the plan you are signed in with."));
    // The preset model of Settings replaces the copy.
    s.settings.model = Some(HelperModel::new(ProviderId::ClaudeCode, "opus"));
    s.settings.max_parallel = 3;
    s.settings.budget_micro_usd = None;
    s.settings.review_rounds = 0;
    state.pragma = s;
    let l = line(&state, &ProviderId::OpenRouter, "glm");
    assert!(l.contains("OPUS") && l.contains("the model chosen in Settings") && l.contains("the plan you are signed in with"), "{l}");
    let t = state.pragma_terms("Atlas", &ProviderId::OpenRouter, "glm");
    assert!(t.lines[0].ends_with("up to 3 at a time and up to 300 in one workflow."), "no reviews are promised that are off: {}", t.lines[0]);
    assert!(t.lines[2].contains("no budget stops a workflow"), "{}", t.lines[2]);
}
