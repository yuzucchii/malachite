//! The workflow card above the box (docs/specs/pragma-engine.md §12, §14 U1): the mock's demo run is walked through with
//! clicks, then a workflow of 200 agents. The mock sits behind a recorder of what the card sends.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::workflow::faults::{TaskAsk, TaskFault};
use mlc_protocol::workflow::steer::{Act, PausedBy, TaskDecision, WorkflowAction, WorkflowPause};
use mlc_protocol::workflow::{PhaseState, PhaseStatus, TaskCheck, TaskRole, TaskStatus};
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

struct Recorder {
    mock: MockSource,
    sent: Mutex<Vec<Request>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::SteerWorkflow { .. } | Request::CancelWorkflow { .. }) {
            self.sent.lock().unwrap().push(request.clone());
        }
        self.mock.call(request)
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

struct Rig {
    rec: Arc<Recorder>,
    store: Entity<AppStore>,
    atlas: AgentInfo,
}

impl Rig {
    fn new(cx: &mut TestAppContext) -> Rig {
        let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-workflow-home");
        // SAFETY: tests in this binary all set the same value.
        unsafe { std::env::set_var("MLC_HOME", home) };
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let rec = Arc::new(Recorder { mock, sent: Mutex::new(Vec::new()) });
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            mlc_ui_workspace::init(cx);
            let store = AppStore::init(rec.clone(), cx);
            mlc_ui_chat::register(cx);
            store
        });
        for _ in 0..1000 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.agents.len() >= 4 && s.workflows.loaded) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").cloned().expect("the demo has Atlas"));
        Rig { rec, store, atlas }
    }

    fn open<'a>(&self, cx: &'a mut TestAppContext, room: Room) -> &'a mut VisualTestContext {
        let (_, vcx) = cx.add_window_view(|window, cx| ChatWidget::for_room(room, window, cx));
        resize(vcx, 1000., 1000.);
        vcx
    }

    fn until(&self, cx: &mut VisualTestContext, id: &str, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        for _ in 0..200 {
            refresh(cx);
            let w = self.store.read_with(cx, |s, _| s.workflow(id).cloned().expect("it is known"));
            if done(&w) {
                return w;
            }
            assert!(self.rec.mock.step_workflow(id), "nothing moves: {:?} {:?}", w.waiting, w.paused);
        }
        panic!("never got there");
    }

    /// What was sent since the last look.
    fn sent(&self) -> Vec<Request> { std::mem::take(&mut *self.rec.sent.lock().unwrap()) }

    fn put(&self, cx: &mut VisualTestContext, w: &WorkflowStatus) {
        self.rec.mock.emit(Event::WorkflowChanged(w.clone()));
        refresh(cx);
    }
}

fn resize(cx: &mut VisualTestContext, w: f32, h: f32) {
    cx.simulate_resize(size(px(w), px(h)));
    refresh(cx);
}

fn refresh(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> { cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str())) }

fn drawn(cx: &mut VisualTestContext, selector: &str) -> bool {
    refresh(cx);
    bounds(cx, selector).is_some()
}

fn click(cx: &mut VisualTestContext, selector: &str) {
    refresh(cx);
    let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(b.center(), Modifiers::default());
    refresh(cx);
}

fn steer(id: &str, action: WorkflowAction) -> Vec<Request> { vec![Request::SteerWorkflow { id: id.into(), action }] }
fn decide(id: &str, task: &str, act: Act, note: &str) -> Vec<Request> {
    steer(id, WorkflowAction::Decide { tasks: vec![TaskDecision { task: task.into(), act, note: note.into(), effort: None }] })
}

