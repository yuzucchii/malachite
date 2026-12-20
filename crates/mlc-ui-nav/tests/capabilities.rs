//! What a model can do, in the spawn and edit dialogs and on an agent's card (docs/specs/capabilities.md §1), and the
//! Waiting dot of an agent on hold (docs/specs/usage.md §5). Headless GPUI on a MockSource: nothing touches the disk,
//! a daemon or the network.

use gpui::{Bounds, Context, Entity, IntoElement, Modifiers, Pixels, Render, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size};
use mlc_protocol::capability::fixes;
use mlc_protocol::usage::{HoldReason, UsageHold};
use mlc_protocol::*;
use mlc_ui_nav::*;
use mlc_ui_state::{AppStore, CapState, MockOptions, MockSource};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

struct Root {
    agents: Entity<AgentsWidget>,
    overlay: Entity<NavOverlay>,
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().child(div().w(px(420.)).h_full().child(self.agents.clone())).child(self.overlay.clone())
    }
}

fn setup(cx: &mut TestAppContext) -> (Entity<Root>, Entity<AppStore>, Arc<MockSource>, &mut VisualTestContext) {
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(src.clone(), cx);
        mlc_ui_nav::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && !s.agents.is_empty());
    store.update(cx, |s, cx| s.refresh_providers(true, cx).detach());
    pump(cx, &store, |s| s.providers.loaded && s.harness_services().is_some());
    let (root, cx) = cx.add_window_view(|window, cx| Root {
        agents: cx.new(|cx| AgentsWidget::new(Value::Null, window, cx)),
        overlay: mlc_ui_nav::overlay(cx),
    });
    cx.run_until_parked();
    (root, store, src, cx)
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

