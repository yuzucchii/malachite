//! The model picker follows the data (docs/specs/providers.md §4, §5, §12): the effort section is what the
//! selected model's `caps.reasoning` offers, the Thinking and Fast switches exist only where the model has
//! them, the list groups OpenRouter's models by vendor, searches id, name, vendor and provider, and draws only
//! the rows in view. Changes leave as `UpdateAgent` requests with canonical values.
//!
//! The model list and the providers come from a fixture behind the seeded mock (a recorder), so the picker sees
//! the models a daemon would send. Atlas (OpenAI, `gpt-5-codex`, effort medium) is the agent of `#general`; its
//! model is the one whose caps each test replaces. The picker is `deferred`: controls are found by element id.
//!
//! Capabilities (docs/specs/capabilities.md §1): rows show badges for what a model does itself and what Malachite
//! provides (the mock's daemon has a vision helper), filter chips narrow the list, tooltips say it all.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Bounds, Entity, Focusable as _, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::reasoning::FastKind;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
    models: Vec<ModelInfo>,
    providers: Vec<ProviderState>,
    /// An mlcd from before Pragma: its build does not list `pragma.v1`.
    old: bool,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        match request {
            Request::ListModels { .. } => {
                let models = self.models.clone();
                Box::pin(async move { Ok(Response::Models(models)) })
            }
            Request::ListProviders { .. } => {
                let providers = self.providers.clone();
                Box::pin(async move { Ok(Response::Providers(providers)) })
            }
            other => self.mock.call(other),
        }
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
    // The mock's daemon: it says what Malachite provides (`capabilities.v1`), so the chips are not estimates.
    fn daemon_build(&self) -> Option<BuildInfo> {
        let mut build = self.mock.daemon_build()?;
        if self.old {
            build.caps.retain(|c| c != mlc_protocol::build::caps::PRAGMA_V1);
        }
        Some(build)
    }
}

impl Recorder {
    fn updates(&self) -> Vec<(AgentId, AgentPatch)> {
        std::mem::take(&mut *self.seen.lock().unwrap())
            .into_iter()
            .filter_map(|r| match r {
                Request::UpdateAgent { id, patch } => Some((id, patch)),
                _ => None,
            })
            .collect()
    }
}

fn model(provider: ProviderId, id: &str, name: &str) -> ModelInfo {
    ModelInfo { provider, id: id.into(), display_name: name.into(), context_window: 128_000, supports_reasoning: false, caps: ModelCaps::default() }
}

/// The model Atlas runs, with `caps`.
fn atlas_model(caps: ModelCaps) -> ModelInfo {
    ModelInfo { supports_reasoning: caps.reasoning.supported, caps, ..model(ProviderId::OpenAi, "gpt-5-codex", "GPT-5 Codex") }
}

fn gateway(id: &str, name: &str, levels: &[&str]) -> ModelInfo {
    let levels: Vec<String> = levels.iter().map(|l| l.to_string()).collect();
    let reasoning = ReasoningCaps::from_levels(!levels.is_empty(), true, None, &levels, Some("high"), false);
    let mut m = model(ProviderId::OpenRouter, id, name);
    m.supports_reasoning = reasoning.supported;
    m.caps = ModelCaps { reasoning, vendor: id.split_once('/').map(|(v, _)| v.to_string()), tools: Some(true), ..Default::default() };
    m
}

fn reasoning(mandatory: bool, default_enabled: Option<bool>, levels: &[&str], default: Option<&str>) -> ModelCaps {
    let levels: Vec<String> = levels.iter().map(|l| l.to_string()).collect();
    ModelCaps { reasoning: ReasoningCaps::from_levels(true, mandatory, default_enabled, &levels, default, false), ..Default::default() }
}

