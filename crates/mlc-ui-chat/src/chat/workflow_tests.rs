//! The workflow card in the dock, which draws the chat again only when the chat says so.

use gpui::{TestAppContext, VisualTestContext};
use mlc_protocol::workflow::steer::{PausedBy, WorkflowPause};

use super::*;
use crate::test_stage::{agent, dock, pump, refresh, start};

/// The clock of a paused card stands still, so only the change itself can draw it: what `mlc workflow` or another window did
/// is there at once, and so is a workflow that starts. A workflow of somebody else draws nothing.
#[gpui::test]
fn a_change_from_elsewhere_is_drawn(cx: &mut TestAppContext) {
    let (store, stage) = start(cx);
    let atlas = agent(&store, cx, "Atlas");
    let pane = dock::<ChatWidget>(cx, crate::CHAT_KIND, json!({ "room": atlas.room }), 1000., 800.);
    let (chat, cx) = (pane.widget, pane.cx);
    pump(cx, |cx| store.read_with(cx, |s, _| s.workflows.loaded && s.history(atlas.room).is_some_and(|h| h.load == LoadState::Loaded)));
    refresh(cx);
    let put = |cx: &mut VisualTestContext, w: &WorkflowStatus| {
        stage.mock.emit(Event::WorkflowChanged(w.clone()));
        cx.run_until_parked();
    };
    let paused = |by: PausedBy| Some(WorkflowPause { by, why: "It is paused.".into(), since_ms: now_ms() });
    let mut w = WorkflowStatus {
        id: "wf_elsewhere".into(),
        name: "elsewhere".into(),
        category: atlas.category,
        owner: Some(atlas.id),
        state: WorkflowState::Running,
        paused: paused(PausedBy::Budget),
        created_ms: now_ms(),
        ..Default::default()
    };
    let drawn = chat.read_with(cx, |c, _| c.pages);
    put(cx, &WorkflowStatus { id: "wf_other".into(), owner: Some(AgentId::new()), ..w.clone() });
    assert_eq!(chat.read_with(cx, |c, _| c.pages), drawn, "not in this chat");
    put(cx, &w);
    assert!(cx.debug_bounds("chat-workflow-raise").is_some(), "it started, and has cost what it may");
    w.paused = paused(PausedBy::Owner);
    put(cx, &w);
    assert!(cx.debug_bounds("chat-workflow-raise").is_none() && cx.debug_bounds("chat-workflow-resume").is_some(), "paused by hand now");
    w.paused = None;
    put(cx, &w);
    assert!(cx.debug_bounds("chat-workflow-paused").is_none() && cx.debug_bounds("chat-workflow-pause").is_some(), "it goes on");
    w.state = WorkflowState::Done;
    put(cx, &w);
    assert!(cx.debug_bounds("chat-workflow-dismiss").is_some(), "it is done");
}
