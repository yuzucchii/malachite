//! The places of a workflow (docs/specs/pragma-engine.md §4): as many agents are at work at once as may be and never more,
//! whatever wakes them. Eight agents are in the middle of their tasks when only two may work, and all eight finish.

mod workflow_swarm;

use mlc_daemon::usage::testing;
use mlc_protocol::usage::{HoldReason, RESUME_SLACK_MS};
use mlc_protocol::workflow::ReviewSpec;
use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::*;
use serde_json::json;
use std::time::Duration;
use workflow_swarm::*;

const EIGHT: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

/// Eight tasks that change nothing, and nobody looks at the result.
fn eight() -> WorkflowSpec {
    let tasks = EIGHT.iter().map(|n| TaskSpec { writes: Some(vec![]), ..task(n) }).collect();
    WorkflowSpec { review: Some(workflow::ReviewSpec { rounds: 0, ..Default::default() }), ..plan(vec![phase("p1", tasks)]) }
}

async fn steer(fx: &Fx, action: WorkflowAction) {
    let id = fx.workflow().await.id;
    fx.c.call(Request::SteerWorkflow { id, action }).await.unwrap();
}

async fn at_once(fx: &Fx, n: u8) { steer(fx, WorkflowAction::Limits { max_parallel: Some(n), budget_micro_usd: None }).await }

/// All eight are asked and think.
async fn all_think(fx: &Fx) { fx.when("eight at work", |t| t.thinking() == EIGHT.len()).await }

async fn nobody_thinks(fx: &Fx) { fx.when("nobody at work", |t| t.thinking() == 0).await }