fn keyed(id: ProviderId, name: &str, kind: ProviderKind, with_key: bool) -> ProviderState {
    let slots = if with_key {
        vec![KeySlot {
            id: "default".into(),
            label: "Default".into(),
            source: KeySource::Stored,
            hint: "…3f9a".into(),
            created_ms: 0,
            last_used_ms: None,
            last_check: None,
        }]
    } else {
        Vec::new()
    };
    ProviderState {
        id,
        name: name.into(),
        kind,
        entry: None,
        keys: ProviderKeys { slots, active: with_key.then(|| "default".into()), base_url: None, detected: Vec::new(), signin_available: false, signed_in: None },
        reach: Reach::Direct,
        models: None,
        note: None,
    }
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn setup(cx: &mut TestAppContext, models: Vec<ModelInfo>, providers: Vec<ProviderState>) -> (Entity<AppStore>, Arc<Recorder>) {
    setup_with(cx, models, providers, false)
}

fn setup_with(cx: &mut TestAppContext, models: Vec<ModelInfo>, providers: Vec<ProviderState>, old: bool) -> (Entity<AppStore>, Arc<Recorder>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()), models, providers, old });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    let want_providers = !rec.providers.is_empty();
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.agents.len() >= 4 && !s.models.is_empty() && (!want_providers || s.providers.loaded)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    rec.updates();
    (store, rec)
}

fn atlas(store: &Entity<AppStore>, cx: &mut TestAppContext) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().clone())
}

fn general(store: &Entity<AppStore>, cx: &mut TestAppContext) -> Room {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id)
    })
}

/// A chat in `#general` (Atlas's room), the picker closed.
fn open<'a>(cx: &'a mut TestAppContext, store: &Entity<AppStore>) -> (Entity<ChatWidget>, &'a mut VisualTestContext) {
    let room = general(store, cx);
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
    vcx.simulate_resize(size(px(1100.), px(900.)));
    vcx.run_until_parked();
    let composer = chat.read_with(vcx, |c, _| c.composer().clone());
    vcx.update(|window, cx| {
        let fh = composer.read(cx).focus_handle(cx);
        window.focus(&fh, cx)
    });
    vcx.run_until_parked();
    (chat, vcx)
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

/// `prefix-0`, `prefix-1`, ... drawn, as a count (selectors are `&'static str`: leaked, a test only).
fn drawn(cx: &mut VisualTestContext, prefix: &str, upto: usize) -> Vec<usize> {
    (0..upto).filter(|i| shown(cx, Box::leak(format!("{prefix}-{i}").into_boxed_str()))).collect()
}

fn picker(cx: &mut VisualTestContext) {
    click(cx, "model-picker");
}

/// The effort rows, top to bottom, in the words a screen reader gets ("Medium · Selected").
fn effort_rows(cx: &mut VisualTestContext) -> Vec<String> {
    mlc_ui_kit::test_scene::a11y_on(cx);
    let rows = drawn(cx, "effort", 12);
    assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>(), "no row is left out");
    let nodes: Vec<(String, Bounds<Pixels>)> = cx.update(|window, _| {
        let scale = f64::from(window.scale_factor());
        let tree = window.last_a11y_tree_update().expect("accessibility is on");
        let at = |v: f64| px((v / scale) as f32);
        tree.nodes.iter().filter_map(|(_, n)| Some((n.label()?.to_owned(), n.bounds()?))).map(|(l, b)| (l, Bounds::from_corners(point(at(b.x0), at(b.y0)), point(at(b.x1), at(b.y1))))).collect()
    });
    rows.into_iter()
        .map(|i| {
            let row = cx.debug_bounds(Box::leak(format!("effort-{i}").into_boxed_str())).unwrap();
            let same = |b: &Bounds<Pixels>| (b.center().y - row.center().y).abs() < px(1.) && (b.size.width - row.size.width).abs() < px(1.);
            nodes.iter().find(|(_, b)| same(b)).map(|(label, _)| label.clone()).unwrap_or_else(|| panic!("`effort-{i}` has no name"))
        })
        .collect()
}

/// The effort rows, and whether the Thinking and the Fast switch are drawn, for a model with `caps`; `old`: the daemon does
/// not know Pragma.
fn sections(cx: &mut TestAppContext, caps: ModelCaps, old: bool) -> (Vec<String>, bool, bool) {
    let (store, _rec) = setup_with(cx, vec![atlas_model(caps)], Vec::new(), old);
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    (effort_rows(vcx), shown(vcx, "thinking"), shown(vcx, "fast"))
}

fn rows(names: &[&str]) -> (Vec<String>, bool, bool) { (names.iter().map(|n| n.to_string()).collect(), false, false) }

