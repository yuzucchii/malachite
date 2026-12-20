//! Capabilities per model in the store (docs/specs/capabilities.md §6, §7): chips resolved locally from the
//! daemon's services, the daemon's answer for an agent, the helper settings, and older daemons that cannot answer
//! (estimates, marked as such). On gpui's TestAppContext with the mock source and fakes around it.

use futures::FutureExt;
use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::capability::fixes;
use mlc_protocol::tuning::settings::{SEARCH_PROVIDER, VISION_HELPER};
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Tests never touch the real data dir.
fn test_home() {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    let dir = HOME.get_or_init(|| tempfile::tempdir().expect("temp dir"));
    // SAFETY: every test of this binary sets the same value before it starts anything.
    unsafe { std::env::set_var("MLC_HOME", dir.path()) };
}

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

/// Start `f` on the store and wait for its answer.
fn ask<T: 'static>(cx: &mut TestAppContext, store: &Entity<AppStore>, f: impl FnOnce(&mut AppStore, &mut gpui::Context<AppStore>) -> Task<T>) -> T {
    let t = store.update(cx, f);
    run(cx, t)
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn mock() -> MockSource {
    test_home();
    MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 })
}

/// The mock, counting the capabilities requests, as a daemon that provides `caps` (all of today's when `None`) and,
/// with `refuse`, answers them like an mlcd that does not know them.
struct Daemon {
    mock: MockSource,
    build: BuildInfo,
    refuse: bool,
    asked: Mutex<Vec<Request>>,
}

impl Daemon {
    fn new(without_capabilities: bool, refuse: bool) -> Arc<Daemon> {
        let mut build = build::current("mlcd");
        if without_capabilities {
            build.caps.retain(|c| c != build::caps::CAPABILITIES_V1);
        }
        Arc::new(Daemon { mock: mock(), build, refuse, asked: Mutex::new(Vec::new()) })
    }

    fn asked(&self) -> usize { self.asked.lock().len() }
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::HarnessServices | Request::ResolveCapabilities { .. }) {
            self.asked.lock().push(request.clone());
            if self.refuse {
                let e = "BadRequest: unsupported request (unknown variant `harness_services`); this mlcd 0.1.0 is older than the client";
                return futures::future::ready(Err(e.to_string())).boxed();
            }
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "daemon" }
    fn daemon_build(&self) -> Option<BuildInfo> { Some(self.build.clone()) }
}

fn connect(cx: &mut TestAppContext, src: Arc<dyn DataSource>) -> Entity<AppStore> {
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.providers.loaded && s.agents.len() >= 4 && !s.models.is_empty() && s.harness_services().is_some());
    store
}

fn connected(cx: &mut TestAppContext) -> (MockSource, Entity<AppStore>) {
    let src = mock();
    let store = connect(cx, Arc::new(src.clone()));
    (src, store)
}

fn model(store: &Entity<AppStore>, cx: &mut TestAppContext, provider: ProviderId, id: &str) -> ModelInfo {
    store.read_with(cx, |s, _| s.models.iter().find(|m| m.provider == provider && m.id == id).cloned()).unwrap_or_else(|| panic!("{provider}/{id} listed"))
}

fn chip(chips: &[CapChip], c: Capability) -> CapChip { chips.iter().find(|ch| ch.cap == c).cloned().unwrap_or_else(|| panic!("a {c:?} chip")) }

fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentId {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).map(|a| a.id)).unwrap_or_else(|| panic!("agent {name}"))
}

fn echo() -> ProviderId { ProviderId::Custom("mock".into()) }

