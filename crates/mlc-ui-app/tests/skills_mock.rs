//! The whole app on the showcase mock (`malachite --mock`): Sage's `#skills-lab` reaches the cards, the Skills panel,
//! the toolbar and the badge through the real store, and answers go back to the mock and come back as events.

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::skills::SkillState;
use mlc_protocol::{AgentId, Room};
use mlc_ui_app::MalachiteRoot;
use mlc_ui_chat::chat::{GRANT_LOAD_SELECTOR, PENDING_CARDS_SELECTOR, REVIEW_PANEL_SELECTOR, review_selector};
use mlc_ui_state::{AppStore, MockOptions, MockSeed, MockSource};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-skills-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..600 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

/// The app on the showcase, Sage's room selected and her shelf and cards loaded.
fn showcase(cx: &mut TestAppContext) -> (Entity<AppStore>, AgentId, Room) {
    test_home();
    let store = cx.update(|cx| {
        let src = MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }, MockSeed::Showcase);
        mlc_ui_app::init(Arc::new(src), cx)
    });
    pump(cx, &store, |s| s.agents.values().any(|a| a.spec.name == "Sage"));
    let (agent, room) = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Sage").map(|a| (a.id, a.room)).unwrap());
    cx.update(|cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)));
    pump(cx, &store, |s| s.skills_for(agent).len() == 7 && s.pending_decisions_in(room).len() == 3);
    (store, agent, room)
}

fn open_root(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1500.), px(1000.)));
    vcx.run_until_parked();
    (root, vcx)
}

#[gpui::test]
fn sage_is_waiting_for_the_owner_and_the_badge_counts_each_ask_once(cx: &mut TestAppContext) {
    let (store, agent, room) = showcase(cx);
    store.read_with(cx, |s, _| {
        assert_eq!(s.pending_decisions_in(room).len(), 3, "a grant, a plan and a question");
        assert!(s.room_needs_attention(room), "the room is marked");
        // Bolt's permission, Sage's command asked three times (one), three cards.
        assert_eq!(s.pending_attention_count(None), 1 + 1 + 3, "the same request asked again counts once");
        let cmds = s.skill_commands_for(agent);
        assert!(cmds.iter().any(|c| c.slash() == "/pdf-tools:extract"), "the loaded skill's commands feed the composer: {cmds:?}");
        assert!(cmds.iter().all(|c| c.skill == "pdf-tools"), "a held or blocked skill offers none");
        assert_eq!(s.shelf_summary(agent).chip().as_deref().map(|c| c.contains("7")), Some(true));
    });
    let (_root, vcx) = open_root(cx);
    for _ in 0..3 {
        vcx.run_until_parked();
    }
    assert!(vcx.debug_bounds(PENDING_CARDS_SELECTOR).is_some(), "the waiting cards sit above the composer");
    assert!(vcx.debug_bounds("chat-status-review").is_some(), "the toolbar says Review (a held permission), not Idle");
}

#[gpui::test]
fn loading_from_the_grant_card_answers_the_mock_and_the_skill_loads(cx: &mut TestAppContext) {
    let (store, agent, room) = showcase(cx);
    let (_root, vcx) = open_root(cx);
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    // Three cards wait as slim bars above the composer; Review opens the grant card in the review panel, where its
    // Load button is in view (its footer is pinned).
    assert!(vcx.debug_bounds(GRANT_LOAD_SELECTOR).is_none(), "the bars do not carry the answer buttons");
    let review = vcx.debug_bounds(Box::leak(review_selector("skill").into_boxed_str())).expect("the grant card's Review button");
    vcx.simulate_click(review.center(), Modifiers::default());
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    let load = vcx.debug_bounds(GRANT_LOAD_SELECTOR).expect("the grant card is on screen");
    let panel = vcx.debug_bounds(REVIEW_PANEL_SELECTOR).expect("the review panel");
    assert!(panel.contains(&load.center()), "the answer button is inside the panel: {load:?} in {panel:?}");
    store.read_with(vcx, |s, _| assert_eq!(s.skill(agent, "web-research").map(|e| e.state), Some(SkillState::Held)));
    vcx.simulate_click(load.center(), Modifiers::default());
    pump(vcx, &store, |s| s.skill(agent, "web-research").is_some_and(|e| e.state == SkillState::Loaded));
    store.read_with(vcx, |s, _| {
        assert_eq!(s.pending_decisions_in(room).len(), 2, "the plan and the question still wait");
        let e = s.skill(agent, "web-research").unwrap();
        assert!(e.granted.network && e.decision.is_none(), "approved with what it asked for: {:?}", e.granted);
        assert!(s.skill_commands_for(agent).iter().any(|c| c.slash() == "/web-research:search"), "its commands reach the composer");
        assert!(matches!(s.decision(s.pending_decisions_in(room)[0].id).map(|d| d.state.is_pending()), Some(true)));
    });
    // The loaded skill is final: the shelf refuses to take it off.
    let task = store.update(vcx, |s, cx| s.skill_remove(agent, "web-research".into(), cx));
    assert!(vcx.foreground_executor().block_test(task).is_err());
}

#[gpui::test]
fn the_skills_panel_opens_on_sages_shelf_and_a_install_lands_on_it(cx: &mut TestAppContext) {
    let (store, agent, _room) = showcase(cx);
    let (root, vcx) = open_root(cx);
    root.update_in(vcx, |r, window, cx| r.show_kind("skills", window, cx));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("skills-panel").is_some(), "the panel is open and follows the selected room's agent");

    // The panel's own install request reaches the mock and the shelf event comes back.
    let task = store.update(vcx, |s, cx| s.skill_install(agent, "example/csv-tools".into(), None, true, cx));
    let list = vcx.foreground_executor().block_test(task).expect("the install is accepted");
    assert_eq!(list[0].name, "csv-tools");
    pump(vcx, &store, |s| s.skill(agent, "csv-tools").is_some_and(|e| e.state == SkillState::Loaded));
    store.read_with(vcx, |s, _| {
        assert_eq!(s.skills_for(agent).len(), 8);
        assert!(s.skill_commands_for(agent).iter().any(|c| c.slash() == "/csv-tools:run"));
    });

    // A loaded skill cannot be removed from the panel's action either: the store refuses before asking.
    let task = store.update(vcx, |s, cx| s.skill_remove(agent, "csv-tools".into(), cx));
    let e = vcx.foreground_executor().block_test(task).expect_err("loaded skills stay");
    assert!(e.contains("new agent"), "{e}");
}

