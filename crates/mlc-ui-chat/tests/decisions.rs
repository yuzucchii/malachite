//! The plan, question and skill-grant cards and `/skill:command` completion on gpui's TestAppContext.
//!
//! The seeded MockSource sits behind a recorder that plays the daemon's part for the new requests
//! (`ListDecisions`, `AnswerDecision`, `SkillList`) and records every answer the cards send. Decisions are seeded
//! before the store connects, which is also the "after a restart" case: nothing is held in the widget.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use mlc_protocol::skills::SkillOrigin;
use mlc_protocol::*;
use mlc_ui_chat::ChatWidget;
use mlc_ui_chat::chat::{
    FORM_SEND_SELECTOR, GRANT_CONFIRM_SELECTOR, GRANT_LOAD_SELECTOR, GRANT_NETWORK_SELECTOR, PENDING_CARDS_SELECTOR, REVIEW_PANEL_SELECTOR, PLAN_APPROVE_SELECTOR, PLAN_GOAL_SELECTOR, PLAN_EDIT_SELECTOR,
    PLAN_REJECT_SELECTOR, REJECT_CONFIRM_SELECTOR, Suggestions, option_selector,
};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

/// The mock, plus the daemon's side of cards and shelves.
struct Recorder {
    mock: MockSource,
    decisions: Mutex<Vec<Decision>>,
    shelf: Mutex<Vec<SkillEntry>>,
    answers: Mutex<Vec<(DecisionId, DecisionAnswer)>>,
    /// Make the next `AnswerDecision` fail with this.
    fail: Mutex<Option<String>>,
}

impl DataSource for Recorder {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        match request {
            Request::ListDecisions { .. } => {
                let list = self.decisions.lock().unwrap().clone();
                Box::pin(async move { Ok(Response::OwnerDecisions(list)) })
            }
            Request::SkillList { .. } => {
                let list = self.shelf.lock().unwrap().clone();
                Box::pin(async move { Ok(Response::Skills(list)) })
            }
            Request::AnswerDecision { id, answer } => {
                if let Some(e) = self.fail.lock().unwrap().take() {
                    return Box::pin(async move { Err(e) });
                }
                self.answers.lock().unwrap().push((id, answer.clone()));
                let mut all = self.decisions.lock().unwrap();
                let res = match all.iter_mut().find(|d| d.id == id) {
                    None => Err("not found".to_string()),
                    Some(d) if !d.state.is_pending() => Err("conflict: the card is not pending".to_string()),
                    Some(d) => {
                        d.state = match answer {
                            DecisionAnswer::Approve { edited_plan, grants, .. } => {
                                if let (Some(p), DecisionKind::Plan { plan }) = (edited_plan.clone(), &mut d.kind) {
                                    *plan = p;
                                }
                                DecisionState::Approved { edited: edited_plan.is_some(), grants }
                            }
                            DecisionAnswer::Reject { reason } => DecisionState::Rejected { reason },
                            DecisionAnswer::Answers { answers } => DecisionState::Answered { answers },
                        };
                        d.resolved_ms = Some(2);
                        Ok(Response::OwnerDecision(d.clone()))
                    }
                };
                Box::pin(async move { res })
            }
            other => self.mock.call(other),
        }
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "recorder" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

impl Recorder {
    fn answers(&self) -> Vec<(DecisionId, DecisionAnswer)> { self.answers.lock().unwrap().clone() }
}

fn set_test_home() {
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mlc-ui-chat-decisions-home");
    // SAFETY: tests in this binary all set the same value.
    unsafe { std::env::set_var("MLC_HOME", home) };
}

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..500 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("store never reached the expected state");
}

fn rec() -> Arc<Recorder> {
    set_test_home();
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    Arc::new(Recorder { mock, decisions: Mutex::new(Vec::new()), shelf: Mutex::new(Vec::new()), answers: Mutex::new(Vec::new()), fail: Mutex::new(None) })
}

/// Connect a store to `rec`; returns it with Atlas (the agent of `#general`) and her room.
fn connect(cx: &mut TestAppContext, rec: &Arc<Recorder>) -> (Entity<AppStore>, AgentInfo) {
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(rec.clone(), cx);
        mlc_ui_chat::register(cx);
        store
    });
    pump(cx, &store, |s| !s.categories.is_empty() && s.agents.len() >= 4);
    let agent = store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        let general = Room::channel(s.channels_of(cat).iter().find(|c| c.name == "general").unwrap().id);
        s.agent_in_room(general).unwrap().clone()
    });
    (store, agent)
}