#[gpui::test]
fn five_levels_that_can_be_switched_off_show_off_and_every_level(cx: &mut TestAppContext) {
    let caps = reasoning(false, None, &["low", "medium", "high", "xhigh", "max"], Some("high"));
    assert_eq!(sections(cx, caps.clone(), false), rows(&["Off", "Low", "Medium · Selected", "High", "Extra high", "Max", "Pragma"]));
    assert_eq!(sections(cx, caps, true), rows(&["Off", "Low", "Medium · Selected", "High", "Extra high", "Max"]), "an mlcd that does not know Pragma");
}

#[gpui::test]
fn three_levels_without_off_show_only_the_levels(cx: &mut TestAppContext) {
    let caps = reasoning(true, None, &["low", "high", "max"], Some("high"));
    // Medium is stored: as far from Low as from High, and the cheaper one is in force.
    assert_eq!(sections(cx, caps.clone(), false), rows(&["Low · Selected", "High", "Max", "Pragma"]), "a model that cannot be switched off has no Off row");
    assert_eq!(sections(cx, caps, true), rows(&["Low · Selected", "High", "Max"]));
}

/// With Pragma a switch is not enough: Off and On are rows, so that there is a way back from it. Without, one switch.
#[gpui::test]
fn a_switch_only_model_has_off_and_on_before_pragma_and_else_a_thinking_switch(cx: &mut TestAppContext) {
    let caps = reasoning(false, Some(true), &[], None);
    assert_eq!(sections(cx, caps.clone(), false), rows(&["Off", "On · Selected", "Pragma"]));
    assert_eq!(sections(cx, caps, true), (Vec::new(), true, false));
}

/// Nothing to choose about its thinking: one row for what it does anyway ("On" when it always thinks), and Pragma.
#[gpui::test]
fn a_model_without_a_choice_has_one_row_before_pragma_and_else_none(cx: &mut TestAppContext) {
    for (caps, what, only) in [(reasoning(true, None, &[], None), "always thinking", "On · Selected"), (ModelCaps::default(), "cannot reason", "Standard · Selected")] {
        assert_eq!(sections(cx, caps.clone(), false), rows(&[only, "Pragma"]), "{what}");
        assert_eq!(sections(cx, caps, true), rows(&[]), "{what}");
    }
}

/// A level sends the effort and nothing else (`AppStore::set_effort`), to an mlcd with Pragma and to one without: the
/// daemon checks it against the model the agent has.
#[gpui::test]
fn choosing_a_level_sends_the_canonical_value_and_the_model_default_clears_it(cx: &mut TestAppContext) {
    for old in [false, true] {
        let caps = reasoning(false, None, &["low", "medium", "high", "xhigh", "max"], Some("high"));
        let (store, rec) = setup_with(cx, vec![atlas_model(caps)], Vec::new(), old);
        let atlas = atlas(&store, cx);
        let (_chat, vcx) = open(cx, &store);
        picker(vcx);
        let only = |effort: Option<&str>| vec![(atlas.id, AgentPatch { reasoning_effort: Some(effort.map(str::to_owned)), ..Default::default() })];
        // Off, Low, Medium (in force), High (default), Extra high, Max.
        click(vcx, "effort-4");
        assert_eq!(rec.updates(), only(Some("xhigh")));
        assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.reasoning_effort.clone()).as_deref(), Some("xhigh"));
        click(vcx, "effort-0");
        assert_eq!(rec.updates(), only(Some("none")), "Off is the value `none`");
        click(vcx, "effort-3");
        assert_eq!(rec.updates(), only(None), "the model's own default is stored as no choice");
        // What is in force is not a button.
        click(vcx, "effort-3");
        assert!(rec.updates().is_empty());
    }
}

/// The last row asks first, like the slider: the picker closes and nothing is sent until "Turn on Pragma".
#[gpui::test]
fn the_pragma_row_asks_before_it_sends(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, vec![atlas_model(reasoning(false, None, &["low", "medium", "high"], Some("medium")))], Vec::new());
    let atlas = atlas(&store, cx);
    let (chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "effort-4");
    assert!(rec.updates().is_empty() && shown(vcx, "effort-panel") && !chat.read_with(vcx, |c, _| c.is_model_picker_open()));
    mlc_ui_kit::test_scene::a11y_on(vcx);
    let (left, top, right, bottom) = mlc_ui_kit::test_scene::a11y_rect(vcx, None, mlc_ui_state::PragmaTerms::ACCEPT).expect("the button");
    vcx.simulate_click(point(px((left + right) / 2.), px((top + bottom) / 2.)), Modifiers::default());
    vcx.run_until_parked();
    assert_eq!(rec.updates(), [(atlas.id, AgentPatch { reasoning_effort: Some(Some("pragma".into())), ..Default::default() })]);
}

