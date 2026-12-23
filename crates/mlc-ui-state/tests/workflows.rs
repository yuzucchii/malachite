//! A big workflow in the store and in the mock (docs/specs/pragma-engine.md §12): the demo run walks through a list, a
//! checker, a question to the owner, a phase that is written later, the budget, a pause and a finding that stands.

use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::workflow::review::{FindingState, RequirementState, ReviewState};
use mlc_protocol::workflow::steer::{Act, PausedBy, TaskDecision, WorkflowAction};
use mlc_protocol::workflow::{TaskRole, show};
use mlc_protocol::*;
use mlc_ui_state::*;
use std::sync::Arc;
use std::time::Duration;

struct Rig {
    src: Arc<MockSource>,
    store: Entity<AppStore>,
    id: WorkflowId,
    atlas: AgentId,
}

impl Rig {
    fn demo(cx: &mut TestAppContext) -> Rig {
        let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
        let store = cx.update(|cx| AppStore::init(src.clone(), cx));
        for _ in 0..1000 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.agents.len() >= 4 && s.workflows.loaded) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().id);
        let id = src.demo_workflow(atlas).unwrap();
        Rig { src, store, id, atlas }
    }

    /// What the store shows.
    fn see(&self, cx: &mut TestAppContext) -> WorkflowStatus {
        cx.run_until_parked();
        self.store.read_with(cx, |s, _| s.workflow(&self.id).cloned().expect("the workflow is known"))
    }

    fn until(&self, cx: &mut TestAppContext, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        for _ in 0..200 {
            let w = self.see(cx);
            if done(&w) {
                return w;
            }
            assert!(self.src.step_workflow(&self.id), "nothing moves: {:?} {:?}", w.waiting, w.paused);
        }
        panic!("never got there");
    }

    fn steer(&self, cx: &mut TestAppContext, action: WorkflowAction) -> Result<(), String> {
        let t: Task<_> = self.store.update(cx, |s, cx| s.steer_workflow(self.id.clone(), action, cx));
        cx.run_until_parked();
        cx.foreground_executor().block_test(t)
    }

    fn decide(&self, cx: &mut TestAppContext, act: Act) -> Result<(), String> {
        let d = TaskDecision { task: "handler-refunds".into(), act, note: "Refunds may be partial.".into(), effort: None };
        self.steer(cx, WorkflowAction::Decide { tasks: vec![d] })
    }
}

fn wait_kind(w: &WorkflowStatus) -> Option<WaitKind> { w.waiting.as_ref().map(|x| x.kind) }