/// Atlas, the agent of `#general`, asked from the mock before any store connects.
fn atlas(rec: &Recorder) -> AgentInfo {
    let Ok(Response::Categories(cats)) = rec.mock.handle(Request::ListCategories) else { panic!("categories") };
    let cat = cats.iter().find(|c| c.name == "malachite").unwrap().id;
    let Ok(Response::Channels(chans)) = rec.mock.handle(Request::ListChannels { category: cat }) else { panic!("channels") };
    let general = Room::channel(chans.iter().find(|c| c.name == "general").unwrap().id);
    let Ok(Response::Agents(agents)) = rec.mock.handle(Request::ListAgents { category: Some(cat) }) else { panic!("agents") };
    agents.into_iter().find(|a| a.room == general).unwrap()
}

fn decision(agent: &AgentInfo, kind: DecisionKind, ms: u64) -> Decision {
    Decision { id: DecisionId::new(), agent: agent.id, category: agent.category, room: agent.room, created_ms: ms, resolved_ms: None, kind, state: DecisionState::Pending, delivered: false, deadline_ms: None, decided_by_timeout: false, recommended: None }
}

fn plan() -> PlanInput {
    PlanInput {
        skill: Some("pdf-tools".into()),
        goal: "extract the text of a.pdf".into(),
        steps: vec![
            PlanStep { what: "run extract on a.pdf".into(), tools: vec!["skill_run:extract".into()], files: vec!["a.pdf".into()] },
            PlanStep { what: "write notes.md".into(), tools: vec!["write_file".into()], files: vec!["notes.md".into()] },
        ],
        network: false,
    }
}

fn form() -> Form {
    Form::from_tool_input(
        &serde_json::json!({"title":"Setup","questions":[
            {"id":"db","type":"choice","label":"Which database?","options":["postgres","sqlite"]},
            {"id":"tests","type":"yes_no","label":"Write tests?"},
            {"id":"feat","type":"multi","label":"Features","options":["a","b"],"required":false}
        ]}),
        FormTier::Open,
    )
    .unwrap()
}

fn grant(risk: SkillRisk, overridden: bool) -> SkillGrantCard {
    let finding = |n: u32, risk| SkillFinding { rule: "shell.rm-recursive".into(), risk, file: "scripts/clean.sh".into(), line: Some(n), excerpt: "rm -rf ~/x".into(), why: "It deletes outside the skill.".into() };
    let count = match risk {
        SkillRisk::Harmless => 0,
        SkillRisk::Caution => 1,
        SkillRisk::Harmful => 7,
    };
    SkillGrantCard {
        skill: "pdf-tools".into(),
        hash: "0123456789ab".into(),
        description: "Extract text from PDFs".into(),
        risk,
        findings: (1..=count).map(|n| finding(n, risk)).collect(),
        total_findings: count,
        requested: SkillGrants { network: true, tools: vec!["write_file".into(), "Bash(git:*)".into()], paths: vec![] },
        commands: vec![SkillCommand { name: "extract".into(), description: "Extract".into(), args_hint: None, kind: SkillCommandKind::Script { path: "scripts/extract.sh".into() } }],
        plan: plan(),
        overridden,
    }
}

fn entry(name: &str, state: SkillState, commands: Vec<SkillCommand>) -> SkillEntry {
    SkillEntry {
        name: name.into(),
        description: format!("{name} skill"),
        state,
        risk: SkillRisk::Harmless,
        findings: 0,
        hash: "0123456789ab".into(),
        origin: SkillOrigin::default(),
        commands,
        requested: SkillGrants::default(),
        granted: SkillGrants::default(),
        installed_ms: 1,
        loaded_ms: Some(2),
        decision: None,
        tampered: false,
        reason: None,
    }
}

fn script(name: &str, hint: Option<&str>) -> SkillCommand {
    SkillCommand { name: name.into(), description: format!("{name} things"), args_hint: hint.map(Into::into), kind: SkillCommandKind::Script { path: format!("scripts/{name}.sh") } }
}