#[gpui::test]
fn a_claude_code_model_searches_the_web_and_reads_files_itself(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let sonnet = model(&store, cx, ProviderId::ClaudeCode, "sonnet");
    let chips = store.read_with(cx, |s, _| s.chips_for(&sonnet));
    let search = chip(&chips, Capability::WebSearch);
    assert_eq!(search.state, CapState::Native);
    assert_eq!(search.detail, "Web search: native (WebSearch)");
    assert_eq!(chip(&chips, Capability::WebFetch).state, CapState::Native);
    let images = chip(&chips, Capability::ImageIn);
    assert_eq!((images.state, images.note.as_deref()), (CapState::Native, Some("Uses its own Read tool")));
    assert_eq!(chip(&chips, Capability::AudioIn).state, CapState::Provided, "audio goes to the helper: the route does not carry it");
    // The picker row: Native and Provided only, reads first.
    let row = store.read_with(cx, |s, _| picker_chips(&s.resolve_local(&sonnet)));
    assert_eq!(row.first().map(|c| c.cap), Some(Capability::ImageIn));
    assert!(row.iter().all(|c| c.state != CapState::Unavailable));
    // Resolving again is the same answer (from the cache).
    assert_eq!(store.read_with(cx, |s, _| s.chips_for(&sonnet)), chips);
}

#[gpui::test]
fn the_vision_filter_keeps_only_models_that_see_images(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let (kept, dropped): (Vec<ModelInfo>, Vec<ModelInfo>) = store.read_with(cx, |s, _| {
        s.models.iter().cloned().partition(|m| CapFilter::Vision.matches(m, &s.resolve_local(m)))
    });
    let ids = |v: &[ModelInfo]| v.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    assert!(kept.iter().all(|m| m.caps.vision || m.caps.input_modalities.iter().any(|i| i == "image")), "{:?}", ids(&kept));
    assert!(dropped.iter().all(|m| !m.caps.vision && !m.caps.input_modalities.iter().any(|i| i == "image")), "{:?}", ids(&dropped));
    for id in ["gpt-5-codex", "sonnet", "gemini-3.5-flash"] {
        assert!(ids(&kept).iter().any(|k| k == id), "{id} sees images");
    }
    for id in ["echo", "grok-code-fast-1"] {
        assert!(ids(&dropped).iter().any(|k| k == id), "{id} reads text only");
    }
    // Filters together, and the image model.
    let both = store.read_with(cx, |s, _| s.models.iter().filter(|m| CapFilter::matches_all(&[CapFilter::Vision, CapFilter::Images], m, &s.resolve_local(m))).map(|m| m.id.clone()).collect::<Vec<_>>());
    assert_eq!(both, ["gemini-3.1-flash-image"]);
    let image = model(&store, cx, ProviderId::Hosted("google-vertex".into()), "gemini-3.1-flash-image");
    let r = store.read_with(cx, |s, _| s.resolve_local(&image));
    assert!(r.no_tools(), "an image model cannot use tools");
    assert_eq!(chip(&chips(&r), Capability::WebSearch).fix.as_deref(), Some(fixes::NO_TOOLS));
}