/// From here on never more than two work; each goes on in its own conversation, and all eight finish.
async fn two_by_two(fx: Fx) {
    fx.when("two at work", |t| t.thinking() == 2).await;
    // Longer than an agent at rest is given before it is told to go on.
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    let w = fx.workflow().await;
    assert_eq!(fx.team.most(), 2, "{}", short(&w));
    assert_eq!((w.tasks().filter(|t| t.queued).count(), w.max_parallel), (6, Some(2)), "the card says who waits: {}", short(&w));
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.progress(), w.spend.agents), (WorkflowState::Done, (8, 8), 8), "{report}");
    assert!(w.tasks().all(|t| t.tried.is_empty() && !t.queued), "{}", short(&w));
    assert_eq!(fx.team.most(), 2, "more than two worked at once");
    assert_eq!(fx.workers().await.len(), 8);
    fx.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_pause_only_as_many_go_on_as_may() {
    let fx = project(Team::ruled(|_, _, _| Some(finish("Done.").after("go"))), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    steer(&fx, WorkflowAction::Pause).await;
    nobody_thinks(&fx).await;
    at_once(&fx, 2).await;
    fx.team.count_anew();
    steer(&fx, WorkflowAction::Resume).await;
    two_by_two(fx).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_only_as_many_go_on_as_may() {
    let fx = project(Team::ruled(|_, _, _| Some(finish("Done.").after("go"))), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    at_once(&fx, 2).await;
    let team = fx.team.clone();
    let fx = fx.restart(|_| team.count_anew()).await;
    two_by_two(fx).await;
}

/// The limit of the account stops all eight; it is over when only two may work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_usage_limit_only_as_many_go_on_as_may() {
    let fx = project(Team::ruled(|_, nth, _| Some(if nth == 0 { bash("ls").after("first") } else { finish("Done.").after("go") })), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    let until = testing::now(&fx.daemon) + 3_600_000;
    testing::limit_reached(&fx.daemon, fx.agent_of("a").await.id, Some(until), Some("five_hour"), HoldReason::LimitReached).await;
    fx.team.open("first");
    fx.until("it waits for the limit", |w| w.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Limit)).await;
    nobody_thinks(&fx).await;
    at_once(&fx, 2).await;
    fx.until("two have a place", |w| w.tasks().filter(|t| t.queued).count() == 6).await;
    fx.team.count_anew();
    testing::advance_clock(&fx.daemon, 3_600_000 + 120_000);
    two_by_two(fx).await;
}

/// The owner lowers the limit while all eight work: nobody is cut, and whoever ends its turn without a report waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lower_limit_lets_turns_end_and_then_holds() {
    let fx = project(Team::ruled(|_, nth, _| Some(if nth == 0 { say("Halfway there.").after("first") } else { finish("Done.").after("go") })), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    at_once(&fx, 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.team.thinking(), 8, "a running turn is not cut");
    fx.team.open("first");
    nobody_thinks(&fx).await;
    fx.team.count_anew();
    two_by_two(fx).await;
}

/// An agent the owner writes to while the workflow is paused answers him, and has a place when the others go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_answers_the_owner_when_a_pause_ends_counts() {
    let fx = project(Team::ruled(|_, _, _| Some(finish("Done.").after("go"))), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    steer(&fx, WorkflowAction::Pause).await;
    nobody_thinks(&fx).await;
    at_once(&fx, 2).await;
    fx.team.count_anew();
    let room = fx.agent_of("h").await.room;
    fx.c.call(Request::PostMessage { room, text: "Go on with yours.".into(), attachments: vec![] }).await.unwrap();
    fx.when("h answers", |t| t.thinking() == 1).await;
    steer(&fx, WorkflowAction::Resume).await;
    two_by_two(fx).await;
}

/// The limit of the account is over while mlcd is off: at its start it wakes nobody who has no place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_usage_limit_that_ends_while_mlcd_is_off_wakes_nobody_without_a_place() {
    let fx = project(Team::ruled(|_, nth, _| Some(if nth == 0 { bash("ls").after("first") } else { finish("Done.").after("go") })), &[]).await;
    fx.start(eight()).await.unwrap();
    all_think(&fx).await;
    // An agent goes on a minute after the reset: that is in five seconds.
    let until = testing::now(&fx.daemon) + 5_000 - RESUME_SLACK_MS;
    testing::limit_reached(&fx.daemon, fx.agent_of("a").await.id, Some(until), Some("five_hour"), HoldReason::LimitReached).await;
    fx.team.open("first");
    // All eight were stopped by it in the middle of their turn, and are to go on after it.
    while fx.agents().await.iter().any(|a| a.meta.workflow.is_some() && a.state != AgentState::Idle) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let team = fx.team.clone();
    let fx = fx
        .restart(|rec| {
            rec["at_once"] = 2.into();
            std::thread::sleep(Duration::from_millis(5_000));
            team.count_anew();
        })
        .await;
    two_by_two(fx).await;
}

// ───────────────────────────── who waits for a place, and is woken ─────────────────────────────

/// Tasks that change nothing, and nobody looks at the result.
fn only(names: &[&str]) -> PhaseSpec { phase("p1", names.iter().map(|n| TaskSpec { writes: Some(vec![]), ..task(n) }).collect()) }

fn unseen(phases: Vec<PhaseSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(ReviewSpec { rounds: 0, ..Default::default() }), ..plan(phases) } }

fn waiting(w: &WorkflowStatus) -> Vec<&str> { w.tasks().filter(|t| t.queued).map(|t| t.name.as_str()).collect() }

/// A pause, and after it only one may work: the first of the plan.
async fn one_goes_on(fx: &Fx, wait: &[&str]) {
    steer(fx, WorkflowAction::Pause).await;
    nobody_thinks(fx).await;
    at_once(fx, 1).await;
    steer(fx, WorkflowAction::Resume).await;
    one_works(fx, wait).await;
}

async fn one_works(fx: &Fx, wait: &[&str]) {
    fx.until("one has a place, the others wait", |w| waiting(w) == wait).await;
    fx.when("one at work", |t| t.thinking() == 1).await;
    fx.team.count_anew();
}