fn refresh(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// Debug selectors are `&'static str`; the dynamic ones of the options live as long as the test binary.
fn leak(s: impl AsRef<str>) -> &'static str { Box::leak(s.as_ref().to_string().into_boxed_str()) }

fn drawn(cx: &mut VisualTestContext, selector: impl AsRef<str>) -> bool {
    refresh(cx);
    cx.debug_bounds(leak(selector)).is_some()
}

fn click(cx: &mut VisualTestContext, selector: impl AsRef<str>) {
    refresh(cx);
    let selector = leak(selector);
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

fn open<'a>(cx: &'a mut TestAppContext, store: &Entity<AppStore>, agent: &AgentInfo) -> (Entity<ChatWidget>, &'a mut VisualTestContext) {
    store.update(cx, |s, cx| s.select_room(Some(agent.room), cx));
    let (chat, vcx) = cx.add_window_view(|window, cx| ChatWidget::new(serde_json::Value::Null, window, cx));
    vcx.simulate_resize(size(px(900.), px(1400.)));
    vcx.run_until_parked();
    chat.update(vcx, |c, cx| c.review_first(cx));
    vcx.run_until_parked();
    (chat, vcx)
}

fn type_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext, text: &str) {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.update(cx, |c, cx| {
        c.set_text(text, cx);
        c.move_cursor_to_end(cx);
    });
    cx.run_until_parked();
}

fn composer_text(chat: &Entity<ChatWidget>, cx: &mut VisualTestContext) -> String {
    let composer = chat.read_with(cx, |c, _| c.composer().clone());
    composer.read_with(cx, |c, _| c.text().to_string())
}

fn state_of(store: &Entity<AppStore>, cx: &mut VisualTestContext, id: DecisionId) -> Option<DecisionState> {
    store.read_with(cx, |s, _| s.decision(id).map(|d| d.state.clone()))
}

/// A waiting plan sits above the composer after a (re)connect, Approve answers it and it leaves the panel.
#[gpui::test]
fn a_pending_plan_survives_a_restart_and_approves(cx: &mut TestAppContext) {
    let rec = rec();
    // Seeded before the store connects: the "restart" case, the widget holds nothing.
    let d = decision(&atlas(&rec), DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    let (store, agent) = connect(cx, &rec);
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (chat, vcx) = open(cx, &store, &agent);

    assert!(drawn(vcx, PENDING_CARDS_SELECTOR), "the card is above the composer");
    assert!(drawn(vcx, PLAN_APPROVE_SELECTOR) && drawn(vcx, PLAN_EDIT_SELECTOR) && drawn(vcx, PLAN_REJECT_SELECTOR));
    assert_eq!(chat.read_with(vcx, |c, cx| c.pending_card_count(cx)), 1);

    click(vcx, PLAN_APPROVE_SELECTOR);
    assert_eq!(rec.answers().len(), 1);
    assert!(matches!(&rec.answers()[0].1, DecisionAnswer::Approve { edited_plan: None, grants: None, .. }));
    assert!(matches!(state_of(&store, vcx, d.id), Some(DecisionState::Approved { edited: false, .. })));
    assert!(!drawn(vcx, PENDING_CARDS_SELECTOR), "an answered card is not waiting any more");
    assert_eq!(chat.read_with(vcx, |c, cx| c.pending_card_count(cx)), 0);
}

/// Reject opens an optional reason row first; confirming sends the rejection.
#[gpui::test]
fn rejecting_a_plan_asks_for_a_reason_then_sends(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (_chat, vcx) = open(cx, &store, &agent);
    click(vcx, PLAN_REJECT_SELECTOR);
    assert!(rec.answers().is_empty(), "the first click only opens the reason row");
    click(vcx, REJECT_CONFIRM_SELECTOR);
    let answers = rec.answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].1, DecisionAnswer::Reject { reason: None });
    assert!(matches!(state_of(&store, vcx, d.id), Some(DecisionState::Rejected { reason: None })));
}