#[gpui::test]
fn the_demo_is_steered_from_the_card(cx: &mut TestAppContext) {
    let r = Rig::new(cx);
    let id = r.rec.mock.demo_workflow(r.atlas.id).unwrap();
    let cx = r.open(cx, r.atlas.room);
    assert!(drawn(cx, "chat-workflow") && drawn(cx, "chat-workflow-task-map-routes"));
    // A phase nobody has written has nothing to open; the review and the repairs are not there yet.
    assert!(drawn(cx, "chat-workflow-phase-wire") && !drawn(cx, "chat-workflow-part-findings"));

    // Pause and resume take turns.
    click(cx, "chat-workflow-pause");
    assert_eq!(r.sent(), steer(&id, WorkflowAction::Pause));
    assert!(drawn(cx, "chat-workflow-paused") && !drawn(cx, "chat-workflow-pause") && !drawn(cx, "chat-workflow-raise"));
    click(cx, "chat-workflow-resume");
    assert_eq!(r.sent(), steer(&id, WorkflowAction::Resume));
    assert!(!drawn(cx, "chat-workflow-paused"));

    // Five agents of a list are one line that opens.
    r.until(cx, &id, |w| w.current_phase == 1);
    assert!(drawn(cx, "chat-workflow-list-handler") && !drawn(cx, "chat-workflow-task-handler-users"));
    click(cx, "chat-workflow-list-handler");
    assert!(drawn(cx, "chat-workflow-task-handler-users"));
    click(cx, "chat-workflow-list-handler");

    // The orchestrator decides: a calm line, no question on top; the owner can still do it from the task's menu.
    r.until(cx, &id, |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Plan));
    assert!(drawn(cx, "chat-workflow-waiting") && !drawn(cx, "chat-workflow-asks"));
    assert!(drawn(cx, "chat-workflow-task-handler-refunds"), "a closed list still shows what is to decide");
    click(cx, "chat-workflow-menu-handler-refunds");
    assert!(drawn(cx, "chat-workflow-skip-handler-refunds"));
    click(cx, "chat-workflow-menu-handler-refunds");
    assert!(!drawn(cx, "chat-workflow-skip-handler-refunds"));

    // It leaves it to the owner: Try again takes a line for the next agent; nothing is sent before it is.
    r.until(cx, &id, |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Owner));
    assert!(drawn(cx, "chat-workflow-asks") && !drawn(cx, "chat-workflow-menu-handler-refunds"));
    assert!(!drawn(cx, "chat-workflow-waiting"), "said once");
    click(cx, "chat-workflow-accept-handler-refunds");
    assert!(drawn(cx, "chat-workflow-decide") && r.sent().is_empty(), "asked in place first");
    click(cx, "chat-workflow-back");
    click(cx, "chat-workflow-retry-handler-refunds");
    assert!(drawn(cx, "chat-workflow-note"));
    cx.simulate_input("Refunds may be partial.");
    click(cx, "chat-workflow-decide");
    assert_eq!(r.sent(), decide(&id, "handler-refunds", Act::Retry, "Refunds may be partial."));
    assert!(!drawn(cx, "chat-workflow-asks"));

    // The checkers are below their task, one click deeper; what they proved is a line that opens.
    click(cx, "chat-workflow-list-handler");
    let shown = |w: &WorkflowStatus| w.tasks().find(|t| t.role == TaskRole::Checker && t.of.as_deref() == Some("handler-orders")).map(|t| t.name.clone());
    let w = r.store.read_with(cx, |s, _| s.workflow(&id).cloned().unwrap());
    let checker = format!("chat-workflow-task-{}", shown(&w).unwrap());
    assert!(!drawn(cx, &checker));
    click(cx, "chat-workflow-checks-handler-orders");
    assert!(drawn(cx, &checker));
    assert!(drawn(cx, "chat-workflow-part-findings"));

    // The money is used up. Only more of it helps: no Resume.
    r.until(cx, &id, |w| w.paused.is_some());
    assert!(drawn(cx, "chat-workflow-raise") && !drawn(cx, "chat-workflow-resume") && !drawn(cx, "chat-workflow-pause"));
    click(cx, "chat-workflow-no-limit");
    assert_eq!(r.sent(), steer(&id, WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(None) }));
    assert!(!drawn(cx, "chat-workflow-paused"));

    let w = r.until(cx, &id, |w| w.state.is_finished());
    assert_eq!(w.state, WorkflowState::Done);
    assert!(drawn(cx, "chat-workflow-dismiss") && !drawn(cx, "chat-workflow-cancel") && drawn(cx, "chat-workflow-part-requirements"));
    click(cx, "chat-workflow-dismiss");
    assert!(!drawn(cx, "chat-workflow"));
}