async fn write_to(fx: &Fx, task: &str, text: &str) {
    let room = fx.agent_of(task).await.room;
    fx.c.call(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await.unwrap();
}

async fn off(fx: &Fx, task: &str) {
    let id = fx.agent_of(task).await.id;
    fx.c.call(Request::AgentOff { agent: AgentRef::Id { id }, confirm_busy: true }).await.unwrap();
}

/// `block` has the only place; `find` reports a list, and each entry gets an agent.
fn a_list() -> (std::sync::Arc<Team>, WorkflowSpec) {
    let team = Team::ruled(|who, _, _| {
        Some(match who {
            "find" => report(json!({"summary": "Looked for them.", "items": ["one", "two"]})).after("find"),
            "block" => finish("Done.").after("go"),
            _ => finish("Done."),
        })
    });
    let fix = TaskSpec { each_from: Some("find".into()), goal: "This is finished: {item}.".into(), writes: Some(vec![]), ..task("fix") };
    (team, unseen(vec![only(&["block", "find"]), PhaseSpec { tasks: vec![fix], ..phase("p2", vec![]) }]))
}

async fn both_entries_get_an_agent(fx: Fx) {
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(w.tasks().filter(|t| t.of.as_deref() == Some("fix") && t.is_done()).count(), 2, "{}", short(&w));
    fx.daemon.shutdown().await;
}

/// The owner writes to an agent that waits for a place, and it finishes its task: its list counts like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_of_one_that_waits_for_a_place_is_kept() {
    let (team, spec) = a_list();
    let fx = project(team, &[]).await;
    fx.start(spec).await.unwrap();
    fx.when("both at work", |t| t.thinking() == 2).await;
    one_goes_on(&fx, &["find"]).await;
    fx.team.open("find");
    write_to(&fx, "find", "Go on with yours.").await;
    fx.until("it reported", |w| w.task("find").is_some_and(TaskStatus::is_done)).await;
    both_entries_get_an_agent(fx).await;
}

/// The same after a restart, where nothing says that his message has it go on with its task: what it reports in the turn that
/// answers him is not taken for its task without its list, and it reports again when it has a place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_to_the_owner_while_it_waits_is_no_report_without_its_list() {
    let (team, spec) = a_list();
    let fx = project(team, &[]).await;
    fx.start(spec).await.unwrap();
    fx.when("both at work", |t| t.thinking() == 2).await;
    at_once(&fx, 1).await;
    let fx = fx.restart(|_| ()).await;
    one_works(&fx, &["find"]).await;
    fx.team.open("find");
    let before = fx.team.turns("find");
    write_to(&fx, "find", "What do you see?").await;
    fx.when("it answered", |t| t.turns("find") > before && t.who_thinks() == ["block"]).await;
    both_entries_get_an_agent(fx).await;
}

/// A checker that waits for a place answers the owner, and proves a blocker in that turn: it goes back to who did the work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_findings_of_one_that_waits_for_a_place_are_kept() {
    let team = Team::new(
        vec![
            ("block", vec![finish("Done.").after("go")]),
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "right\n"), report(json!({"summary": "Fixed it.", "answers": [answer("F1", "fixed")]}))]),
            ("check-api", vec![bash("cat api.txt").after("look"), found(vec![finding("api.txt says wrong", "api.txt:1", "blocker")])]),
            ("check-api-2", vec![bash("cat api.txt"), report(json!({"summary": "Looked again.", "findings": [], "answers": [answer("F1", "fixed")]}))]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    let api = PhaseSpec { review: Some(ReviewSpec { rounds: 3, ..Default::default() }), ..phase("p2", vec![TaskSpec { needs: Some(vec![]), ..task("api") }]) };
    fx.start(unseen(vec![only(&["block"]), api])).await.unwrap();
    fx.when("the checker looks", |t| t.who_thinks() == ["block", "check-api"]).await;
    one_goes_on(&fx, &["check-api"]).await;
    fx.team.open("look");
    write_to(&fx, "check-api", "Go on with yours.").await;
    fx.until("it reported", |w| w.task("check-api").is_some_and(TaskStatus::is_done)).await;
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"), "{}\n{report}", short(&w));
    fx.daemon.shutdown().await;
}