/// A question: Send stays disabled until the daemon's own check would accept the answers.
#[gpui::test]
fn a_question_sends_only_valid_answers(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Form { form: form() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (_chat, vcx) = open(cx, &store, &agent);

    assert!(drawn(vcx, FORM_SEND_SELECTOR));
    click(vcx, FORM_SEND_SELECTOR);
    assert!(rec.answers().is_empty(), "nothing is picked: Send is disabled");
    click(vcx, option_selector("db", 1));
    click(vcx, FORM_SEND_SELECTOR);
    assert!(rec.answers().is_empty(), "the yes/no has no default and is required");
    click(vcx, option_selector("tests", 0));
    click(vcx, option_selector("feat", 1));
    click(vcx, FORM_SEND_SELECTOR);
    let answers = rec.answers();
    assert_eq!(answers.len(), 1);
    let DecisionAnswer::Answers { answers } = &answers[0].1 else { panic!("{:?}", answers[0].1) };
    assert_eq!(
        answers,
        &vec![
            FormAnswer { id: "db".into(), value: AnswerValue::Text("sqlite".into()) },
            FormAnswer { id: "tests".into(), value: AnswerValue::Bool(true) },
            FormAnswer { id: "feat".into(), value: AnswerValue::Many(vec!["b".into()]) },
        ]
    );
    assert!(matches!(state_of(&store, vcx, d.id), Some(DecisionState::Answered { .. })));
}

/// A skill grant: switches narrow the request, Bash patterns are never granted, the answer carries the narrowed grants.
#[gpui::test]
fn a_skill_grant_sends_the_narrowed_grants(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::SkillGrant { card: Box::new(grant(SkillRisk::Caution, false)) }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (_chat, vcx) = open(cx, &store, &agent);

    assert!(drawn(vcx, GRANT_LOAD_SELECTOR));
    click(vcx, GRANT_NETWORK_SELECTOR);
    click(vcx, GRANT_LOAD_SELECTOR);
    let answers = rec.answers();
    assert_eq!(answers.len(), 1);
    let DecisionAnswer::Approve { grants: Some(g), edited_plan: None, .. } = &answers[0].1 else { panic!("{:?}", answers[0].1) };
    assert_eq!(g, &SkillGrants { network: false, tools: vec!["write_file".into()], paths: vec![] });
    assert!(g.within(&grant(SkillRisk::Caution, false).requested));
}

/// A harmful skill cannot be loaded from its card without typing its name.
#[gpui::test]
fn a_harmful_skill_needs_its_name_typed(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::SkillGrant { card: Box::new(grant(SkillRisk::Harmful, true)) }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (_chat, vcx) = open(cx, &store, &agent);

    assert!(drawn(vcx, GRANT_CONFIRM_SELECTOR), "the confirmation field is there");
    click(vcx, GRANT_LOAD_SELECTOR);
    assert!(rec.answers().is_empty(), "disabled until the name is typed");
    click(vcx, GRANT_CONFIRM_SELECTOR);
    vcx.simulate_input("pdf-tool");
    click(vcx, GRANT_LOAD_SELECTOR);
    assert!(rec.answers().is_empty(), "a near miss does not count");
    vcx.simulate_input("s");
    click(vcx, GRANT_LOAD_SELECTOR);
    assert_eq!(rec.answers().len(), 1, "typed exactly: loads");
}

/// A failed answer keeps the card and says why; the next click can try again.
#[gpui::test]
fn a_failed_answer_keeps_the_card(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (chat, vcx) = open(cx, &store, &agent);
    *rec.fail.lock().unwrap() = Some("the daemon went away".into());
    click(vcx, PLAN_APPROVE_SELECTOR);
    assert!(drawn(vcx, PLAN_APPROVE_SELECTOR), "still there");
    let error = chat.read_with(vcx, |c, _| c.card_ui().error(d.id).map(str::to_string));
    assert_eq!(error.as_deref(), Some("the daemon went away"));
    assert!(!chat.read_with(vcx, |c, _| c.card_ui().is_busy(d.id)));
    click(vcx, PLAN_APPROVE_SELECTOR);
    assert_eq!(rec.answers().len(), 1, "the retry went through");
}

/// More than three waiting cards: three above the composer, the rest counted.
#[gpui::test]
fn at_most_three_cards_wait_above_the_composer(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let ids: Vec<DecisionId> = (0..5)
        .map(|i| {
            let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10 + i);
            let id = d.id;
            rec.decisions.lock().unwrap().push(d);
            id
        })
        .collect();
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| ids.iter().all(|i| s.decision(*i).is_some()));
    let (chat, vcx) = open(cx, &store, &agent);
    let (shown, more) = chat.read_with(vcx, |c, cx| c.pending_cards(cx));
    assert_eq!(shown.iter().map(|d| d.id).collect::<Vec<_>>(), ids[..3].to_vec(), "oldest first");
    assert_eq!(more, 2);
    assert_eq!(chat.read_with(vcx, |c, cx| c.pending_card_count(cx)), 5);
}