/// Thinks by default, can be switched off: Off is stored as `none`, On as nothing. As rows and as the switch.
#[gpui::test]
fn thinking_goes_between_none_and_the_default(cx: &mut TestAppContext) {
    for (old, off, on) in [(false, "effort-0", "effort-1"), (true, "thinking", "thinking")] {
        let (store, rec) = setup_with(cx, vec![atlas_model(reasoning(false, Some(true), &[], None))], Vec::new(), old);
        let atlas = atlas(&store, cx);
        let (_chat, vcx) = open(cx, &store);
        picker(vcx);
        for (part, stored) in [(off, Some("none")), (on, None)] {
            click(vcx, part);
            assert_eq!(rec.updates(), [(atlas.id, AgentPatch { reasoning_effort: Some(stored.map(str::to_owned)), ..Default::default() })], "{part}");
            assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.reasoning_effort.clone()).as_deref(), stored);
        }
    }
}

#[gpui::test]
fn fast_is_a_switch_only_where_the_model_has_a_faster_tier(cx: &mut TestAppContext) {
    let mut caps = reasoning(false, None, &["low", "medium", "high"], Some("medium"));
    caps.fast = Some(FastCaps { kind: FastKind::ServiceTier, note: Some("about 2x faster, higher price".into()) });
    let (store, rec) = setup(cx, vec![atlas_model(caps)], Vec::new());
    let atlas = atlas(&store, cx);
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    assert!(shown(vcx, "fast"));
    click(vcx, "fast");
    let [(id, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!(*id, atlas.id);
    assert_eq!(patch.tuning, Some(AgentTuning { speed: Some(Speed::Fast), ..atlas.spec.tuning.clone() }), "the whole tuning goes along, with the speed");
    assert!(patch.model.is_none() && patch.provider.is_none() && patch.reasoning_effort.is_none(), "nothing else changes");

    // No faster tier: no switch, even on the old speed buttons' place.
    let caps = reasoning(false, None, &["low", "medium", "high"], Some("medium"));
    let (store, _rec) = setup(cx, vec![atlas_model(caps)], Vec::new());
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    assert!(!shown(vcx, "fast") && !shown(vcx, "speed-0"));
}

/// A search for a vendor, an id fragment or a provider finds OpenRouter's models under their vendor; choosing one
/// switches the agent to the gateway and carries the effort to the nearest level the new model has.
#[gpui::test]
fn search_finds_models_by_vendor_and_id_and_choosing_carries_the_effort(cx: &mut TestAppContext) {
    let models = vec![
        atlas_model(reasoning(false, None, &["low", "medium", "high"], Some("medium"))),
        gateway("z-ai/glm-5.2", "GLM 5.2", &["low", "high", "max"]),
        gateway("z-ai/glm-5.2-air", "GLM 5.2 Air", &[]),
        gateway("qwen/qwen3.5-9b", "Qwen3.5 9B", &[]),
        gateway("anthropic/claude-sonnet-5", "Claude Sonnet 5", &["low", "high"]),
    ];
    let (store, rec) = setup(cx, models, Vec::new());
    let atlas = atlas(&store, cx);
    let (chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    // Closed vendor sections: the Atlas model, then three headers.
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![0], vec![1, 2, 3]));
    // The vendor's catalog name finds its models, and a query opens the section.
    vcx.simulate_input("z.ai");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![1, 2], vec![0]));
    click(vcx, "choose-model-1");
    let [(id, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!(*id, atlas.id);
    assert_eq!((patch.provider.clone(), patch.model.as_deref()), (Some(ProviderId::OpenRouter), Some("z-ai/glm-5.2")));
    assert_eq!(patch.reasoning_effort, Some(Some("low".into())), "medium is as far from low as from high: the cheaper one");
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // By id fragment and by provider name, in a fresh picker.
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    vcx.simulate_input("qwen3.5");
    assert_eq!(drawn(vcx, "choose-model", 8), vec![1]);
    for _ in 0.."qwen3.5".len() {
        vcx.simulate_keystrokes("backspace");
    }
    vcx.simulate_input("openrouter sonnet");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![1], vec![0]));
}