#[gpui::test]
fn the_mock_says_what_malachite_provides_and_resolves_models(cx: &mut TestAppContext) {
    let _ = cx;
    let src = mock();
    let Ok(Response::HarnessServices(h)) = src.handle(Request::HarnessServices) else { panic!("services") };
    assert!(h.web_search.as_deref().is_some_and(|n| n.contains("Brave")), "the detected Brave key: {:?}", h.web_search);
    assert!(h.web_fetch && h.file_text && h.browser && h.spawn);
    assert_eq!(h.vision_helper.as_ref().map(|m| m.model.as_str()), Some("gemini-3.5-flash"));
    assert_eq!(h.vision_helper.as_ref().map(|m| m.name()), Some("Gemini 3.5 Flash (Google Vertex)"));
    assert!(h.image_maker.is_some());

    let resolve = |provider: ProviderId, model: &str, agent: Option<AgentId>| src.handle(Request::ResolveCapabilities { provider, model: model.into(), agent });
    let Ok(Response::Capabilities(r)) = resolve(echo(), "echo", None) else { panic!("capabilities") };
    let images = r.get(Capability::ImageIn).unwrap();
    assert_eq!(images.resolution.tool(), Some("read_file"));
    assert_eq!(images.resolution.via(), Some("Gemini 3.5 Flash (Google Vertex) (vision helper)"));
    let Ok(Response::Capabilities(r)) = resolve(ProviderId::ClaudeCode, "sonnet", None) else { panic!("capabilities") };
    assert!(r.is_native(Capability::WebSearch) && r.suppressed_tools() == ["web_fetch", "web_search"]);
    let Ok(Response::Capabilities(r)) = resolve(ProviderId::OpenRouter, "perplexity/sonar-reasoning-pro", None) else { panic!("capabilities") };
    assert_eq!(r.get(Capability::WebSearch).unwrap().resolution.via(), Some("always on"));
    // An unknown model resolves with nothing known; an unknown agent is not found.
    assert!(matches!(resolve(echo(), "nope", None), Ok(Response::Capabilities(_))));
    let Err(e) = resolve(echo(), "echo", Some(AgentId::new())) else { panic!("an unknown agent") };
    assert!(e.starts_with("NotFound:"), "{e}");
    // Settings: the helper is checked like the daemon checks it.
    let set = |key: &str, value: serde_json::Value| src.handle(Request::SetSetting { key: key.into(), value });
    let Err(e) = set(VISION_HELPER, serde_json::json!(7)) else { panic!("a bad value") };
    assert!(e.contains("\"auto\", \"off\" or a model"), "{e}");
    assert!(matches!(set(VISION_HELPER, serde_json::json!("off")), Ok(Response::Ok)));
    let Ok(Response::HarnessServices(h)) = src.handle(Request::HarnessServices) else { panic!("services") };
    assert_eq!(h.vision_helper, None);
}

#[gpui::test]
fn turning_the_vision_helper_off_leaves_a_text_only_model_without_images(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    let echo_model = model(&store, cx, echo(), "echo");
    let images = |store: &Entity<AppStore>, cx: &mut TestAppContext| store.read_with(cx, |s, _| chip(&s.chips_for(&echo_model), Capability::ImageIn));
    let before = images(&store, cx);
    assert_eq!((before.state, before.tool.as_deref()), (CapState::Provided, Some("read_file")));
    assert_eq!(before.note.as_deref(), Some("Gemini 3.5 Flash (Google Vertex) (vision helper)"));

    let settings = ask(cx, &store, |s, cx| s.capability_settings(cx)).expect("settings");
    assert_eq!(settings.vision, HelperChoice::Auto);
    assert_eq!(settings.vision_in_use().map(|m| m.model.as_str()), Some("gemini-3.5-flash"), "the Models page says what Auto picked");
    assert!(settings.file_text);

    let revision = store.read_with(cx, |s, _| s.capability_revision());
    ask(cx, &store, |s, cx| s.set_vision_helper(HelperChoice::Off, cx)).expect("written");
    pump(cx, &store, |s| s.harness_services().is_some_and(|h| h.vision_helper.is_none()));
    assert!(store.read_with(cx, |s, _| s.capability_revision()) != revision, "views see the change");
    let after = images(&store, cx);
    assert_eq!(after.state, CapState::Unavailable);
    assert_eq!(after.fix.as_deref(), Some(fixes::VISION_HELPER));
    assert_eq!(after.detail, "Images: unavailable. Choose a vision helper in Settings → Models");
    assert_eq!(store.read_with(cx, |s, _| s.known_capability_settings().map(|k| k.vision.clone())), Some(HelperChoice::Off));

    // The daemon's answer for an agent on that model says the same, and is not an estimate.
    let iris = agent(&store, cx, "Iris");
    let r = ask(cx, &store, |s, cx| s.resolve_for_agent(iris, cx)).expect("Iris resolves");
    assert!(!r.estimated);
    assert!(r.get(Capability::ImageIn).is_some_and(|i| i.resolution.fix() == Some(fixes::VISION_HELPER)));

    // Auto again, and PDF text off.
    ask(cx, &store, |s, cx| s.set_vision_helper(HelperChoice::Auto, cx)).expect("written");
    ask(cx, &store, |s, cx| s.set_file_text(false, cx)).expect("written");
    pump(cx, &store, |s| s.harness_services().is_some_and(|h| h.vision_helper.is_some() && !h.file_text));
    let known = store.read_with(cx, |s, _| s.known_capability_settings().cloned()).expect("known");
    assert_eq!((known.vision.clone(), known.file_text), (HelperChoice::Auto, false));
    assert_eq!(known.auto_vision.as_ref().map(|m| m.model.as_str()), Some("gemini-3.5-flash"));
    assert_eq!(store.read_with(cx, |s, _| chip(&s.chips_for(&echo_model), Capability::FileIn).fix), Some(fixes::FILE_TEXT.to_string()));
}

