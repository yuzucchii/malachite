//! What is stored of the effort slider when the keyboard moves it (docs/specs/pragma.md §5).

use std::time::Duration;

use gpui::{TestAppContext, VisualTestContext};
use mlc_protocol::pragma::PRAGMA;

use super::*;
use crate::test_stage::{Docked, Stage, agent, bounds, click, dock, pump, refresh, start};

/// Longer than the keyboard rests on a level it only passes, shorter than the slider waits for an answer.
const REST: Duration = Duration::from_millis(600);

/// The chat of atlas with the slider at its first level, which is stored; the slider has the keyboard.
fn at_the_slider(cx: &mut TestAppContext) -> (Docked<'_, ChatWidget>, Arc<Stage>, AgentId) {
    let (store, stage) = start(cx);
    let atlas = agent(&store, cx, "Atlas");
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": atlas.room }), 1100., 700.);
    pump(pane.cx, |cx| store.read_with(cx, |s, _| !s.models.is_empty() && s.pragma.loaded));
    pane.cx.update(|window, _| window.activate_window());
    refresh(pane.cx);
    first_level(pane.cx);
    assert_eq!(stored(&stage, atlas.id), [Some("low".to_string())], "a click is stored at once");
    (pane, stage, atlas.id)
}

/// A click on the left end of the track, which is 132 px wide.
fn first_level(cx: &mut VisualTestContext) {
    let control = bounds(cx, "chat-effort");
    cx.simulate_click(gpui::point(control.right() - px(120.), control.center().y), Default::default());
    refresh(cx);
}

fn keys(cx: &mut VisualTestContext, keys: &str) {
    cx.simulate_keystrokes(keys);
    refresh(cx);
}

fn rest(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(REST);
    refresh(cx);
}

/// Every effort that was sent for `id`, in order.
fn stored(stage: &Stage, id: AgentId) -> Vec<Option<String>> {
    stage.requests(|r| match r {
        Request::UpdateAgent { id: of, patch } if *of == id => patch.reasoning_effort.clone(),
        _ => None,
    })
}

/// The arrows pass every level on the way to Pragma, and its question is answered with no.
#[gpui::test]
fn a_level_on_the_way_to_a_question_that_is_cancelled_is_not_stored(cx: &mut TestAppContext) {
    let (pane, stage, atlas) = at_the_slider(cx);
    let cx = pane.cx;
    let levels = pane.widget.read_with(cx, |c, cx| c.effort_options(&c.store.read(cx).agents[&atlas], cx).len());
    keys(cx, &vec!["right"; levels - 1].join(" "));
    assert!(cx.debug_bounds("effort-panel").is_some(), "Pragma asks");
    keys(cx, "escape");
    assert!(cx.debug_bounds("effort-panel").is_none());
    let shown = pane.widget.read_with(cx, |c, cx| c.effort_of(&c.store.read(cx).agents[&atlas]).map(str::to_owned));
    assert_eq!(shown.as_deref(), Some("low"), "the thumb is back");
    rest(cx);
    assert_eq!(stored(&stage, atlas).len(), 1, "{:?}", stored(&stage, atlas));
}

/// The click is answered before the key's rest is over.
#[gpui::test]
fn a_level_a_key_passed_is_not_stored_after_a_click(cx: &mut TestAppContext) {
    let (pane, stage, atlas) = at_the_slider(cx);
    let cx = pane.cx;
    keys(cx, "right");
    first_level(cx);
    rest(cx);
    assert_eq!(stored(&stage, atlas).last().unwrap().as_deref(), Some("low"), "{:?}", stored(&stage, atlas));
}

/// Several keys are one choice, stored when they rest.
#[gpui::test]
fn the_level_the_keys_rest_on_is_stored(cx: &mut TestAppContext) {
    let (pane, stage, atlas) = at_the_slider(cx);
    let cx = pane.cx;
    keys(cx, "right right");
    assert_eq!(stored(&stage, atlas).len(), 1);
    rest(cx);
    let sent = stored(&stage, atlas);
    assert_eq!((sent.len(), sent[1].as_deref()), (2, Some("high")), "{sent:?}");
    assert!(!sent.contains(&Some(PRAGMA.into())));
}

/// Spawning is turned off for every agent: Pragma is closed with the reason, instead of a question that ends in a refusal.
#[gpui::test]
fn pragma_is_closed_while_spawning_is_off(cx: &mut TestAppContext) {
    let (pane, stage, atlas) = at_the_slider(cx);
    let cx = pane.cx;
    let store = pane.widget.read_with(cx, |c, _| c.store.clone());
    let drawn = pane.widget.read_with(cx, |c, _| c.pages);
    let off = store.update(cx, |s, cx| s.set_setting(mlc_protocol::tuning::settings::SPAWN_ENABLED.into(), false.into(), cx));
    off.detach();
    pump(cx, |cx| store.read_with(cx, |s, _| s.spawn_on() == Some(false)));
    assert!(pane.widget.read_with(cx, |c, _| c.pages) > drawn, "the slider shows it");
    let blocked = pane.widget.read_with(cx, |c, cx| c.effort_options(&c.store.read(cx).agents[&atlas], cx).last().and_then(|o| o.blocked));
    assert_eq!(blocked, Some(mlc_protocol::pragma::Block::SpawnOff.reason()));
    // The control as it was drawn: a click on its right end reaches the last level at most.
    let control = bounds(cx, "chat-effort");
    cx.simulate_click(gpui::point(control.right() - px(12.), control.center().y), Default::default());
    refresh(cx);
    assert!(cx.debug_bounds("effort-panel").is_none(), "nothing is asked");
    assert!(!stored(&stage, atlas).contains(&Some(PRAGMA.into())));
}

/// The question in panes from the narrowest up: its two answers are next to each other at its right edge, also where they do
/// not fit beside the checkbox, and nothing reaches over its edges.
#[gpui::test]
fn the_answers_of_the_question_stay_together(cx: &mut TestAppContext) {
    let (store, _stage) = start(cx);
    let atlas = agent(&store, cx, "Atlas");
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": atlas.room }), 360., 460.);
    let (chat, cx) = (pane.widget, pane.cx);
    pump(cx, |cx| store.read_with(cx, |s, _| !s.models.is_empty() && s.pragma.loaded));
    for (width, height) in [(360., 330.), (360., 460.), (400., 460.), (480., 600.), (1000., 700.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        refresh(cx);
        chat.update_in(cx, |c, w, cx| c.choose_effort(atlas.id, Some(PRAGMA.into()), w, cx));
        refresh(cx);
        let (panel, answers, cancel) = (bounds(cx, "effort-panel"), bounds(cx, "pragma-answers"), bounds(cx, "pragma-cancel"));
        assert!(panel.left() >= px(0.) && panel.right() <= px(width) && panel.top() >= px(0.) && panel.bottom() <= px(height), "{width}x{height}: {panel:?}");
        assert!((panel.right() - px(11.) - answers.right()).abs() <= px(1.), "{width}x{height}: {answers:?} in {panel:?}");
        assert!(cancel.left() == answers.left() && answers.right() - cancel.right() > px(100.), "{width}x{height}: Cancel, then the button: {cancel:?} in {answers:?}");
        click(cx, "pragma-cancel");
        assert!(cx.debug_bounds("effort-panel").is_none());
    }
}