/// Let the debounce pass and the answers land until `done`.
fn settle(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..200 {
        cx.executor().advance_clock(CapabilitiesBlock::DEBOUNCE + Duration::from_millis(50));
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<Bounds<Pixels>> {
    cx.run_until_parked();
    cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
}

fn spawn_dialog(cx: &mut VisualTestContext, store: &Entity<AppStore>) -> Entity<SpawnAgentDialog> {
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    cx.update(|_, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: None }, cx));
    cx.run_until_parked();
    let Some(ActiveDialog::Spawn(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("spawn dialog") };
    dlg
}

/// Pick a provider and a model the way the controls do.
fn choose(cx: &mut VisualTestContext, dlg: &Entity<SpawnAgentDialog>, provider: &str, model: &str) {
    dlg.update(cx, |d, cx| {
        d.provider_select().update(cx, |p, cx| assert!(p.set_selected_value(provider, cx), "{provider} is offered"));
        d.on_provider_changed(cx);
        d.model_input().update(cx, |m, cx| m.set_text(model, cx));
    });
    cx.run_until_parked();
}

fn block(cx: &mut VisualTestContext, dlg: &Entity<SpawnAgentDialog>) -> Entity<CapabilitiesBlock> { dlg.read_with(cx, |d, _| d.capabilities().clone()) }

fn row(cx: &mut VisualTestContext, block: &Entity<CapabilitiesBlock>, cap: Capability) -> Option<(CapState, String)> {
    block.read_with(cx, |b, _| b.row(cap))
}

/// Settled on `model` (mlcd answered for it).
fn settled_on(cx: &mut VisualTestContext, block: &Entity<CapabilitiesBlock>) {
    let b = block.clone();
    settle(cx, move |cx| b.read_with(cx, |b, _| b.is_settled() && !b.is_loading()));
}

#[gpui::test]
fn the_spawn_dialog_says_what_the_model_can_do(cx: &mut TestAppContext) {
    let (_root, store, _src, cx) = setup(cx);
    let dlg = spawn_dialog(cx, &store);
    let caps = block(cx, &dlg);
    choose(cx, &dlg, "custom:mock", "echo");
    settled_on(cx, &caps);
    assert!(bounds(cx, "nav-caps").is_some(), "the block is drawn");
    // Echo reads text only: Auto's vision helper describes images for it.
    let (state, reason) = row(cx, &caps, Capability::ImageIn).unwrap();
    assert_eq!(state, CapState::Provided);
    assert!(reason.starts_with("read_file · ") && reason.ends_with("(vision helper)"), "{reason}");

    // No helper describes images any more (changed while the dialog is open): echo cannot see them, and the block
    // says where to fix it.
    store.update(cx, |s, cx| s.set_vision_helper(HelperChoice::Off, cx).detach());
    pump_v(cx, &store, |s| s.harness_services().is_some_and(|h| h.vision_helper.is_none()));
    let b = caps.clone();
    settle(cx, move |cx| b.read_with(cx, |b, _| !b.is_loading() && b.row(Capability::ImageIn).is_some_and(|(s, _)| s == CapState::Unavailable)));
    // Folded by default: one summary line, no groups.
    assert!(!caps.read_with(cx, |b, _| b.is_open()));
    assert!(bounds(cx, "nav-caps-summary").is_some());
    assert!(bounds(cx, "nav-caps-group-native").is_none());
    let summary = caps.read_with(cx, |b, _| b.summary()).unwrap();
    assert!(summary.starts_with("Native: "), "{summary}");
    assert!(summary.contains("Unavailable: ") && summary.contains("images"), "{summary}");

    // Open: three groups, one row each with its reason.
    caps.update(cx, |b, cx| b.set_open(true, cx));
    assert!(bounds(cx, "nav-caps-group-native").is_some());
    assert!(bounds(cx, "nav-caps-group-unavailable").is_some());
    assert!(bounds(cx, "nav-caps-image_in").is_some());
    assert!(bounds(cx, "nav-caps-image_in-unavailable").is_some(), "image_in sits in Unavailable");
    let (state, reason) = row(cx, &caps, Capability::ImageIn).unwrap();
    assert_eq!(state, CapState::Unavailable);
    assert_eq!(reason, fixes::VISION_HELPER);
    assert!(reason.contains("Settings"), "the reason names where to fix it: {reason}");
    assert_eq!(row(cx, &caps, Capability::Tools).unwrap().0, CapState::Native);
    assert!(bounds(cx, "nav-caps-tools-native").is_some());

    // Claude Code searches the web with its own tool.
    choose(cx, &dlg, "claude-code", "sonnet");
    settled_on(cx, &caps);
    let (state, reason) = row(cx, &caps, Capability::WebSearch).unwrap();
    assert_eq!(state, CapState::Native, "{reason}");
    assert_eq!(reason, "Uses its own WebSearch tool");
    assert!(bounds(cx, "nav-caps-web_search-native").is_some());
    assert_eq!(row(cx, &caps, Capability::ImageIn).unwrap().0, CapState::Native, "Claude sees images itself");
    // The block stays open across a model change; Less folds it again.
    assert!(caps.read_with(cx, |b, _| b.is_open()));
    caps.update(cx, |b, cx| b.set_open(false, cx));
    assert!(bounds(cx, "nav-caps-group-native").is_none());
    assert!(bounds(cx, "nav-caps-summary").is_some());
}

#[gpui::test]
fn no_model_says_so_and_a_stale_answer_is_dropped(cx: &mut TestAppContext) {
    let (_root, store, _src, cx) = setup(cx);
    let dlg = spawn_dialog(cx, &store);
    let caps = block(cx, &dlg);
    choose(cx, &dlg, "custom:mock", "");
    assert!(bounds(cx, "nav-caps-empty").is_some(), "Choose a model to see what it can do");
    assert!(caps.read_with(cx, |b, _| b.answer().is_none()));

    // A model the store does not list: a skeleton until mlcd answers, then what Malachite adds.
    choose(cx, &dlg, "custom:mock", "not-listed");
    assert!(caps.read_with(cx, |b, _| b.is_loading() && b.answer().is_none()));
    assert!(bounds(cx, "nav-caps-loading").is_some());
    settled_on(cx, &caps);
    assert!(bounds(cx, "nav-caps-loading").is_none());
    assert!(bounds(cx, "nav-caps-unlisted").is_some(), "says what it does itself is not known");

    // Typing through models asks once, for the last: an answer for an earlier one never shows.
    choose(cx, &dlg, "claude-code", "sonnet");
    choose(cx, &dlg, "custom:mock", "echo");
    settled_on(cx, &caps);
    let web = row(cx, &caps, Capability::WebSearch).unwrap().0;
    assert_ne!(web, CapState::Native, "echo's answer, not Claude's");
    // Going back to a model shows the kept answer at once.
    choose(cx, &dlg, "claude-code", "sonnet");
    settled_on(cx, &caps);
    choose(cx, &dlg, "custom:mock", "echo");
    assert!(caps.read_with(cx, |b, _| b.is_settled() && !b.is_loading()), "kept per model");
}

#[gpui::test]
fn the_edit_dialog_shows_the_block(cx: &mut TestAppContext) {
    let (_root, store, _src, cx) = setup(cx);
    let quill = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Quill").map(|a| a.id)).unwrap();
    cx.update(|_, cx| open_dialog(DialogRequest::EditAgent(quill), cx));
    cx.run_until_parked();
    let Some(ActiveDialog::EditAgent(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("edit dialog") };
    let caps = dlg.read_with(cx, |d, _| d.capabilities().clone());
    settled_on(cx, &caps);
    assert!(bounds(cx, "nav-caps").is_some());
    assert!(bounds(cx, "nav-caps-summary").is_some());
    assert_eq!(row(cx, &caps, Capability::WebSearch).unwrap().0, CapState::Native, "Quill is on Claude Code");
    // Changing the model follows.
    dlg.update(cx, |d, cx| d.model_input().update(cx, |m, cx| m.set_text("opus", cx)));
    settled_on(cx, &caps);
    assert!(caps.read_with(cx, |b, _| b.summary().is_some()));
}

/// Making images goes through a spawned image model: the block follows the dialog's "May spawn agents" before it is
/// saved, both ways.
#[gpui::test]
fn image_making_follows_the_may_spawn_choice(cx: &mut TestAppContext) {
    let (_root, store, src, cx) = setup(cx);
    let dlg = spawn_dialog(cx, &store);
    let caps = block(cx, &dlg);
    choose(cx, &dlg, "custom:mock", "echo");
    settled_on(cx, &caps);
    let (state, reason) = row(cx, &caps, Capability::ImageOut).unwrap();
    assert_eq!(state, CapState::Provided, "spawning is on and an image model is set up: {reason}");
    dlg.update(cx, |d, cx| d.edit_tuning(|t, _| t.spawn = Tri::No, cx));
    cx.run_until_parked();
    assert_eq!(row(cx, &caps, Capability::ImageOut), Some((CapState::Unavailable, SPAWN_CHOICE_FIX.to_string())));
    dlg.update(cx, |d, cx| d.edit_tuning(|t, _| t.spawn = Tri::Yes, cx));
    cx.run_until_parked();
    assert_eq!(row(cx, &caps, Capability::ImageOut).unwrap().0, CapState::Provided);

    // An agent saved with spawning off: mlcd answers for it, and the editor's choice is the fix.
    let cat = store.read_with(cx, |s, _| s.categories[0].id);
    let mut spec = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.provider == ProviderId::Custom("mock".into())).unwrap().spec.clone());
    spec.name = "Quiet".into();
    spec.model = "echo".into();
    spec.tuning.spawn = Some(false);
    let Ok(Response::Agent(quiet)) = src.handle(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
    else {
        panic!("Quiet spawned")
    };
    pump_v(cx, &store, |s| s.agents.contains_key(&quiet.id));
    cx.update(|_, cx| open_dialog(DialogRequest::EditAgent(quiet.id), cx));
    cx.run_until_parked();
    let Some(ActiveDialog::EditAgent(edit)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("edit dialog") };
    let caps = edit.read_with(cx, |d, _| d.capabilities().clone());
    settled_on(cx, &caps);
    assert_eq!(row(cx, &caps, Capability::ImageOut), Some((CapState::Unavailable, SPAWN_CHOICE_FIX.to_string())), "not Settings: the choice above");
    edit.update(cx, |d, cx| d.edit_tuning(|t, _| t.spawn = Tri::Auto, cx));
    cx.run_until_parked();
    let (state, reason) = row(cx, &caps, Capability::ImageOut).unwrap();
    assert_eq!(state, CapState::Provided, "Automatic lets it spawn the image model: {reason}");
    assert!(reason.starts_with("spawn_agent"), "{reason}");
}

#[gpui::test]
fn the_footer_stays_on_a_short_window(cx: &mut TestAppContext) {
    let (_root, store, _src, cx) = setup(cx);
    for (w, h) in [(900., 420.), (460., 380.)] {
        cx.simulate_resize(size(px(w), px(h)));
        let dlg = spawn_dialog(cx, &store);
        let caps = block(cx, &dlg);
        choose(cx, &dlg, "claude-code", "sonnet");
        settled_on(cx, &caps);
        for open in [false, true] {
            caps.update(cx, |b, cx| b.set_open(open, cx));
            let footer = bounds(cx, "nav-dialog-footer").expect("footer drawn");
            assert!(footer.size.height > px(20.), "{w}x{h} open={open}: {footer:?}");
            assert!(footer.top() >= px(0.) && footer.bottom() <= px(h), "{w}x{h} open={open}: the footer stays in the window: {footer:?}");
            let block = bounds(cx, "nav-caps").expect("block drawn");
            if !open {
                assert!(block.size.height < px(110.), "folded, it is a heading and a line or two: {block:?}");
            }
            assert!(block.right() <= px(w), "{w}x{h}: the block fits the width: {block:?}");
        }
        cx.update(|_, cx| close_dialog(cx));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn a_card_shows_its_capabilities_and_a_held_agent_waits(cx: &mut TestAppContext) {
    let (root, store, src, cx) = setup(cx);
    cx.simulate_resize(size(px(1000.), px(900.)));
    let agents = root.read_with(cx, |r, _| r.agents.clone());
    let quill = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Quill").map(|a| a.id)).unwrap();
    let listed = cx.update(|_, cx| agents.read(cx).listed(cx));
    assert!(listed.contains(&quill), "{listed:?}");

    // Open Quill's details: its capabilities are one line of badges.
    let toggle = bounds(cx, &format!("agent-details-{quill}")).expect("details button");
    cx.simulate_click(toggle.center(), Modifiers::none());
    settle(cx, |cx| bounds(cx, &format!("agent-caps-{quill}")).is_some() && bounds(cx, "cap-web_search").is_some());
    let line = bounds(cx, &format!("agent-caps-{quill}")).unwrap();
    let card = bounds(cx, &format!("agent-card-{quill}")).unwrap();
    assert!(line.size.height <= px(18.), "one line: {line:?}");
    assert!(line.right() <= card.right(), "inside the card: {line:?} {card:?}");

    // On hold: the Waiting dot and the reason, not Idle (and never Error or Offline).
    let before = store.read_with(cx, |s, _| AgentActivity::of_agent(&s.agents[&quill]));
    assert_ne!(before, AgentActivity::Waiting);
    let mut hold = UsageHold::new(ProviderId::ClaudeCode, "me@example.com", HoldReason::LimitReached, now_ms());
    hold.until_ms = Some(now_ms() + 3_600_000);
    hold.window = Some("five_hour".into());
    src.set_hold(quill, Some(hold));
    pump_v(cx, &store, |s| s.agents.get(&quill).is_some_and(|a| a.meta.hold.is_some()));
    let (activity, label) = store.read_with(cx, |s, _| (AgentActivity::of_agent(&s.agents[&quill]), agent_label_short(&s.agents[&quill])));
    assert_eq!(activity, AgentActivity::Waiting);
    assert_eq!(activity.dot(), mlc_ui_kit::DotStatus::Waiting);
    assert_eq!(label, "waiting");
    let status = store.read_with(cx, |s, _| s.hold_status(quill, now_ms()));
    assert!(status.as_deref().is_some_and(|s| s.starts_with("waiting for")), "{status:?}");
    assert!(bounds(cx, &format!("agent-status-{quill}")).is_some(), "the card says what it waits for");

    // The hold's end puts it back.
    src.set_hold(quill, None);
    pump_v(cx, &store, |s| s.agents.get(&quill).is_some_and(|a| a.meta.hold.is_none()));
    assert_eq!(store.read_with(cx, |s, _| AgentActivity::of_agent(&s.agents[&quill])), before);
}

fn pump_v(cx: &mut VisualTestContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}
