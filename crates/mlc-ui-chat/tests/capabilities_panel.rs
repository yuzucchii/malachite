//! The Capabilities block of an agent's inspector against the seeded MockSource (docs/specs/capabilities.md §1):
//! what the seed agents' models do and who does it, the rows and the strip, the way to Settings for a gap a setting
//! closes, the panel following the agent's model and the helper settings, and an mlcd that cannot answer (the store's
//! estimate, captioned). No agent turns, no network.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{AppContext as _, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext};
use mlc_protocol::capability::{Capability, HelperChoice, Resolution};
use mlc_protocol::*;
use mlc_ui_chat::{CapabilitiesPanel, PerformancePanel};
use mlc_ui_state::{AppStore, BoxFuture, CapState, ContextMenu, DataSource, MockOptions, MockSource, SourceEvent, Surface};

/// Same fixed home as the other tests of this crate (the mock source never writes there).
fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

/// How the wrapped mock answers the capabilities requests.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Daemon {
    /// Like a current mlcd.
    Current,
    /// Says `capabilities.v1` in its handshake but answers "unsupported request" (a stub, or a build mix-up).
    Refuses,
    /// Predates the handshake: no build, so no `capabilities.v1`.
    Old,
}

/// MockSource that counts `ResolveCapabilities` and can play an mlcd without the capabilities requests.
struct Rig {
    mock: MockSource,
    daemon: Daemon,
    resolves: AtomicUsize,
}

impl DataSource for Rig {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let capabilities = matches!(request, Request::HarnessServices | Request::ResolveCapabilities { .. });
        if matches!(request, Request::ResolveCapabilities { .. }) {
            self.resolves.fetch_add(1, Ordering::SeqCst);
        }
        if capabilities && self.daemon != Daemon::Current {
            return Box::pin(async { Err("BadRequest: unsupported request (unknown variant `resolve_capabilities`)".to_string()) });
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> mlc_ui_state::ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "capabilities" }
    fn daemon_build(&self) -> Option<BuildInfo> { if self.daemon == Daemon::Old { None } else { self.mock.daemon_build() } }
}

fn setup(cx: &mut TestAppContext, daemon: Daemon) -> (Entity<AppStore>, Arc<Rig>) {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let rig = Arc::new(Rig { mock, daemon, resolves: AtomicUsize::new(0) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        AppStore::init(rig.clone(), cx)
    });
    for _ in 0..2000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.agents.len() >= 4 && !s.models.is_empty()) {
            return (store, rig);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store did not load");
}

fn agent_named(cx: &mut TestAppContext, store: &Entity<AppStore>, name: &str) -> AgentId {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).map(|a| a.id)).unwrap_or_else(|| panic!("no agent {name}"))
}