/// `/pdf:ex` completes to the loaded skill's command; a skill that is not loaded offers nothing.
#[gpui::test]
fn slash_completes_skill_commands_of_loaded_skills(cx: &mut TestAppContext) {
    let rec = rec();
    *rec.shelf.lock().unwrap() = vec![
        entry("pdf-tools", SkillState::Loaded, vec![script("extract", Some("<file>")), script("merge", None)]),
        entry("draft-skill", SkillState::Scanned, vec![script("secret", None)]),
    ];
    let (store, agent) = connect(cx, &rec);
    store.update(cx, |s, cx| s.refresh_skills(agent.id, cx)).detach();
    pump(cx, &store, |s| !s.skills_for(agent.id).is_empty());
    let (chat, vcx) = open(cx, &store, &agent);

    type_text(&chat, vcx, "/pdf:ex");
    let Some(Suggestions::SkillCommand { items, start, end, .. }) = chat.read_with(vcx, |c, cx| c.suggestions(cx)) else { panic!("no skill suggestions") };
    assert_eq!((start, end), (0, 7));
    assert_eq!(items.iter().map(|i| i.label()).collect::<Vec<_>>(), vec!["pdf-tools:extract"]);

    assert!(chat.update(vcx, |c, cx| c.accept_suggestion(None, cx)));
    assert_eq!(composer_text(&chat, vcx), "/pdf-tools:extract ", "a command with arguments leaves the caret after a space");
    assert!(chat.read_with(vcx, |c, cx| c.suggestions(cx)).is_none(), "once the arguments start nothing is offered");

    // The skill that is only Scanned has no commands for the owner.
    type_text(&chat, vcx, "/secret");
    assert!(!matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::SkillCommand { .. })));

    // A command without arguments typed in full sends: accept says "nothing to complete".
    type_text(&chat, vcx, "/pdf-tools:merge");
    assert!(!chat.update(vcx, |c, cx| c.accept_suggestion(None, cx)));
    assert_eq!(composer_text(&chat, vcx), "/pdf-tools:merge");

    // Built-in commands still win while they match.
    type_text(&chat, vcx, "/a");
    assert!(matches!(chat.read_with(vcx, |c, cx| c.suggestions(cx)), Some(Suggestions::Slash(_))));
}