/// The owner says yes to all cards.
async fn answer_cards(fx: &Fx, many: usize) {
    let Response::OwnerDecisions(cards) = fx.c.call(Request::ListDecisions { category: Some(fx.cat), agent: None, pending_only: true }).await.unwrap() else { panic!() };
    assert_eq!(cards.len(), many);
    for d in cards {
        let answers = vec![FormAnswer { id: "q".into(), value: AnswerValue::Bool(true) }];
        fx.c.call(Request::AnswerDecision { id: d.id, answer: DecisionAnswer::Answers { answers } }).await.unwrap();
    }
}

/// The owner answers the cards of three agents that wait for a place: nobody begins before there is one, and then each has
/// its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_to_cards_wait_for_a_place_too() {
    let form = json!({"questions": [{"id": "q", "type": "yes_no", "label": "Is it blue?"}]});
    let team = Team::ruled(move |who, nth, _| {
        Some(match (who, nth) {
            ("block", _) => finish("Done.").after("go"),
            (_, 0) => call("ask_user", form.clone()),
            (_, 1) => say("I wait for the answer."),
            _ => finish("Done.").after("go"),
        })
    });
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![only(&["block", "q1", "q2", "q3"])])).await.unwrap();
    fx.when("all have asked", |t| t.who_thinks() == ["block"] && t.total() == 7).await;
    one_goes_on(&fx, &["q1", "q2", "q3"]).await;
    answer_cards(&fx, 3).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let w = fx.workflow().await;
    assert_eq!((fx.team.most(), waiting(&w)), (1, vec!["q1", "q2", "q3"]), "{}", short(&w));
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.progress(), fx.team.most()), (WorkflowState::Done, (4, 4), 1), "{report}");
    for q in ["q1", "q2", "q3"] {
        let heard = fx.team.heard(q);
        assert!(heard.len() == 2 && heard[1].contains("The owner answered your questions"), "its answer, once, and nothing else: {heard:#?}");
    }
    fx.daemon.shutdown().await;
}

/// The owner answers a card while the workflow is paused, and writes to the same agent: it goes on without having waited for a
/// place, and gets the answer all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_given_during_a_pause_is_handed_over_after_it() {
    let form = json!({"questions": [{"id": "q", "type": "yes_no", "label": "Is it blue?"}]});
    let team = Team::new(vec![("q", vec![call("ask_user", form), say("I wait for the answer."), say("Hello.").after("hello"), finish("Done.")])], vec![]);
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![only(&["q"])])).await.unwrap();
    fx.when("it has asked", |t| t.total() == 2 && t.thinking() == 0).await;
    steer(&fx, WorkflowAction::Pause).await;
    answer_cards(&fx, 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fx.team.total(), 2, "nothing begins during a pause");
    write_to(&fx, "q", "Are you there?").await;
    fx.when("it answers him", |t| t.thinking() == 1).await;
    steer(&fx, WorkflowAction::Resume).await;
    fx.team.open("hello");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    let heard = fx.team.heard("q");
    assert!(heard.len() == 3 && heard[2].contains("The owner answered your questions"), "{heard:#?}");
    fx.daemon.shutdown().await;
}