/// Pragma belongs to the agent, not to the model: a new model never changes it here. mlcd turns it off where it cannot work,
/// and tells the room why.
#[gpui::test]
fn choosing_a_model_leaves_pragma_to_mlcd(cx: &mut TestAppContext) {
    let mut text_only = gateway("z-ai/glm-text", "GLM Text", &["low", "high"]);
    text_only.caps.tools = Some(false);
    let (store, rec) = setup(cx, vec![atlas_model(reasoning(false, None, &["low", "high"], None)), text_only, gateway("z-ai/glm-5.2", "GLM 5.2", &["low", "high"])], Vec::new());
    let atlas = atlas(&store, cx);
    let on = AgentPatch { reasoning_effort: Some(Some("pragma".into())), ..Default::default() };
    rec.mock.handle(Request::UpdateAgent { id: atlas.id, patch: on }).unwrap();
    let (_chat, vcx) = open(cx, &store);
    for (query, model) in [("glm text", "z-ai/glm-text"), ("glm 5.2", "z-ai/glm-5.2")] {
        picker(vcx);
        vcx.simulate_input(query);
        let rows = drawn(vcx, "choose-model", 8);
        click(vcx, leak(format!("choose-model-{}", rows[0])));
        assert_eq!(
            rec.updates(),
            [(atlas.id, AgentPatch { provider: Some(ProviderId::OpenRouter), model: Some(model.into()), ..Default::default() })],
            "{model}"
        );
    }
}

/// A section is a stop of the keyboard cursor while closed: Down reaches its header, Enter opens it, Down and
/// Enter then choose a model of it.
#[gpui::test]
fn the_keyboard_opens_collapsed_vendor_sections_and_chooses_inside_them(cx: &mut TestAppContext) {
    let models = vec![
        atlas_model(ModelCaps::default()),
        gateway("anthropic/claude-sonnet-5", "Claude Sonnet 5", &["low", "high"]),
        gateway("z-ai/glm-5.2", "GLM 5.2", &[]),
    ];
    let (store, rec) = setup(cx, models, Vec::new());
    let (chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![0], vec![1, 2]));
    vcx.simulate_keystrokes("down");
    vcx.simulate_keystrokes("enter");
    assert!(chat.read_with(vcx, |c, _| c.is_model_picker_open()), "Enter on a header opens it and stays");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![0, 2], vec![1, 3]));
    vcx.simulate_keystrokes("down");
    vcx.simulate_keystrokes("enter");
    let [(_, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!((patch.provider.clone(), patch.model.as_deref()), (Some(ProviderId::OpenRouter), Some("anthropic/claude-sonnet-5")));
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));
}

/// 600 models: only the rows in view are drawn, and the cursor still reaches the last one.
#[gpui::test]
fn a_long_list_draws_only_the_visible_rows(cx: &mut TestAppContext) {
    let mut models = vec![atlas_model(ModelCaps::default())];
    models.extend((0..600).map(|i| model(ProviderId::Custom("bulk".into()), &format!("bulk-{i}"), &format!("Bulk {i}"))));
    let (store, _rec) = setup(cx, models, Vec::new());
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    let rows = drawn(vcx, "choose-model", 601);
    assert!(rows.contains(&0) && rows.len() < 20, "{} rows drawn", rows.len());
    vcx.simulate_keystrokes("up");
    assert!(shown(vcx, "choose-model-600"), "the cursor wrapped to the last model and the list followed");
    assert!(!shown(vcx, "choose-model-0"));
}

