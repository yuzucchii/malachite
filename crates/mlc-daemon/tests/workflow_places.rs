//! The places of a workflow (docs/specs/pragma-engine.md §4): as many agents are at work at once as may be and never more,
//! whatever wakes them. Eight agents are in the middle of their tasks when only two may work, and all eight finish.

mod workflow_swarm;

use mlc_daemon::usage::testing;
use mlc_protocol::usage::{HoldReason, RESUME_SLACK_MS};
use mlc_protocol::*;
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
