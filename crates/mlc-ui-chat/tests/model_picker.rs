//! The model picker follows the data (docs/specs/providers.md §4, §5, §12): the effort section is what the
//! selected model's `caps.reasoning` offers, the Thinking and Fast switches exist only where the model has
//! them, the list groups OpenRouter's models by vendor, searches id, name, vendor and provider, and draws only
//! the rows in view. Changes leave as `UpdateAgent` requests with canonical values.
//!
//! The model list and the providers come from a fixture behind the seeded mock (a recorder), so the picker sees
//! the models a daemon would send. Atlas (OpenAI, `gpt-5-codex`, effort medium) is the agent of `#general`; its
//! model is the one whose caps each test replaces. The picker is `deferred`: controls are found by element id.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Entity, Focusable as _, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::reasoning::FastKind;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

struct Recorder {
    mock: MockSource,
    seen: Mutex<Vec<Request>>,
    models: Vec<ModelInfo>,
    providers: Vec<ProviderState>,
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
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()), models, providers });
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

/// Which parts of the reasoning section are drawn for a model with `caps`.
fn sections(cx: &mut TestAppContext, caps: ModelCaps) -> (usize, bool, bool) {
    let (store, _rec) = setup(cx, vec![atlas_model(caps)], Vec::new());
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    (drawn(vcx, "effort", 12).len(), shown(vcx, "thinking"), shown(vcx, "fast"))
}

#[gpui::test]
fn five_levels_that_can_be_switched_off_show_off_and_every_level(cx: &mut TestAppContext) {
    let caps = reasoning(false, None, &["low", "medium", "high", "xhigh", "max"], Some("high"));
    assert_eq!(sections(cx, caps), (6, false, false));
}

#[gpui::test]
fn three_levels_without_off_show_only_the_levels(cx: &mut TestAppContext) {
    let caps = reasoning(true, None, &["low", "high", "max"], Some("high"));
    assert_eq!(sections(cx, caps), (3, false, false), "a model that cannot be switched off has no Off row");
}

#[gpui::test]
fn a_switch_only_model_gets_a_thinking_switch_instead_of_rows(cx: &mut TestAppContext) {
    let caps = reasoning(false, Some(true), &[], None);
    assert_eq!(sections(cx, caps), (0, true, false));
}

#[gpui::test]
fn a_mandatory_switch_only_model_and_a_model_without_reasoning_show_no_controls(cx: &mut TestAppContext) {
    assert_eq!(sections(cx, reasoning(true, None, &[], None)), (0, false, false), "always thinking: nothing to choose");
}

#[gpui::test]
fn a_model_that_cannot_reason_shows_no_effort_section(cx: &mut TestAppContext) {
    assert_eq!(sections(cx, ModelCaps::default()), (0, false, false));
}

#[gpui::test]
fn choosing_a_level_sends_the_canonical_value_and_the_model_default_clears_it(cx: &mut TestAppContext) {
    let caps = reasoning(false, None, &["low", "medium", "high", "xhigh", "max"], Some("high"));
    let (store, rec) = setup(cx, vec![atlas_model(caps)], Vec::new());
    let atlas = atlas(&store, cx);
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    let effort = |rec: &Recorder| {
        let [(id, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
        assert_eq!(*id, atlas.id);
        assert_eq!((patch.provider.clone(), patch.model.as_deref()), (Some(ProviderId::OpenAi), Some("gpt-5-codex")));
        patch.reasoning_effort.clone()
    };
    // Off, Low, Medium (in force), High (default), Extra high, Max.
    click(vcx, "effort-4");
    assert_eq!(effort(&rec), Some(Some("xhigh".into())));
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.reasoning_effort.clone()).as_deref(), Some("xhigh"));
    click(vcx, "effort-0");
    assert_eq!(effort(&rec), Some(Some("none".into())), "Off is the value `none`");
    click(vcx, "effort-3");
    assert_eq!(effort(&rec), Some(None), "the model's own default is stored as no choice");
    // What is in force is not a button.
    click(vcx, "effort-3");
    assert!(rec.updates().is_empty());
}

#[gpui::test]
fn the_thinking_switch_flips_between_none_and_the_default(cx: &mut TestAppContext) {
    // Thinks by default, can be switched off: Off is stored as `none`, On as nothing.
    let (store, rec) = setup(cx, vec![atlas_model(reasoning(false, Some(true), &[], None))], Vec::new());
    let atlas = atlas(&store, cx);
    let (_chat, vcx) = open(cx, &store);
    picker(vcx);
    click(vcx, "thinking");
    let [(_, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!(patch.reasoning_effort, Some(Some("none".into())));
    assert_eq!(store.read_with(vcx, |s, _| s.agents[&atlas.id].spec.reasoning_effort.clone()).as_deref(), Some("none"));
    click(vcx, "thinking");
    let [(_, patch)] = &rec.updates()[..] else { panic!("one UpdateAgent") };
    assert_eq!(patch.reasoning_effort, Some(None));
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