#[gpui::test]
fn a_refused_helper_comes_back_as_a_sentence_and_changes_nothing(cx: &mut TestAppContext) {
    let (_src, store) = connected(cx);
    ask(cx, &store, |s, cx| s.capability_settings(cx)).expect("settings");
    let grok = HelperChoice::Model(HelperModel::new(ProviderId::Xai, "grok-code-fast-1"));
    let e = ask(cx, &store, |s, cx| s.set_vision_helper(grok, cx)).expect_err("Grok Code Fast cannot see");
    assert_eq!(e, "Grok Code Fast cannot see images itself: choose a model that can");
    store.read_with(cx, |s, _| {
        assert!(s.last_error.is_none(), "quiet: the page shows it next to the control");
        assert_eq!(s.known_capability_settings().map(|k| k.vision.clone()), Some(HelperChoice::Auto));
    });
    // A model that sees is taken, and named for people.
    let gemini = HelperChoice::Model(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash"));
    ask(cx, &store, |s, cx| s.set_vision_helper(gemini, cx)).expect("written");
    pump(cx, &store, |s| s.known_capability_settings().is_some_and(|k| k.vision.model().is_some()));
    pump(cx, &store, |s| s.harness_services().and_then(|h| h.vision_helper.as_ref()).is_some_and(|m| !m.label.is_empty()));
    let settings = store.read_with(cx, |s, _| s.known_capability_settings().cloned()).unwrap();
    assert_eq!(settings.auto_vision, None, "Auto's pick is known only under Auto");
}

#[gpui::test]
fn search_settings_and_provider_events_refresh_the_services(cx: &mut TestAppContext) {
    let (src, store) = connected(cx);
    let brave = store.read_with(cx, |s, _| s.harness_services().and_then(|h| h.web_search.clone())).expect("a search provider");
    // Through the store: the setting is written and the services are asked again.
    ask(cx, &store, |s, cx| s.set_setting(SEARCH_PROVIDER.into(), serde_json::json!("firecrawl"), cx)).expect("written");
    pump(cx, &store, |s| s.harness_services().and_then(|h| h.web_search.as_deref()).is_some_and(|n| n.contains("Firecrawl")));
    // Behind the store's back (another client), followed by a provider event.
    src.handle(Request::SetSetting { key: SEARCH_PROVIDER.into(), value: serde_json::json!("brave") }).expect("written");
    let revision = store.read_with(cx, |s, _| s.capability_revision());
    let p = store.read_with(cx, |s, _| s.providers.list.first().cloned()).expect("a provider");
    src.emit(Event::ProviderChanged(p));
    pump(cx, &store, |s| s.harness_services().and_then(|h| h.web_search.clone()) == Some(brave.clone()));
    assert!(store.read_with(cx, |s, _| s.capability_revision()) != revision);
}

#[gpui::test]
fn a_daemon_without_capabilities_is_not_asked_and_chips_are_estimated(cx: &mut TestAppContext) {
    let src = Daemon::new(true, false);
    let store = connect(cx, src.clone());
    store.read_with(cx, |s, _| {
        assert!(s.capabilities_estimated());
        let h = s.harness_services().expect("an estimate");
        assert!(h.web_search.is_some() && h.web_fetch, "a search key means web_search: {h:?}");
        assert_eq!((h.vision_helper.as_ref(), h.file_text), (None, false), "an older mlcd has no helpers");
    });
    let atlas = agent(&store, cx, "Atlas");
    let r = ask(cx, &store, |s, cx| s.resolve_for_agent(atlas, cx)).expect("Atlas resolves");
    assert!(r.estimated);
    assert!(r.is_native(Capability::ImageIn), "GPT-5 Codex sees images");
    // A model the store does not list is looked up at its provider, else resolved with nothing known.
    let r = ask(cx, &store, |s, cx| s.resolve_model(ProviderId::OpenRouter, "google/gemini-3-flash".into(), None, cx)).expect("resolves");
    assert!(r.estimated && r.is_native(Capability::AudioIn));
    let r = ask(cx, &store, |s, cx| s.resolve_model(echo(), "typed-by-hand".into(), None, cx)).expect("resolves");
    assert!(r.get(Capability::Tools).is_some_and(|t| t.assumed));
    assert_eq!(src.asked(), 0, "nothing was asked");
    // Settings still read (they are plain settings), without Auto's pick.
    let settings = ask(cx, &store, |s, cx| s.capability_settings(cx)).expect("settings");
    assert_eq!((settings.vision, settings.auto_vision), (HelperChoice::Auto, None));
    assert_eq!(src.asked(), 0);
}

#[gpui::test]
fn a_daemon_that_refuses_the_requests_falls_back_to_estimates(cx: &mut TestAppContext) {
    let src = Daemon::new(false, true);
    let store = connect(cx, src.clone());
    pump(cx, &store, |s| s.capabilities_estimated());
    assert!(store.read_with(cx, |s, _| s.last_error.is_none()), "never toasted");
    let asked = src.asked();
    let bolt = agent(&store, cx, "Bolt");
    let r = ask(cx, &store, |s, cx| s.resolve_for_agent(bolt, cx)).expect("Bolt resolves");
    assert!(r.estimated);
    assert!(!r.is_native(Capability::ImageIn), "Grok Code Fast reads text only");
    assert_eq!(src.asked(), asked, "an mlcd that refused once is not asked again on this connection");
    // An agent that is gone has no answer.
    assert!(ask(cx, &store, |s, cx| s.resolve_for_agent(AgentId::new(), cx)).is_none());
}

#[test]
fn capability_settings_parse_unset_garbage_and_valid_values() {
    let flash = HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash");
    let services = HarnessServices { vision_helper: Some(flash.clone()), ..HarnessServices::default() };
    let unset = CapabilitySettings::from_values(None, None, None, Some(&services));
    assert_eq!((unset.vision_in_use(), unset.audio_in_use(), unset.file_text), (Some(&flash), None, true));
    let garbage = serde_json::json!({ "provider": 3 });
    assert_eq!(CapabilitySettings::from_values(Some(&garbage), Some(&serde_json::json!(null)), Some(&serde_json::json!("maybe")), None), CapabilitySettings::default());
    let chosen = serde_json::json!({ "provider": "hosted:google-vertex", "model": "gemini-3.5-flash" });
    let valid = CapabilitySettings::from_values(Some(&chosen), Some(&serde_json::json!("off")), Some(&serde_json::json!("off")), Some(&services));
    assert_eq!(valid.vision.model(), Some(&flash));
    assert_eq!((valid.audio.clone(), valid.file_text, valid.auto_vision.clone()), (HelperChoice::Off, false, None));
}

#[gpui::test]
fn claude_code_has_no_sandbox_browser_in_the_estimate_or_the_mock(cx: &mut TestAppContext) {
    let (src, store) = connected(cx);
    assert!(store.read_with(cx, |s, _| s.harness_services().is_some_and(|h| h.browser)), "the browser is on for the chat loop");
    let sonnet = model(&store, cx, ProviderId::ClaudeCode, "sonnet");
    // mlcd routes Claude Code without the sandbox browser (its Bash runs elsewhere): the UI's own answer agrees.
    let local = store.read_with(cx, |s, _| s.resolve_local(&sonnet));
    let browser = local.get(Capability::Browser).expect("a browser row");
    assert!(browser.resolution.is_unavailable(), "{browser:?}");
    let Ok(Response::Capabilities(mocked)) = src.handle(Request::ResolveCapabilities { provider: ProviderId::ClaudeCode, model: "sonnet".into(), agent: None })
    else {
        panic!("capabilities")
    };
    assert_eq!(mocked, local, "the mock answers what the store estimates");
    // Another provider keeps the browser, and a model id typed by hand on Claude Code still has its own tools.
    let codex = model(&store, cx, ProviderId::OpenAi, "gpt-5-codex");
    assert!(store.read_with(cx, |s, _| s.resolve_local(&codex)).get(Capability::Browser).is_some_and(|b| b.resolution.tool().is_some()));
    let Ok(Response::Capabilities(typed)) = src.handle(Request::ResolveCapabilities { provider: ProviderId::ClaudeCode, model: "claude-typed-1".into(), agent: None })
    else {
        panic!("capabilities")
    };
    assert!(typed.is_native(Capability::WebSearch) && typed.is_native(Capability::FileIn));
    assert!(typed.get(Capability::Browser).is_some_and(|b| b.resolution.is_unavailable()));
}

#[gpui::test]
fn the_mock_chordinator_and_a_no_spawn_agent_resolve_like_mlcd(cx: &mut TestAppContext) {
    let _ = cx;
    let src = mock();
    let Ok(Response::Category(cat)) = src.handle(Request::CreateCategory { name: "proj".into(), root: "/tmp/proj".into() }) else { panic!("category") };
    let spawn = |name: &str, provider: ProviderId, model: &str, may_spawn: Option<bool>| {
        let mut spec = AgentSpec {
            name: name.into(),
            provider,
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        spec.tuning.spawn = may_spawn;
        let Ok(Response::Agent(a)) = src.handle(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
        else {
            panic!("{name} spawned")
        };
        a.id
    };
    let resolve = |provider: ProviderId, model: &str, agent: AgentId| match src.handle(Request::ResolveCapabilities { provider, model: model.into(), agent: Some(agent) }) {
        Ok(Response::Capabilities(r)) => r,
        other => panic!("capabilities: {other:?}"),
    };
    // The Chordinator's session lacks Claude Code's Read, WebSearch and WebFetch, and it is offered no web tools or
    // shell of Malachite's either. A PDF's text still comes with the message, images arrive in it, and it makes
    // images through a worker.
    let chord = spawn("Chordinator", ProviderId::ClaudeCode, "sonnet", None);
    let r = resolve(ProviderId::ClaudeCode, "sonnet", chord);
    assert!(!r.is_native(Capability::FileIn), "{:?}", r.get(Capability::FileIn));
    assert_eq!(r.get(Capability::FileIn).and_then(|f| f.resolution.tool()), Some("read_file"));
    for cap in [Capability::WebSearch, Capability::WebFetch, Capability::Browser] {
        assert_eq!(r.get(cap).map(|i| i.resolution.clone()), Some(Resolution::Unavailable { fix: None }), "{cap:?}");
    }
    assert!(r.suppressed_tools().is_empty(), "nothing native, nothing suppressed: {:?}", r.suppressed_tools());
    assert!(r.is_native(Capability::ImageIn));
    assert_eq!(r.get(Capability::ImageOut).and_then(|i| i.resolution.tool()), Some("spawn_agent"));
    // A Chordinator on the chat loop is offered the same.
    let chat = spawn("Chordinator", echo(), "echo", None);
    let r = resolve(echo(), "echo", chat);
    assert_eq!(r.get(Capability::WebSearch).map(|i| i.resolution.clone()), Some(Resolution::Unavailable { fix: None }));
    assert_eq!(r.get(Capability::FileIn).and_then(|f| f.resolution.tool()), Some("read_file"));
    // An agent whose own switch is off cannot make images through a spawned image model.
    let quiet = spawn("Quiet", echo(), "echo", Some(false));
    let r = resolve(echo(), "echo", quiet);
    assert_eq!(r.get(Capability::ImageOut).and_then(|i| i.resolution.fix()), Some(fixes::ALLOW_SPAWNING));
    let open = spawn("Open", echo(), "echo", None);
    assert_eq!(resolve(echo(), "echo", open).get(Capability::ImageOut).and_then(|i| i.resolution.tool()), Some("spawn_agent"));
}

/// The mock, holding back its answers to `HarnessServices` while `held` (each answer is what the mock said when it
/// was asked, so a held answer is as old as its request).
struct Gate {
    mock: MockSource,
    held: Mutex<bool>,
    waiting: Mutex<Vec<futures::channel::oneshot::Sender<()>>>,
}

impl Gate {
    fn release(&self) {
        *self.held.lock() = false;
        for tx in self.waiting.lock().drain(..) {
            let _ = tx.send(());
        }
    }
}

impl DataSource for Gate {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let is_services = matches!(request, Request::HarnessServices);
        let answer = self.mock.call(request);
        if !is_services || !*self.held.lock() {
            return answer;
        }
        let (tx, rx) = futures::channel::oneshot::channel();
        self.waiting.lock().push(tx);
        async move {
            let _ = rx.await;
            answer.await
        }
        .boxed()
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "gate" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

#[gpui::test]
fn switching_a_helper_back_to_auto_shows_no_stale_pick(cx: &mut TestAppContext) {
    let gate = Arc::new(Gate { mock: mock(), held: Mutex::new(false), waiting: Mutex::new(Vec::new()) });
    let store = connect(cx, gate.clone());
    ask(cx, &store, |s, cx| s.capability_settings(cx)).expect("settings");
    let gpt = HelperModel::new(ProviderId::OpenAi, "gpt-5-codex");
    ask(cx, &store, |s, cx| s.set_vision_helper(HelperChoice::Model(gpt.clone()), cx)).expect("written");
    pump(cx, &store, |s| s.harness_services().and_then(|h| h.vision_helper.as_ref()).is_some_and(|m| m.model == gpt.model));

    // A services request is out (asked before the write, so it names GPT-5 Codex), then Auto is chosen again.
    *gate.held.lock() = true;
    store.update(cx, |s, cx| s.refresh_harness_services(cx));
    ask(cx, &store, |s, cx| s.set_vision_helper(HelperChoice::Auto, cx)).expect("written");
    let settings = store.read_with(cx, |s, _| s.known_capability_settings().cloned()).expect("known");
    assert_eq!(settings.vision, HelperChoice::Auto);
    assert!(settings.auto_pick_pending(true) && !settings.auto_pick_pending(false), "{settings:?}");
    assert_eq!(settings.vision_in_use(), None, "not the model chosen before");

    // The old answer arrives: it still names GPT-5 Codex, which is not Auto's pick. The one asked after the write
    // settles it.
    gate.release();
    pump(cx, &store, |s| s.known_capability_settings().is_some_and(|k| !k.auto_pick_pending(true)));
    let settings = store.read_with(cx, |s, _| s.known_capability_settings().cloned()).expect("known");
    assert_eq!(settings.vision_in_use().map(|m| m.model.as_str()), Some("gemini-3.5-flash"), "Auto's pick once mlcd answered");
    assert!(store.read_with(cx, |s, _| s.harness_services().and_then(|h| h.vision_helper.clone())).is_some_and(|m| m.model == "gemini-3.5-flash"));
}