/// An agent that waits for a place answers the owner, and knows that its task stands still: it does not go on with it before
/// it has one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_waits_answers_the_owner_and_is_told_that_its_task_stands_still() {
    let team = Team::new(vec![("a", vec![finish("Done.").after("go")]), ("b", vec![say("It is blue.").after("hello"), finish("Done.")])], vec![]);
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![only(&["a", "b"])])).await.unwrap();
    fx.when("both at work", |t| t.thinking() == 2).await;
    one_goes_on(&fx, &["b"]).await;
    fx.team.open("hello");
    write_to(&fx, "b", "Which colour is it?").await;
    fx.when("it answers", |t| t.turns("b") == 2 && t.who_thinks() == ["a"]).await;
    let heard = fx.team.heard("b");
    assert!(heard[1].contains("Which colour is it?") && heard[1].contains(mlc_agent::swarm::STANDS_STILL), "{heard:#?}");
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!((fx.team.turns("b"), waiting(&fx.workflow().await)), (2, vec!["b"]));
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    let heard = fx.team.heard("b");
    assert!(heard.len() == 3 && heard[2].contains("go on with your task") && !heard[2].contains(mlc_agent::swarm::STANDS_STILL), "{heard:#?}");
    fx.daemon.shutdown().await;
}

async fn is_the_owners_to_decide(fx: Fx) {
    let w = fx.until("b is off, and the owner is asked", |w| w.task("b").is_some_and(|t| t.ask.is_some() || t.state.is_finished())).await;
    assert_eq!(w.task("b").and_then(|t| t.ask.as_ref()).map(|a| a.fault), Some(TaskFault::Stopped), "{}", short(&w));
    assert_eq!(fx.agent_of("b").await.state, AgentState::Stopped);
    fx.daemon.shutdown().await;
}

/// The owner turns an agent off that waits for a place after a restart: nobody brings it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_is_turned_off_while_it_waits_after_a_restart_stays_off() {
    let fx = project(Team::ruled(|who, _, _| Some(finish("Done.").after(if who == "a" { "a" } else { "b" }))), &[]).await;
    fx.start(unseen(vec![only(&["a", "b"])])).await.unwrap();
    fx.when("both at work", |t| t.thinking() == 2).await;
    at_once(&fx, 1).await;
    let fx = fx.restart(|_| ()).await;
    one_works(&fx, &["b"]).await;
    off(&fx, "b").await;
    fx.team.open("a");
    is_the_owners_to_decide(fx).await;
}

/// The same just after it got its place, before it was told to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_is_turned_off_as_it_gets_its_place_stays_off() {
    let fx = project(Team::ruled(|who, _, _| Some(finish("Done.").after(if who == "a" { "a" } else { "b" }))), &[]).await;
    fx.start(unseen(vec![only(&["a", "b"])])).await.unwrap();
    fx.when("both at work", |t| t.thinking() == 2).await;
    steer(&fx, WorkflowAction::Pause).await;
    nobody_thinks(&fx).await;
    steer(&fx, WorkflowAction::Resume).await;
    fx.until("both have a place", |w| waiting(w).is_empty() && w.paused.is_none()).await;
    assert_eq!(fx.team.thinking(), 0, "nobody was told yet");
    off(&fx, "b").await;
    is_the_owners_to_decide(fx).await;
}

/// Who was at work when mlcd stopped goes on first, not one that waited then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_had_the_place_before_a_restart_has_it_again() {
    let fx = project(Team::ruled(|_, _, _| Some(finish("Done.").after("go"))), &[]).await;
    fx.start(unseen(vec![only(&["a", "b", "c"])])).await.unwrap();
    fx.when("all at work", |t| t.thinking() == 3).await;
    steer(&fx, WorkflowAction::Pause).await;
    nobody_thinks(&fx).await;
    at_once(&fx, 1).await;
    // Who answers the owner has the place when it goes on.
    write_to(&fx, "c", "Go on with yours.").await;
    fx.when("c answers", |t| t.who_thinks() == ["c"]).await;
    steer(&fx, WorkflowAction::Resume).await;
    one_works(&fx, &["a", "b"]).await;
    let fx = fx.restart(|_| ()).await;
    one_works(&fx, &["a", "b"]).await;
    assert_eq!(fx.team.who_thinks(), ["c"]);
    fx.team.open("go");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.progress(), fx.team.most()), (WorkflowState::Done, (3, 3), 1), "{report}");
    fx.daemon.shutdown().await;
}