#[gpui::test]
fn the_demo_plays_everything_the_card_shows(cx: &mut TestAppContext) {
    let r = Rig::demo(cx);
    assert!(demo_spec().validate().is_ok());

    // The list came out of a report: five agents with a room each.
    let w = r.until(cx, |w| w.current_phase == 1);
    let lines = show::lines(&w.phases[1]);
    assert!(matches!(&lines[..], [show::Line::List { name: "handler", tasks }] if tasks.len() == 5), "{lines:?}");
    let agent = w.task("handler-orders").unwrap().agent.unwrap();
    r.store.read_with(cx, |s, _| {
        assert_eq!(s.agents[&agent].meta.workflow.as_ref().unwrap().task, "handler-orders");
        let (of, task) = s.works_for(agent).unwrap();
        assert_eq!(show::works_for(of, task, "@Atlas"), "Works for @Atlas: check-bodies, handler-orders");
        assert!(s.works_for(r.atlas).is_none());
    });

    // A checker proves something, the same agent repairs it, a fresh one rules.
    let w = r.until(cx, |w| w.findings.iter().any(|f| f.state == FindingState::Open));
    assert_eq!((w.findings[0].task.as_deref(), w.task("handler-orders").unwrap().state.clone()), (Some("handler-orders"), TaskState::Running));
    // The second agent of the refunds fails too: the orchestrator decides, then the owner has to.
    let w = r.until(cx, |w| wait_kind(w) == Some(WaitKind::Plan));
    let t = w.task("handler-refunds").unwrap();
    assert_eq!((t.tried.len(), t.ask.as_ref().unwrap().fault), (1, TaskFault::CheckFailed));
    assert!(w.waiting.as_ref().unwrap().text.starts_with("@Atlas decides about handler-refunds"), "{:?}", w.waiting);
    assert!(show::owner_asks(&w).is_empty());
    let w = r.until(cx, |w| wait_kind(w) == Some(WaitKind::Owner));
    assert_eq!(show::names(&show::owner_asks(&w)[0]), "handler-refunds");
    assert_eq!(w.task("handler-orders").unwrap().review.as_ref().unwrap().state, ReviewState::Passed);
    assert_eq!(w.findings[0].state, FindingState::Fixed);
    assert!(!r.src.step_workflow(&r.id), "a question waits for its answer");
    r.decide(cx, Act::Retry).unwrap();

    // The phase that was left open is written.
    let w = r.until(cx, |w| w.current_phase == 2);
    assert_eq!((show::to_write(&w), wait_kind(&w)), (Some(2), Some(WaitKind::Plan)));
    let w = r.until(cx, |w| !w.phases[2].tasks.is_empty());
    assert_eq!(w.waiting, None);

    // The money is used up; more of it lets everything go on.
    let w = r.until(cx, |w| w.paused.is_some());
    assert_eq!((w.paused.as_ref().unwrap().by, wait_kind(&w)), (PausedBy::Budget, Some(WaitKind::Paused)));
    assert!(!r.src.step_workflow(&r.id), "paused");
    assert!(r.steer(cx, WorkflowAction::Resume).unwrap_err().contains("budget"));
    r.steer(cx, WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(None) }).unwrap();
    let w = r.see(cx);
    assert_eq!((w.paused.is_none(), w.budget_micro_usd), (true, None));

    // Review, repair, review again: one finding stands, every requirement was shown to be met.
    let w = r.until(cx, |w| w.state.is_finished());
    assert_eq!(w.state, WorkflowState::Done);
    let names: Vec<&str> = w.phases.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["survey", "build", "wire", "review", "repair", "review-2"]);
    assert!(w.tasks().any(|t| t.role == TaskRole::Fixer && t.is_done()));
    assert_eq!(show::findings_words(&w).unwrap().0, "Reviews proved 2 defects, 1 open");
    assert!(w.requirements.iter().all(|r| r.state == RequirementState::Met));
    assert_eq!(show::requirements_words(&w).unwrap().0, "3 of 3 requirements shown to be met");
    assert!(w.tasks().all(TaskStatus::is_settled) && w.waiting.is_none());
}

#[gpui::test]
fn the_other_two_answers_and_a_pause(cx: &mut TestAppContext) {
    for act in [Act::Accept, Act::Skip] {
        let r = Rig::demo(cx);
        r.steer(cx, WorkflowAction::Limits { max_parallel: Some(2), budget_micro_usd: Some(None) }).unwrap();
        let w = r.until(cx, |w| w.current_phase == 1);
        assert_eq!(w.tasks().filter(|t| t.state == TaskState::Running).count(), 2, "two at once");
        r.steer(cx, WorkflowAction::Pause).unwrap();
        let w = r.see(cx);
        assert_eq!(w.paused.as_ref().unwrap().by, PausedBy::Owner);
        assert!(!r.src.step_workflow(&r.id));
        r.steer(cx, WorkflowAction::Resume).unwrap();
        assert!(r.decide(cx, act).is_err() || act == Act::Skip, "nothing to accept yet");
        if act == Act::Skip {
            // Decided before it began: the others go on without it.
            assert!(r.see(cx).task("handler-refunds").unwrap().waived);
        } else {
            r.until(cx, |w| w.task("handler-refunds").unwrap().ask.is_some());
            r.decide(cx, act).unwrap();
            assert!(r.see(cx).task("handler-refunds").unwrap().is_done());
        }
        let w = r.until(cx, |w| w.state.is_finished());
        assert_eq!(w.state, WorkflowState::Done);
        assert!(r.steer(cx, WorkflowAction::Pause).is_err(), "it has ended");
    }
}