#[gpui::test]
fn cancel_asks_once_and_a_workers_chat_says_whom_it_works_for(cx: &mut TestAppContext) {
    let r = Rig::new(cx);
    let id = r.rec.mock.demo_workflow(r.atlas.id).unwrap();
    cx.run_until_parked();
    let room = r.store.read_with(cx, |s, _| s.agents[&s.workflow(&id).unwrap().tasks().next().unwrap().agent.unwrap()].room);
    {
        let vcx = r.open(cx, room);
        assert!(drawn(vcx, "chat-works-for") && !drawn(vcx, "chat-workflow"));
    }
    let cx = r.open(cx, r.atlas.room);
    assert!(!drawn(cx, "chat-works-for"));
    click(cx, "chat-workflow-cancel");
    assert!(r.sent().is_empty(), "asked first");
    click(cx, "chat-workflow-stop");
    assert_eq!(r.sent(), [Request::CancelWorkflow { id }]);
    assert!(drawn(cx, "chat-workflow-dismiss"));
}

/// Long names, every mark, checkers and the numbers of a long run: what can be pressed stays inside the card, and nothing is
/// painted over it, at every width between narrow and wide.
#[gpui::test]
fn the_buttons_stay_in_the_card_at_every_width(cx: &mut TestAppContext) {
    let r = Rig::new(cx);
    let id = r.rec.mock.demo_workflow(r.atlas.id).unwrap();
    let cx = r.open(cx, r.atlas.room);
    let mut w = r.store.read_with(cx, |s, _| s.workflow(&id).cloned().unwrap());
    w.name = "move-every-handler-to-the-new-router".into();
    w.created_ms = now_ms() - (12 * 60 + 34) * 60_000;
    (w.spend.micro_usd, w.spend.estimated) = (123_450_000, true);
    let name = "handler-for-refunds-and-partial-refunds";
    let task = TaskStatus {
        name: name.into(),
        goal: "Refunds go through the new router".into(),
        state: TaskState::Failed { error: "The check failed.".into() },
        agent: Some(AgentId::new()),
        tried: vec![TaskTry::new(AgentId::new(), TaskFault::CheckFailed, "The check failed.", None, now_ms())],
        check: Some(TaskCheck { passed: false, tail: String::new(), ms: 0 }),
        review: Some(TaskReview { state: ReviewState::Unchecked, ..Default::default() }),
        ask: Some(TaskAsk { fault: TaskFault::CheckFailed, why: "The check failed.".into(), owner: false, since_ms: now_ms() }),
        ..Default::default()
    };
    let checker = TaskStatus { name: "look-1".into(), role: TaskRole::Checker, of: Some(name.into()), ..Default::default() };
    w.phases = vec![PhaseStatus { name: "all".into(), goal: "every handler".into(), state: PhaseState::Running, tasks: vec![task, checker] }];
    w.current_phase = 0;
    let menu = format!("chat-workflow-menu-{name}");
    let checks = format!("chat-workflow-checks-{name}");
    for paused in [None, Some(WorkflowPause { by: PausedBy::Owner, why: String::new(), since_ms: now_ms() })] {
        let button = if paused.is_some() { "chat-workflow-resume" } else { "chat-workflow-pause" };
        w.paused = paused;
        r.put(cx, &w);
        for width in (300..=760).step_by(10) {
            resize(cx, width as f32, 900.);
            let card = bounds(cx, "chat-workflow").expect("the card");
            let mut at = |s: &str| bounds(cx, s).unwrap_or_else(|| panic!("`{s}` at {width}"));
            let (menu, checks, button, cancel, head) = (at(&menu), at(&checks), at(button), at("chat-workflow-cancel"), at("chat-workflow-head"));
            assert!(menu.right() <= card.right() && checks.right() <= menu.left(), "{width}: {checks:?} {menu:?} in {card:?}");
            assert!(head.right() <= button.left() && cancel.right() <= card.right(), "{width}: {head:?} {button:?} {cancel:?} in {card:?}");
            if width >= 530 {
                let cost = at("chat-workflow-cost");
                assert!(cost.right() <= button.left(), "{width}: {cost:?} is painted over {button:?}");
            }
        }
    }
}

/// What a used-up budget offers stays together: both answers are in one line at every width, next to the words or below them.
#[gpui::test]
fn the_answers_to_a_used_up_budget_stay_together(cx: &mut TestAppContext) {
    let r = Rig::new(cx);
    let id = r.rec.mock.demo_workflow(r.atlas.id).unwrap();
    let cx = r.open(cx, r.atlas.room);
    let mut w = r.store.read_with(cx, |s, _| s.workflow(&id).cloned().unwrap());
    w.paused = Some(WorkflowPause { by: PausedBy::Budget, why: "It has cost $50.45, and you allow $50 for one workflow.".into(), since_ms: now_ms() - 60_000 });
    r.put(cx, &w);
    for width in (300..=760).step_by(10) {
        resize(cx, width as f32, 900.);
        let mut at = |s: &str| bounds(cx, s).unwrap_or_else(|| panic!("`{s}` at {width}"));
        let (raise, unlimited, card) = (at("chat-workflow-raise"), at("chat-workflow-no-limit"), at("chat-workflow"));
        assert!(raise.top() == unlimited.top() && raise.right() < unlimited.left() && unlimited.right() <= card.right(), "{width}: {raise:?} {unlimited:?} in {card:?}");
    }
}