fn wait(vcx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..2000 {
        vcx.run_until_parked();
        if done(vcx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

/// The panel's answer for `cap`, once there is one.
fn state(vcx: &mut VisualTestContext, panel: &Entity<CapabilitiesPanel>, cap: Capability) -> Option<Resolution> {
    panel.read_with(vcx, |p, _| p.answer().and_then(|a| a.get(cap)).map(|i| i.resolution.clone()))
}

fn drawn(vcx: &mut VisualTestContext, selector: &str) -> bool {
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    vcx.debug_bounds(selector).is_some()
}

fn click(vcx: &mut VisualTestContext, selector: &str) {
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    let b = vcx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    vcx.simulate_click(b.center(), Modifiers::default());
    vcx.run_until_parked();
}

/// A panel for `agent` in its own window, with its first answer.
fn panel_for(cx: &mut TestAppContext, agent: AgentId) -> (Entity<CapabilitiesPanel>, &mut VisualTestContext) {
    let (panel, vcx) = cx.add_window_view(|_, cx| CapabilitiesPanel::new(agent, cx));
    wait(vcx, |vcx| panel.read_with(vcx, |p, _| p.answer().is_some() && !p.is_loading()));
    (panel, vcx)
}

/// Menus opened through the app's handler.
type Menus = Rc<RefCell<Vec<(Surface, Point<Pixels>)>>>;

fn record_menus(cx: &mut TestAppContext) -> Menus {
    let menus = Menus::default();
    let m = menus.clone();
    cx.update(|cx| cx.set_global(ContextMenu(Rc::new(move |surface, at, _, _| m.borrow_mut().push((surface, at))))));
    menus
}

/// Atlas runs GPT-5 Codex on ChatGPT: it sees images itself. Folded, the panel is a strip of badges; open, a row per
/// capability with who does it, and the line the agent is told.
#[gpui::test]
fn a_codex_agent_sees_images_itself(cx: &mut TestAppContext) {
    let (store, _) = setup(cx, Daemon::Current);
    let atlas = agent_named(cx, &store, "Atlas");
    let quill = agent_named(cx, &store, "Quill");
    let (panel, vcx) = panel_for(cx, atlas);
    let answer = panel.read_with(vcx, |p, _| p.answer().cloned()).unwrap();
    assert!(!answer.estimated, "the daemon answered");
    assert_eq!(answer.items.len(), Capability::ALL.len());
    assert!(answer.is_native(Capability::ImageIn) && answer.is_native(Capability::FileIn));

    // Folded by default: the strip, no rows.
    assert!(!panel.read_with(vcx, |p, _| p.is_open()));
    assert!(drawn(vcx, "caps-strip"));
    assert!(drawn(vcx, "cap-image_in"), "the image badge is in the strip");
    assert!(!drawn(vcx, "cap-row-image_in"));
    assert!(!drawn(vcx, "caps-estimated"));

    // Open: every capability has a row; images are native.
    click(vcx, "caps-toggle");
    assert!(panel.read_with(vcx, |p, _| p.is_open()));
    for cap in Capability::ALL {
        assert!(drawn(vcx, &format!("cap-row-{}", cap.slug())), "{cap:?} has a row");
    }
    assert!(drawn(vcx, "cap-state-image_in-native"));
    assert!(!drawn(vcx, "caps-strip"));
    // Web search: Brave or Firecrawl through Malachite when the mock holds a key, else a gap with its fix.
    let keyed = store.read_with(vcx, |s, _| s.harness_services().and_then(|h| h.web_search.clone()));
    match keyed {
        Some(via) => {
            assert_eq!(state(vcx, &panel, Capability::WebSearch), Some(Resolution::Malachite { tool: "web_search".into(), via: Some(via) }));
            assert!(drawn(vcx, "cap-state-web_search-provided"));
        }
        None => {
            assert!(drawn(vcx, "cap-state-web_search-unavailable"));
            assert!(drawn(vcx, "cap-fix-web_search"), "a missing key is a setting away");
        }
    }
    assert!(drawn(vcx, "caps-told"));
    let told = panel.read_with(vcx, |p, cx| p.told_text(cx)).unwrap();
    assert!(told.starts_with("Can: see images, read PDFs"), "{told}");
    assert!(!told.starts_with('-'));

    // The choice carries to the next agent's panel (this thread's), and back.
    let next = vcx.update(|_, cx| cx.new(|cx| CapabilitiesPanel::new(quill, cx)));
    assert!(next.read_with(vcx, |p, _| p.is_open()), "opens like the last one");
    click(vcx, "caps-toggle");
    assert!(!panel.read_with(vcx, |p, _| p.is_open()));
    assert!(drawn(vcx, "caps-strip"));
}

/// Quill runs Claude Code: it searches and reads pages with its own WebSearch and WebFetch, so Malachite's web tools
/// are not in its line.
#[gpui::test]
fn a_claude_code_agent_searches_with_its_own_tool(cx: &mut TestAppContext) {
    let (store, _) = setup(cx, Daemon::Current);
    let quill = agent_named(cx, &store, "Quill");
    let (panel, vcx) = panel_for(cx, quill);
    assert_eq!(state(vcx, &panel, Capability::WebSearch), Some(Resolution::Native { via: Some("WebSearch".into()) }));
    assert_eq!(state(vcx, &panel, Capability::WebFetch), Some(Resolution::Native { via: Some("WebFetch".into()) }));
    panel.update(vcx, |p, cx| p.set_open(true, cx));
    assert!(drawn(vcx, "cap-state-web_search-native"));
    assert!(!drawn(vcx, "cap-fix-web_search"));
    let told = panel.read_with(vcx, |p, cx| p.told_text(cx)).unwrap();
    assert!(told.contains("search the web (WebSearch)"), "{told}");
    assert!(!told.contains("web_search") && !told.contains("web_fetch"), "{told}");
}

/// An mlcd that cannot resolve gets the store's estimate, captioned "estimated", and the panel says the agent is told
/// nothing (such an mlcd has no capability line).
#[gpui::test]
fn an_mlcd_that_cannot_answer_shows_an_estimate(cx: &mut TestAppContext) {
    for daemon in [Daemon::Refuses, Daemon::Old] {
        let (store, _) = setup(cx, daemon);
        let atlas = agent_named(cx, &store, "Atlas");
        let (panel, vcx) = panel_for(cx, atlas);
        // A refusal is learnt from the first answer: the estimate follows.
        wait(vcx, |vcx| panel.read_with(vcx, |p, _| p.answer().is_some_and(|a| a.estimated)));
        assert!(store.read_with(vcx, |s, _| s.capabilities_estimated()));
        assert!(drawn(vcx, "caps-estimated"));
        // The estimate still knows what the model reads.
        assert!(matches!(state(vcx, &panel, Capability::ImageIn), Some(Resolution::Native { .. })));
        panel.update(vcx, |p, cx| p.set_open(true, cx));
        assert!(drawn(vcx, "cap-state-image_in-native"));
        assert!(drawn(vcx, "caps-estimated"), "the caption stays with the rows");
        let told = panel.read_with(vcx, |p, cx| p.told_text(cx)).unwrap();
        assert!(told.starts_with("Nothing: this mlcd"), "{told}");
    }
}

/// Bolt's model reads text only: images go to the vision helper. With the helper off the gap shows its fix and a way
/// to Settings; a model that sees takes over; and the panel asks again only when something it depends on changed.
#[gpui::test]
fn the_panel_follows_the_helper_and_the_model(cx: &mut TestAppContext) {
    let (store, rig) = setup(cx, Daemon::Current);
    let menus = record_menus(cx);
    let bolt = agent_named(cx, &store, "Bolt");
    let (panel, vcx) = panel_for(cx, bolt);
    match state(vcx, &panel, Capability::ImageIn) {
        Some(Resolution::Malachite { tool, via }) => {
            assert_eq!(tool, "read_file");
            assert!(via.is_some_and(|v| v.contains("vision helper")));
        }
        other => panic!("images through the helper: {other:?}"),
    }
    panel.update(vcx, |p, cx| p.set_open(true, cx));
    assert!(drawn(vcx, "cap-state-image_in-provided"));

    // Unrelated store changes ask nothing.
    let asked = rig.resolves.load(Ordering::SeqCst);
    let first = store.read_with(vcx, |s, _| s.categories.first().map(|c| c.id));
    store.update(vcx, |s, cx| s.select_category(first, cx));
    store.update(vcx, |_, cx| cx.notify());
    for _ in 0..20 {
        vcx.run_until_parked();
    }
    assert_eq!(rig.resolves.load(Ordering::SeqCst), asked, "no question without a change");

    // The helper off: images are a gap a setting closes.
    let off = store.update(vcx, |s, cx| s.set_vision_helper(HelperChoice::Off, cx));
    off.detach();
    wait(vcx, |vcx| matches!(state(vcx, &panel, Capability::ImageIn), Some(Resolution::Unavailable { .. })));
    assert!(drawn(vcx, "cap-state-image_in-unavailable"));
    assert!(drawn(vcx, "cap-fix-image_in"));
    click(vcx, "cap-fix-image_in");
    let opened = std::mem::take(&mut *menus.borrow_mut());
    assert_eq!(opened.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>(), [Surface::Settings("Models".into())], "Settings opens on the page the fix names");
    // Nothing gives a model tools: that gap has no way to Settings.
    assert!(!drawn(vcx, "cap-fix-tools"));

    // A model that sees: native.
    let mut a = store.read_with(vcx, |s, _| s.agents[&bolt].clone());
    a.spec.model = "grok-4".into();
    rig.mock.emit(Event::AgentUpserted(a));
    wait(vcx, |vcx| matches!(state(vcx, &panel, Capability::ImageIn), Some(Resolution::Native { .. })));
    assert!(drawn(vcx, "cap-state-image_in-native"));
    assert!(!drawn(vcx, "cap-fix-image_in"));
    let chips = panel.read_with(vcx, |p, _| mlc_ui_state::chips(p.answer().unwrap()));
    assert_eq!(chips.iter().find(|c| c.cap == Capability::ImageIn).map(|c| c.state), Some(CapState::Native));
}

/// In the inspector the block sits between the Soul and the Performance numbers.
#[gpui::test]
fn the_inspector_shows_capabilities_under_the_soul(cx: &mut TestAppContext) {
    let (store, _) = setup(cx, Daemon::Current);
    let atlas = agent_named(cx, &store, "Atlas");
    let (_panel, vcx) = cx.add_window_view(|_, cx| PerformancePanel::new(atlas, cx));
    wait(vcx, |vcx| vcx.debug_bounds("caps-strip").is_some());
    let soul = vcx.debug_bounds("soul-empty").expect("the soul block");
    let caps = vcx.debug_bounds("caps-panel").expect("the capabilities block");
    assert!(soul.bottom() <= caps.top(), "under the soul: {soul:?} {caps:?}");
}