/// Providers with a key are groups of the rail (OpenRouter first); one without a key is not.
#[gpui::test]
fn providers_with_a_key_are_groups_and_openrouter_lists_vendors(cx: &mut TestAppContext) {
    let models = vec![
        atlas_model(ModelCaps::default()),
        gateway("anthropic/claude-sonnet-5", "Claude Sonnet 5", &[]),
        gateway("z-ai/glm-5.2", "GLM 5.2", &[]),
        model(ProviderId::Hosted("together".into()), "meta-llama/Llama-4", "Llama 4"),
    ];
    let providers = vec![
        keyed(ProviderId::Hosted("together".into()), "Together", ProviderKind::Chat, true),
        keyed(ProviderId::OpenRouter, "OpenRouter", ProviderKind::Gateway, true),
        keyed(ProviderId::Hosted("groq".into()), "Groq", ProviderKind::Chat, false),
    ];
    let (store, _rec) = setup(cx, models, providers);
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    assert_eq!(drawn(vcx, "model-provider", 4), vec![0, 1], "Together and OpenRouter; Groq has no key");
    click(vcx, "model-provider-0");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![], vec![0, 1]), "OpenRouter first: its vendors, closed");
    click(vcx, "model-group-0");
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![1], vec![0, 2]));
    click(vcx, "model-provider-1");
    assert_eq!(drawn(vcx, "choose-model", 8), vec![0], "Together's own models, flat");
}

/// A model that sees images and uses tools.
fn seeing(mut m: ModelInfo) -> ModelInfo {
    m.caps.vision = true;
    m.caps.tools = Some(true);
    m
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.run_until_parked();
    cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"))
}

fn leak(s: String) -> &'static str { Box::leak(s.into_boxed_str()) }

/// The badge of capability `slug` in row `row`, in state `state` (`native`, `provided`).
fn cap(row: usize, slug: &str, state: &str) -> &'static str { leak(format!("model-cap-{row}-{slug}-{state}")) }

/// The badges row `row` shows (`slug-state`).
fn caps_of(cx: &mut VisualTestContext, row: usize) -> Vec<String> {
    let mut out = Vec::new();
    for slug in mlc_ui_kit::CAP_SLUGS {
        for state in ["native", "provided"] {
            if shown(cx, cap(row, slug, state)) {
                out.push(format!("{slug}-{state}"));
            }
        }
    }
    out
}

fn hover(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_mouse_move(at, None, Modifiers::none());
    cx.executor().advance_clock(Duration::from_secs(1));
    redraw(cx);
}

/// Atlas sees, a lab model does not (Malachite's vision helper reads for it, a dimmer badge), and OpenRouter has one
/// model that sees per vendor.
fn mixed_models() -> Vec<ModelInfo> {
    let lab = ProviderId::Custom("lab".into());
    vec![
        atlas_model(ModelCaps { vision: true, tools: Some(true), ..Default::default() }),
        model(lab.clone(), "lab-text", "Lab Text"),
        seeing(model(lab, "lab-eye", "Lab Eye")),
        seeing(gateway("anthropic/claude-sonnet-5", "Claude Sonnet 5", &["low", "high"])),
        gateway("z-ai/glm-5.2", "GLM 5.2", &[]),
        seeing(gateway("z-ai/glm-5.2v", "GLM 5.2V", &[])),
    ]
}