/// 200 agents, one list of 190: a line, not 190 rows; the same trouble is one question; the card stays inside the pane.
#[gpui::test]
fn two_hundred_agents_are_a_few_lines(cx: &mut TestAppContext) {
    let r = Rig::new(cx);
    let id = r.rec.mock.demo_workflow(r.atlas.id).unwrap();
    let cx = r.open(cx, r.atlas.room);
    let mut w = r.store.read_with(cx, |s, _| s.workflow(&id).cloned().unwrap());
    let task = |name: String, state: TaskState| TaskStatus { goal: format!("{name} is done"), name, state, agent: Some(AgentId::new()), ..Default::default() };
    let mut tasks: Vec<TaskStatus> = (0..190)
        .map(|i| TaskStatus { of: Some("file".into()), ..task(format!("file-{i}"), if i % 3 == 0 { TaskState::Running } else { TaskState::Done { summary: "It is done.".into() } }) })
        .collect();
    tasks.extend((0..10).map(|i| task(format!("solo-{i}"), TaskState::Running)));
    for i in [5, 7] {
        let why = "The network is gone.".to_string();
        tasks[i].state = TaskState::Failed { error: why.clone() };
        tasks[i].ask = Some(TaskAsk { fault: TaskFault::CheckFailed, why, owner: true, since_ms: now_ms() });
    }
    w.phases = vec![PhaseStatus { name: "all".into(), goal: "every file".into(), state: PhaseState::Running, tasks }];
    (w.current_phase, w.pace) = (0, Some("18 of 40 at once: this Mac has no memory for more.".into()));
    r.put(cx, &w);

    let rows = |cx: &mut VisualTestContext| (0..190).filter(|i| bounds(cx, &format!("chat-workflow-task-file-{i}")).is_some()).collect::<Vec<_>>();
    assert_eq!(rows(cx), [5, 7], "only what somebody has to decide");
    assert!(drawn(cx, "chat-workflow-pace") && drawn(cx, "chat-workflow-list-file"));
    // The list with a question comes before the tasks that just run.
    assert!(bounds(cx, "chat-workflow-list-file").unwrap().top() < bounds(cx, "chat-workflow-task-solo-0").unwrap().top());
    // One question with one answer for both.
    assert!(!drawn(cx, "chat-workflow-skip-file-7"));
    click(cx, "chat-workflow-skip-file-5");
    // One of them is answered elsewhere meanwhile: the question stays, and only the open one is decided.
    w.phases[0].tasks[5].ask = None;
    w.phases[0].tasks[5].state = TaskState::Skipped;
    r.put(cx, &w);
    click(cx, "chat-workflow-decide");
    assert_eq!(r.sent(), decide(&id, "file-7", Act::Skip, ""));

    // A click on the phase closes it, whatever runs in it.
    click(cx, "chat-workflow-phase-all");
    assert!(!drawn(cx, "chat-workflow-task-solo-0"));
    click(cx, "chat-workflow-phase-all");
    click(cx, "chat-workflow-list-file");
    assert_eq!(rows(cx).len(), 190);

    // Everything at once, in every pane: nothing reaches over its edge, and the box stays.
    w.paused = Some(WorkflowPause { by: PausedBy::Budget, why: "It has cost $50, what you allow one workflow.".into(), since_ms: now_ms() });
    r.put(cx, &w);
    for (width, height) in [(1000., 1000.), (560., 700.), (320., 480.), (260., 320.)] {
        resize(cx, width, height);
        for s in ["chat-workflow", "chat-workflow-head", "chat-workflow-paused", "chat-workflow-cancel"] {
            if let Some(b) = bounds(cx, s) {
                assert!(b.left() >= px(0.) && b.right() <= px(width + 0.5), "{s} at {width}x{height}: {b:?}");
            }
        }
        assert!(bounds(cx, "chat-workflow").is_some(), "the card at {width}x{height}");
    }
}