/// The row of a `Part::Decision` in the transcript: a pointer while the card is open above, the outcome once answered.
#[gpui::test]
fn the_transcript_row_follows_the_card(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (chat, vcx) = open(cx, &store, &agent);
    let message = Message {
        id: MessageId::new(),
        category: agent.category,
        room: agent.room,
        author: Author::Agent(agent.id),
        created_ms: 11,
        parts: vec![Part::Decision { decision: d.id, class: DecisionClass::Plan, title: d.title() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    rec.mock.emit(Event::MessageCreated(message));
    for _ in 0..200 {
        vcx.run_until_parked();
        if chat.read_with(vcx, |c, _| c.rows().iter().any(is_decision_row)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(chat.read_with(vcx, |c, _| c.rows().iter().any(is_decision_row)), "the part is a row");
    // One live card only: the panel above the composer (a second Approve button would make this selector ambiguous).
    assert!(drawn(vcx, PLAN_APPROVE_SELECTOR));
    click(vcx, PLAN_APPROVE_SELECTOR);
    assert!(matches!(state_of(&store, vcx, d.id), Some(DecisionState::Approved { .. })));
    assert!(!drawn(vcx, PENDING_CARDS_SELECTOR));
    assert!(!drawn(vcx, PLAN_APPROVE_SELECTOR), "the resolved row has no buttons");
}

fn is_decision_row(r: &mlc_ui_chat::model::Row) -> bool { matches!(r.kind, mlc_ui_chat::model::RowKind::Part { row: mlc_ui_chat::model::PartRow::Decision, .. }) }

/// Edit turns the plan into inputs; sending changed text approves with `edited_plan`, sending it unchanged is a plain approval.
#[gpui::test]
fn editing_a_plan_sends_the_edited_plan(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (chat, vcx) = open(cx, &store, &agent);

    click(vcx, PLAN_EDIT_SELECTOR);
    assert!(drawn(vcx, PLAN_GOAL_SELECTOR), "the editor is open");
    assert!(rec.answers().is_empty());
    click(vcx, PLAN_GOAL_SELECTOR);
    vcx.simulate_input(" and summarize it");
    click(vcx, PLAN_APPROVE_SELECTOR);
    let answers = rec.answers();
    assert_eq!(answers.len(), 1);
    let DecisionAnswer::Approve { edited_plan: Some(p), .. } = &answers[0].1 else { panic!("{:?}", answers[0].1) };
    assert_eq!(p.goal, "extract the text of a.pdf and summarize it");
    assert_eq!(p.steps, plan().steps, "the steps are untouched");
    assert_eq!(p.skill.as_deref(), Some("pdf-tools"), "the plan stays the plan of its skill");
    assert!(matches!(state_of(&store, vcx, d.id), Some(DecisionState::Approved { edited: true, .. })));
    assert_eq!(chat.read_with(vcx, |c, cx| c.agent_waiting(cx)), 0);
}

/// An unchanged edit is a plain approval, not an "edited" one.
#[gpui::test]
fn sending_an_unchanged_edit_is_a_plain_approval(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (_chat, vcx) = open(cx, &store, &agent);
    click(vcx, PLAN_EDIT_SELECTOR);
    click(vcx, PLAN_APPROVE_SELECTOR);
    assert!(matches!(&rec.answers()[0].1, DecisionAnswer::Approve { edited_plan: None, .. }));
}

/// A waiting card makes its agent "waiting for you"; identical permission requests fold into one card.
#[gpui::test]
fn waiting_state_and_permission_dedupe(cx: &mut TestAppContext) {
    let rec = rec();
    let (store, agent) = connect(cx, &rec);
    let d = decision(&agent, DecisionKind::Plan { plan: plan() }, 10);
    rec.decisions.lock().unwrap().push(d.clone());
    store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
    pump(cx, &store, |s| s.decision(d.id).is_some());
    let (chat, vcx) = open(cx, &store, &agent);
    assert_eq!(chat.read_with(vcx, |c, cx| c.agent_waiting(cx)), 1);

    let ask = |ms: u64| PermissionRequest {
        id: PermissionId::new(),
        agent: agent.id,
        category: agent.category,
        subject: PermissionSubject::Command { command: "cargo build".into(), cwd: "/tmp".into() },
        reason: "not a known tool".into(),
        signature: "cargo build".into(),
        resolution: PermissionResolution::Pending,
        created_ms: ms,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    };
    for ms in [20, 21, 22] {
        rec.mock.emit(Event::PermissionRequested(ask(ms)));
    }
    for _ in 0..200 {
        vcx.run_until_parked();
        if store.read_with(vcx, |s, _| s.permissions.len() >= 3) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let groups = chat.read_with(vcx, |c, cx| c.loose_permission_groups(cx));
    assert_eq!(groups.len(), 1, "one card for three identical requests");
    assert_eq!(groups[0].repeats, 2);
    assert_eq!(groups[0].request.created_ms, 20, "the oldest keeps the card");
}

/// The review panel fits any window: its footer (the answer buttons) is inside the window and the panel is never taller than it.
#[gpui::test]
fn review_panel_fits_short_windows(cx: &mut TestAppContext) {
    for kind in 0..3 {
        let rec = rec();
        let (store, agent) = connect(cx, &rec);
        let kind = match kind {
            0 => DecisionKind::SkillGrant { card: Box::new(grant(SkillRisk::Harmful, false)) },
            1 => DecisionKind::Plan { plan: plan() },
            _ => DecisionKind::Form { form: form() },
        };
        let d = decision(&agent, kind, 10);
        rec.decisions.lock().unwrap().push(d.clone());
        store.update(cx, |s, cx| s.refresh_decisions(cx)).detach();
        pump(cx, &store, |s| s.decision(d.id).is_some());
        let (_chat, vcx) = open(cx, &store, &agent);
        for h in [260., 360., 520., 800., 1400.] {
            vcx.simulate_resize(size(px(900.), px(h)));
            vcx.run_until_parked();
            refresh(vcx);
            refresh(vcx);
            let panel = vcx.debug_bounds(REVIEW_PANEL_SELECTOR).expect("the review panel is drawn");
            let (top, bottom) = (f32::from(panel.origin.y), f32::from(panel.origin.y + panel.size.height));
            assert!(top >= 0. && bottom <= h, "panel {top}..{bottom} inside a window of {h}");
            let footer = [PLAN_APPROVE_SELECTOR, GRANT_LOAD_SELECTOR, FORM_SEND_SELECTOR].iter().find_map(|s| vcx.debug_bounds(s));
            let footer = footer.expect("an answer button is drawn");
            let fb = f32::from(footer.origin.y + footer.size.height);
            eprintln!("H={h}: panel={top}..{bottom} button_bottom={fb}");
            assert!(fb <= bottom + 1. && f32::from(footer.origin.y) >= top, "the answer buttons are inside the panel: {footer:?} vs {panel:?}");
        }
    }
}