/// The Vision chip keeps the models that see images themselves: fewer rows, every one with its native image badge.
/// Like a query it opens the vendor sections, and the keyboard skips their headers. Each opening starts without
/// filters; a filter that leaves nothing says so and clears.
#[gpui::test]
fn the_vision_filter_keeps_models_that_see_and_the_keyboard_skips_headers(cx: &mut TestAppContext) {
    let (store, rec) = setup(cx, mixed_models(), Vec::new());
    let atlas = atlas(&store, cx);
    let (chat, vcx) = open(cx, &store);
    assert!(store.read_with(vcx, |s, _| s.harness_services().is_some_and(|h| h.vision_helper.is_some()) && !s.capabilities_estimated()));
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    // Every model: Atlas, the two lab models, then OpenRouter's vendors, closed.
    assert_eq!((drawn(vcx, "choose-model", 8), drawn(vcx, "model-group", 8)), (vec![0, 1, 2], vec![3, 4]));
    assert!(shown(vcx, cap(0, "image_in", "native")) && shown(vcx, cap(2, "image_in", "native")));
    assert!(shown(vcx, cap(1, "image_in", "provided")) && !shown(vcx, cap(1, "image_in", "native")), "the helper reads images for it");
    assert!(shown(vcx, cap(0, "tools", "native")));
    // The badges sit inside the row, which keeps its height.
    let row = bounds(vcx, "choose-model-0");
    assert_eq!(row.size.height, px(38.), "ROW_H 42 less the frame's 4");
    let badge = bounds(vcx, cap(0, "image_in", "native"));
    assert!(badge.top() >= row.top() && badge.bottom() <= row.bottom(), "{badge:?} spills out of {row:?}");
    assert!(!shown(vcx, "clear-filters"));

    click(vcx, "cap-filter-vision");
    // Atlas, Lab Eye, and one model under each (open, unclickable) vendor header.
    let rows = drawn(vcx, "choose-model", 8);
    assert_eq!((rows.clone(), drawn(vcx, "model-group", 8)), (vec![0, 1, 3, 5], vec![2, 4]));
    for i in rows {
        assert!(shown(vcx, cap(i, "image_in", "native")), "row {i} does not see natively: {:?}", caps_of(vcx, i));
    }
    assert!(shown(vcx, "clear-filters") && shown(vcx, "picker-scope"));
    assert!(chat.read_with(vcx, |c, _| c.is_model_picker_open()));
    // Down from Atlas: Lab Eye, Claude Sonnet 5 (past the Anthropic header), GLM 5.2V (past Z.AI's).
    vcx.simulate_keystrokes("down down down");
    vcx.simulate_keystrokes("enter");
    let [(id, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!(*id, atlas.id);
    assert_eq!((patch.provider.clone(), patch.model.as_deref()), (Some(ProviderId::OpenRouter), Some("z-ai/glm-5.2v")));
    assert!(!chat.read_with(vcx, |c, _| c.is_model_picker_open()));

    // A new opening has no filter on (Z.AI, the vendor of the agent's model now, starts open).
    picker(vcx);
    assert!(!shown(vcx, "clear-filters"));
    click(vcx, "favorites");
    click(vcx, "favorites");
    let every = vec![0, 1, 2, 5];
    assert_eq!(drawn(vcx, "choose-model", 8), every);
    // Nobody hears audio: the list says so, and the button clears the filters.
    click(vcx, "cap-filter-audio");
    assert!(drawn(vcx, "choose-model", 8).is_empty() && shown(vcx, "no-match-clear"));
    click(vcx, "no-match-clear");
    assert!(!shown(vcx, "no-match-clear") && !shown(vcx, "clear-filters"));
    assert_eq!(drawn(vcx, "choose-model", 8), every, "every model again");
    // The strip's Clear turns two filters off at once.
    click(vcx, "cap-filter-vision");
    click(vcx, "cap-filter-tools");
    assert_eq!(drawn(vcx, "choose-model", 8), vec![0, 1, 3, 5]);
    click(vcx, "clear-filters");
    assert_eq!(drawn(vcx, "choose-model", 8), every);
}

/// A badge explains itself on hover; the rest of the row lists every capability of the model.
#[gpui::test]
fn badges_and_rows_have_tooltips(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx, mixed_models(), Vec::new());
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    redraw(vcx);
    assert!(vcx.debug_bounds("cap-tip").is_none() && vcx.debug_bounds("model-tip").is_none());
    let badge = bounds(vcx, cap(1, "image_in", "provided"));
    hover(vcx, badge.center());
    assert!(vcx.debug_bounds("cap-tip").is_some(), "the badge's own tooltip");
    assert!(vcx.debug_bounds("model-tip").is_none(), "one tooltip at a time");
    // The provider mark at the row's start has no tooltip of its own: the row's shows.
    let row = bounds(vcx, "choose-model-1");
    hover(vcx, point(row.left() + px(14.), row.center().y));
    let tip = vcx.debug_bounds("model-tip").expect("the row's tooltip");
    assert!(vcx.debug_bounds("cap-tip").is_none());
    assert!(tip.size.height > row.size.height, "a title, the numbers and a line per state: {:?}", tip.size);
    hover(vcx, point(px(5.), px(5.)));
    assert!(vcx.debug_bounds("model-tip").is_none(), "gone when the pointer leaves");
}

/// The badges row `row` shows, left to right; each lies inside the row, the "+n" too.
fn assert_inside(cx: &mut VisualTestContext, row: usize) -> Vec<String> {
    let frame = bounds(cx, leak(format!("choose-model-{row}")));
    let mut shown = Vec::new();
    for slug in mlc_ui_kit::CAP_SLUGS {
        for state in ["native", "provided"] {
            if let Some(b) = cx.debug_bounds(cap(row, slug, state)) {
                assert!(b.left() >= frame.left() && b.right() <= frame.right(), "row {row}: {slug} at {b:?} spills out of {frame:?}");
                shown.push((b.left(), format!("{slug}-{state}")));
            }
        }
    }
    if let Some(b) = cx.debug_bounds(leak(format!("model-caps-more-{row}"))) {
        assert!(b.right() <= frame.right(), "row {row}: +n at {b:?} spills out of {frame:?}");
    }
    shown.sort_by(|a, b| f32::from(a.0).total_cmp(&f32::from(b.0)));
    shown.into_iter().map(|(_, c)| c).collect()
}

/// In a narrow picker a row shows at most four badges, what the model does itself first, and counts the rest; the
/// filter chips wrap instead of hiding.
#[gpui::test]
fn a_narrow_picker_shows_four_badges_and_counts_the_rest(cx: &mut TestAppContext) {
    let (store, _rec) = setup(cx, mixed_models(), Vec::new());
    let (_chat, vcx) = open(cx, &store);
    vcx.simulate_resize(size(px(560.), px(900.)));
    vcx.run_until_parked();
    picker(vcx);
    click(vcx, "favorites");
    click(vcx, "favorites");
    redraw(vcx);
    let lab = assert_inside(vcx, 1);
    assert_eq!(lab.len(), 4, "{lab:?}");
    assert!(lab.iter().any(|c| c == "tools-native"), "what the model does itself comes first: {lab:?}");
    assert!(shown(vcx, "model-caps-more-1"), "Lab Text has more than four: {lab:?}");
    assert_eq!(bounds(vcx, "choose-model-1").size.height, px(38.));
    // Every filter chip is on screen, inside the list's column.
    let right = bounds(vcx, "picker-scope").right() + px(4.);
    for slug in ["vision", "files", "audio", "tools", "search", "reasoning", "images", "free"] {
        let chip = bounds(vcx, leak(format!("cap-filter-{slug}")));
        assert!(chip.size.width > px(0.) && chip.right() <= right, "{slug}: {chip:?} past {right:?}");
    }
}

/// Rows fill the list (the stars line up) and their badges never spill out, however long the words before them: the
/// ones that do not fit are counted, what the model does itself kept first.
#[gpui::test]
fn badges_that_do_not_fit_are_counted(cx: &mut TestAppContext) {
    let pricey = |id: &str, name: &str| {
        let mut m = seeing(gateway(id, name, &["low", "medium", "high"]));
        m.context_window = 1_000_000;
        m.caps.price = Some(ModelPrice { input: Some(15.), output: Some(75.), cache_read: None });
        m.caps.intelligence = Some(71.);
        m.caps.native.set(capability::Capability::StructuredOutput, capability::NativeFact::yes(capability::FactSource::Backend));
        m
    };
    let models = vec![
        atlas_model(ModelCaps { vision: true, tools: Some(true), ..Default::default() }),
        pricey("anthropic/claude-opus-5", "Claude Opus 5"),
        pricey("anthropic/claude-opus-5-fast", "Claude Opus 5 Fast"),
    ];
    for wide in [1100., 560.] {
        let (store, _rec) = setup(cx, models.clone(), Vec::new());
        let (_chat, vcx) = open(cx, &store);
        vcx.simulate_resize(size(px(wide), px(900.)));
        vcx.run_until_parked();
        picker(vcx);
        click(vcx, "favorites");
        click(vcx, "favorites");
        click(vcx, "cap-filter-vision");
        // Atlas, then the Anthropic header and its two models.
        assert_eq!(drawn(vcx, "choose-model", 4), vec![0, 2, 3], "{wide}");
        let stars: Vec<_> = [0, 2, 3].into_iter().map(|i| bounds(vcx, leak(format!("star-{i}"))).right()).collect();
        assert!(stars.iter().all(|r| *r == stars[0]), "{wide}: the stars line up: {stars:?}");
        let opus = assert_inside(vcx, 2);
        assert!(shown(vcx, "model-caps-more-2"), "{wide}: Opus has more badges than room: {opus:?}");
        assert!(opus.len() >= 3, "{wide}: {opus:?}");
        assert!(opus.iter().take(3).all(|c| c.ends_with("-native")), "{wide}: natives first: {opus:?}");
        assert_inside(vcx, 0);
        assert_inside(vcx, 3);
    }
}
