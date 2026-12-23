//! While Pragma burns only its flames are painted anew: the widget they stand on is not built again for them.

use std::time::Duration;

use gpui::{Pixels, Quad, TestAppContext, VisualTestContext};
use mlc_protocol::pragma::PRAGMA;

use super::*;
use crate::test_stage::{Docked, Stage, agent, bounds, click, dock, pump, refresh, start};

/// The chat of atlas in a dock, in an active window, with Pragma on.
fn burning(cx: &mut TestAppContext, width: f32) -> (Docked<'_, ChatWidget>, Arc<Stage>, Entity<AppStore>, AgentId) {
    let (store, stage) = start(cx);
    let atlas = agent(&store, cx, "Atlas");
    set_effort(&stage, atlas.id, Some(PRAGMA));
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": atlas.room }), width, 700.);
    pump(pane.cx, |cx| {
        store.read_with(cx, |s, _| {
            s.history(atlas.room).is_some_and(|h| h.load == LoadState::Loaded) && s.agents[&atlas.id].spec.reasoning_effort.as_deref() == Some(PRAGMA)
        })
    });
    pane.cx.update(|window, _| window.activate_window());
    refresh(pane.cx);
    (pane, stage, store, atlas.id)
}

fn set_effort(stage: &Stage, id: AgentId, effort: Option<&str>) {
    let patch = AgentPatch { reasoning_effort: Some(effort.map(Into::into)), ..Default::default() };
    stage.mock.handle(Request::UpdateAgent { id, patch }).unwrap();
}

/// The quads over `part` in the last frame: the embers and the glow of the fire are among them.
fn quads(cx: &mut VisualTestContext, part: &'static str) -> Vec<(Pixels, Pixels)> {
    let area = bounds(cx, part);
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let at = |q: &Quad| (px(q.bounds.origin.x.as_f32() / scale), px(q.bounds.origin.y.as_f32() / scale));
        window.painted_quads().iter().map(at).filter(|(x, y)| (area.left()..area.right()).contains(x) && (area.top() - px(60.)..area.bottom()).contains(y)).collect()
    })
}

/// Lets `n` frames of the fire pass; how many of them looked different from the one before.
fn frames(cx: &mut VisualTestContext, part: &'static str, n: usize) -> usize {
    let mut last = quads(cx, part);
    let mut moved = 0;
    for _ in 0..n {
        // The flames go by the real clock, their pace by the executor's.
        std::thread::sleep(Duration::from_millis(12));
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        let now = quads(cx, part);
        moved += usize::from(now != last);
        last = now;
    }
    moved
}

#[gpui::test]
fn the_flames_burn_without_building_the_chat_again(cx: &mut TestAppContext) {
    let (pane, stage, store, atlas) = burning(cx, 1100.);
    let (chat, cx) = (pane.widget, pane.cx);
    // The thumb has come to rest and the fire has caught.
    std::thread::sleep(Duration::from_millis(200));
    frames(cx, "chat-effort", 10);
    let before = chat.read_with(cx, |c, _| c.pages);
    let moved = frames(cx, "chat-effort", 20);
    assert!(moved >= 15, "the fire burns: {moved} of 20 frames moved");
    assert_eq!(chat.read_with(cx, |c, _| c.pages) - before, 0, "the composer and the transcript were built again for the flames");

    // It goes out with Pragma, and then nothing ticks any more.
    set_effort(&stage, atlas, None);
    pump(cx, |cx| store.read_with(cx, |s, _| s.agents[&atlas].spec.reasoning_effort.is_none()));
    refresh(cx);
    std::thread::sleep(Duration::from_millis(200));
    frames(cx, "chat-effort", 30);
    assert_eq!(frames(cx, "chat-effort", 5), 0, "the fire is out");
}

#[gpui::test]
fn the_flames_in_the_popover_do_not_build_the_chat_again_either(cx: &mut TestAppContext) {
    let (pane, ..) = burning(cx, 420.);
    let (chat, cx) = (pane.widget, pane.cx);
    assert_eq!(cx.debug_bounds("chat-effort"), None, "a narrow pane has the chip");
    click(cx, "chat-effort-chip");
    std::thread::sleep(Duration::from_millis(200));
    frames(cx, "effort-panel", 10);
    let before = chat.read_with(cx, |c, _| c.pages);
    let moved = frames(cx, "effort-panel", 20);
    assert!(moved >= 15, "the fire burns: {moved} of 20 frames moved");
    assert_eq!(chat.read_with(cx, |c, _| c.pages) - before, 0, "the chat was built again for the flames");

    // The flames are above the panel, not hidden by it.
    let panel = bounds(cx, "effort-panel");
    let (first, scale) = cx.update(|window, _| (window.painted_quads(), window.scale_factor()));
    frames(cx, "effort-panel", 1);
    let second = cx.update(|window, _| window.painted_quads());
    let ground = second.iter().filter(|q| q.bounds.size == panel.size.scale(scale)).map(|q| q.order).max().expect("the panel is painted");
    let new: Vec<_> = second.iter().filter(|q| !first.iter().any(|old| old.bounds == q.bounds)).map(|q| q.order).collect();
    assert!(!new.is_empty() && new.iter().all(|order| *order > ground), "flames at {new:?}, the panel at {ground}");

    // Closing the popover takes the fire with it.
    cx.simulate_keystrokes("escape");
    refresh(cx);
    let frame = |cx: &mut VisualTestContext| cx.update(|window, _| window.painted_quads().len());
    let closed = frame(cx);
    std::thread::sleep(Duration::from_millis(40));
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!((frame(cx), cx.debug_bounds("effort-panel")), (closed, None));
}
