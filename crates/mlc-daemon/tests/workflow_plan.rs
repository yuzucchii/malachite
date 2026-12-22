//! The plan of a workflow on a real daemon with scripted agents (docs/specs/pragma-engine.md §2, §4, §8, §14 E1): what waits
//! for what, lists that become agents, phases that are written later, and what the orchestrator and the owner change while
//! it runs. Reviews are off here unless a test is about them (`workflow_reviews.rs`).

mod workflow_swarm;

use mlc_protocol::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use workflow_swarm::*;

/// A worker that writes its own file and reports it.
fn does(name: &str, answered: usize) -> Step {
    match answered {
        0 => write(&format!("{name}.txt"), &format!("{name} was here\n")),
        1 => finish(&format!("Wrote {name}.txt.")),
        _ => say("ok"),
    }
}

/// Everybody writes a file; `special` first.
fn team(special: impl Fn(&str, usize, &str) -> Option<Step> + Send + Sync + 'static) -> Arc<Team> { Team::ruled(move |n, a, brief| special(n, a, brief).or_else(|| Some(does(n, a)))) }

fn needs(name: &str, what: &[&str]) -> TaskSpec { TaskSpec { needs: Some(what.iter().map(|w| w.to_string()).collect()), ..task(name) } }

/// Without a review of the whole result.
fn unseen(phases: Vec<PhaseSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(ReviewSpec { rounds: 0, ..Default::default() }), ..plan(phases) } }

fn done(w: &WorkflowStatus, task: &str) -> bool { w.task(task).is_some_and(TaskStatus::is_done) }

fn asks(w: &WorkflowStatus, task: &str) -> bool { w.task(task).is_some_and(|t| t.ask.is_some()) }

async fn steer(f: &Fx, args: Value) -> ToolOutput { f.tool("steer_workflow", args).await }

async fn steered(f: &Fx, args: Value) {
    let o = steer(f, args).await;
    assert!(!o.is_error, "{}", o.output);
}

fn written(name: &str) -> Value { serde_json::to_value(TaskSpec { writes: Some(vec![format!("{name}.txt")]), ..task(name) }).unwrap() }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_phases_one_after_the_other() {
    let f = project(team(|n, a, _| (n == "c" && a == 0).then(|| bash("cat a.txt b.txt > c.txt"))), &[]).await;
    f.start(unseen(vec![phase("one", vec![task("a"), task("b")]), phase("two", vec![task("c")]), phase("three", vec![task("d")])])).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress(), w.spend.agents), (WorkflowState::Done, (4, 4), 4), "{w:#?}");
    assert!(w.phases.iter().all(|p| p.state == PhaseState::Done) && w.current_phase == 2);
    assert_eq!(f.on("boss", "c.txt").await.as_deref(), Some("a was here\nb was here\n"));
    let t = |n: &str| w.task(n).unwrap().clone();
    assert!(t("c").started_ms >= t("a").finished_ms && t("c").started_ms >= t("b").finished_ms && t("d").started_ms >= t("c").finished_ms, "{w:#?}");
    let brief = &f.team.briefs("c")[0];
    assert!(brief.contains("- a: Wrote a.txt.") && brief.contains("- b: Wrote b.txt."), "{brief}");
    assert!(report.contains("is done: 4 of 4 tasks done, 4 agents"), "{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn needs_starts_a_task_while_a_slow_neighbour_of_what_it_needs_still_runs() {
    let f = project(
        team(|n, a, _| match (n, a) {
            ("slow", 1) => Some(finish("Wrote slow.txt.").after("slow")),
            ("next", 0) => Some(bash("cat first.txt > next.txt; ls")),
            _ => None,
        }),
        &[],
    )
    .await;
    f.start(unseen(vec![phase("one", vec![task("first"), task("slow")]), phase("two", vec![needs("next", &["first"]), needs("free", &[]), task("last")])])).await.unwrap();
    let w = f.until("what needs only `first` is done", |w| done(w, "next") && done(w, "free")).await;
    assert_eq!((state(&w, "slow"), state(&w, "last")), (&TaskState::Running, &TaskState::Waiting), "{w:#?}");
    assert_eq!(f.on("boss", "next.txt").await.as_deref(), Some("first was here\n"));
    assert!(w.task("free").unwrap().started_ms < w.task("first").unwrap().finished_ms, "`needs: []` waits for nothing: {w:#?}");
    f.team.open("slow");
    let (w, _) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (5, 5)));
    assert!(w.task("last").unwrap().started_ms >= w.task("slow").unwrap().finished_ms);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_need_skips_only_what_needs_it() {
    let f = project(team(|n, a, _| (n == "bad" && a == 0).then(|| finish("FAILED: there is no such service."))), &[]).await;
    let spec = unseen(vec![phase("one", vec![task("bad"), task("good")]), phase("two", vec![needs("on-bad", &["bad"]), needs("on-good", &["good"])]), phase("three", vec![needs("behind", &["on-bad"]), task("last")])]);
    f.start(WorkflowSpec { on_failure: OnFailure::Continue, ..spec }).await.unwrap();
    let (w, report) = f.ended().await;
    for t in ["on-bad", "behind"] {
        assert_eq!(state(&w, t), &TaskState::Skipped, "{w:#?}");
        assert!(w.task(t).unwrap().note.as_deref().unwrap_or_default().contains("which was not done"), "{w:#?}");
    }
    assert!(["good", "on-good", "last"].iter().all(|t| done(&w, t)), "{w:#?}");
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 4), "every phase has something that is done: {w:#?}");
    assert!(report.contains("- bad (@bad") && report.contains("FAILED: there is no such service"), "{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_of_sixty_runs_twenty_at_once_and_loses_nothing() {
    // The first twenty wait for each other.
    let f = project(team(|n, a, _| (a == 1).then(|| finish(&format!("Wrote {n}.txt.")).after("full"))), &[]).await;
    let each: Vec<String> = (0..60).map(|i| format!("part {i:02}")).collect();
    let t = TaskSpec { each, task: "Do {item} of this project, exactly as your notes say, and touch only the file that belongs to your part of it.".into(), goal: "The {item} is finished.".into(), ..task("part") };
    f.start(WorkflowSpec { max_parallel: Some(20), ..unseen(vec![phase("all", vec![t])]) }).await.unwrap();
    let working = |w: &WorkflowStatus| w.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Work).count();
    f.until("twenty work at once", |w| working(w) == 20).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let w = f.workflow().await;
    assert_eq!((working(&w), w.spend.agents, &w.pace), (20, 20, &None), "the owner's own number is no reason to explain");
    f.team.open("full");
    loop {
        let w = f.workflow().await;
        assert!(working(&w) <= 20);
        if w.state.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress(), w.spend.agents), (WorkflowState::Done, (60, 60), 60));
    assert_eq!(f.files("boss").await.iter().filter(|p| p.starts_with("part")).count(), 60);
    assert!(report.contains("part: 60 of 60 done") && report.chars().count() <= 24_000, "{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_agents_report_becomes_one_agent_per_entry() {
    let f = project(
        team(|n, a, _| {
            let items = match n {
                "look-east" => json!(["fix the door", "fix the roof"]),
                "look-west" => json!(["Fix the  door", "fix the wall"]),
                "look-north" => json!([]),
                "nothing" => json!([]),
                _ => return None,
            };
            Some(if a == 0 { report(json!({"summary": format!("{n} saw it."), "items": items})) } else { say("ok") })
        }),
        &[],
    )
    .await;
    let list = |name: &str, from: &str| TaskSpec { each_from: Some(from.into()), goal: "This is finished: {item}.".into(), ..task(name) };
    let look = TaskSpec { each: ["east", "west", "north"].map(String::from).to_vec(), goal: "The {item} is looked at.".into(), writes: Some(vec![]), ..task("look") };
    f.start(unseen(vec![
        phase("looking", vec![look, TaskSpec { writes: Some(vec![]), ..task("nothing") }]),
        phase("fixing", vec![list("fix", "look"), list("none", "nothing"), needs("after", &["fix", "none"])]),
    ]))
    .await
    .unwrap();
    let (w, _) = f.ended().await;
    let fixes: Vec<&TaskStatus> = w.tasks().filter(|t| t.of.as_deref() == Some("fix")).collect();
    assert_eq!(fixes.iter().map(|t| t.item.as_deref().unwrap()).collect::<Vec<_>>(), ["fix the door", "fix the roof", "fix the wall"], "{w:#?}");
    assert!(fixes.iter().all(|t| t.is_done()) && done(&w, "after"));
    assert_eq!(state(&w, "none"), &TaskState::Done { summary: "Nothing to do: `nothing` reported no items.".into() });
    let brief = &f.team.briefs(&fixes[2].name)[0];
    assert!(brief.contains("fix the wall") && brief.contains("look-west saw it."), "it gets its entry and the report it came from: {brief}");
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 8), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_is_too_long_names_what_nobody_does() {
    let f = project(
        team(|n, a, _| {
            let items: Vec<String> = (1..=14).map(|i| format!("job {i:02}")).collect();
            (n == "look").then(|| if a == 0 { report(json!({"summary": "Saw it.", "items": items})) } else { say("ok") })
        }),
        &[],
    )
    .await;
    f.set("agents.pragma.max_agents", json!(10)).await;
    let many = TaskSpec { each_from: Some("look".into()), goal: "This is finished: {item}.".into(), ..task("job") };
    f.start(unseen(vec![phase("looking", vec![task("look")]), phase("doing", vec![many])])).await.unwrap();
    let (w, _) = f.ended().await;
    assert_eq!((w.state, w.spend.agents, w.progress()), (WorkflowState::Done, 10, (10, 10)), "{w:#?}");
    assert!(w.notes.iter().any(|n| n.starts_with("5 entries of the list of \"job\"") && n.contains("job 14")), "{:?}", w.notes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phase_without_tasks_is_written_when_everything_before_it_has_ended() {
    let f = project(team(|_, _, _| None), &[]).await;
    f.start(unseen(vec![phase("look", vec![task("a")]), phase("fix", vec![])])).await.unwrap();
    let w = f.until("the orchestrator has to write a phase", |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Plan)).await;
    assert!(done(&w, "a") && w.phases[1].tasks.is_empty());
    let o = steer(&f, json!({"context": "Go on."})).await;
    assert!(o.is_error && o.output.contains("phase \"fix\" has no tasks yet"), "{}", o.output);
    steered(&f, json!({"context": "The door is red.", "phases": [{"name": "fix", "goal": "It is repaired.", "tasks": [written("b")]}, {"name": "end", "goal": "It is written down.", "tasks": [written("c")]}]})).await;
    let (w, _) = f.ended().await;
    assert_eq!((w.state, w.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>()), (WorkflowState::Done, vec!["look", "fix", "end"]), "{w:#?}");
    assert!(f.team.briefs("a")[0].find("The door is red.").is_none() && f.team.briefs("c")[0].contains("The door is red."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_has_not_started_is_replaced_while_the_rest_runs() {
    let f = project(team(|n, a, _| (n == "a" && a == 1).then(|| finish("Wrote a.txt.").after("a"))), &[]).await;
    f.start(unseen(vec![phase("one", vec![task("a")]), phase("two", vec![task("old")])])).await.unwrap();
    f.until("a works", |w| state(w, "a") == &TaskState::Running).await;
    // Uncommitted edits of the orchestrator: whoever starts now would not see them.
    std::fs::write(f.boss.workdir.join("mine.txt"), "mine\n").unwrap();
    let new = json!({"phases": [{"name": "two", "goal": "The new way is finished.", "tasks": [written("new")]}]});
    let o = steer(&f, new.clone()).await;
    assert!(o.is_error && o.output.contains("mine.txt") && o.output.contains("call steer_workflow again"), "{}", o.output);
    std::fs::remove_file(f.boss.workdir.join("mine.txt")).unwrap();
    steered(&f, new).await;
    f.team.open("a");
    let (w, _) = f.ended().await;
    assert!(w.task("old").is_none() && done(&w, "new") && done(&w, "a"), "{w:#?}");
    assert_eq!((w.state, f.workers().await), (WorkflowState::Done, vec!["a".to_string(), "new".into()]));
    let o = steer(&f, json!({"context": "more"})).await;
    assert!(o.is_error, "it has ended: {}", o.output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_accept_and_skip() {
    let f = project(
        team(|n, a, _| match (n, a) {
            ("again", 0) => Some(finish("FAILED: I do not know the port.")),
            ("half" | "never", 1) => Some(finish("FAILED: the last part is missing.")),
            _ => None,
        }),
        &[],
    )
    .await;
    f.start(unseen(vec![phase("one", vec![task("again"), task("half"), task("never"), task("fine")]), phase("two", vec![needs("on-never", &["never"]), task("last")])])).await.unwrap();
    let w = f.until("three tasks wait for a decision", |w| ["again", "half", "never"].iter().all(|t| asks(w, t)) && done(w, "fine")).await;
    assert_eq!(state(&w, "on-never"), &TaskState::Waiting);
    // One decision that cannot be: nothing is changed.
    let o = steer(&f, json!({"decide": [{"task": "half", "do": "accept", "note": ""}, {"task": "fine", "do": "retry", "note": "Do it again with more care, please."}]})).await;
    assert!(o.is_error && o.output.contains("`fine` is done"), "{}", o.output);
    assert!(asks(&f.workflow().await, "half"));
    let first = f.agent_of("again").await;
    steered(&f, json!({"decide": [
        {"task": "again", "do": "retry", "note": "The port is 8181 in every environment.", "effort": "max"},
        {"task": "half", "do": "accept", "note": "the rest is not needed"}
    ]}))
    .await;
    // The owner decides the same way.
    let skip = TaskDecision { task: "never".into(), act: mlc_protocol::workflow::steer::Act::Skip, note: "not worth it".into(), effort: None };
    let Response::Workflow(w) = f.c.call(Request::SteerWorkflow { id: w.id.clone(), action: WorkflowAction::Decide { tasks: vec![skip] } }).await.unwrap() else { panic!() };
    assert!(w.task("never").unwrap().waived);
    let (w, report) = f.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{w:#?}");
    let (t, second) = (w.task("again").unwrap(), f.agent_of("again").await);
    assert!(t.is_done() && t.tried.len() == 1 && t.tried[0].agent == first.id && second.id != first.id, "{t:#?}");
    // (The scripted model has no levels: its agents carry none.)
    assert_eq!(t.effort.as_deref(), Some("max"));
    let brief = &f.team.briefs("again")[1];
    assert!(brief.contains("@boss adds, after another agent tried: The port is 8181 in every environment.") && brief.contains("I do not know the port"), "{brief}");
    assert_eq!(f.on("boss", "half.txt").await.as_deref(), Some("half was here\n"), "what was accepted is merged");
    assert!(f.on("boss", "never.txt").await.is_none());
    assert!(done(&w, "on-never") && done(&w, "last"), "{w:#?}");
    assert!(report.contains("skipped by the owner: not worth it"), "{report}");
}

/// The agent of a task is replaced while it works: it is turned off, and what it had written is on its branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_task_gets_another_agent() {
    let f = project(team(|n, a, _| (n == "a" && a == 1).then(|| say("never").after("never"))), &[]).await;
    f.start(unseen(vec![phase("one", vec![task("a")]), phase("two", vec![task("b")])])).await.unwrap();
    f.when("a wrote its file", |t| t.results("a").len() == 1).await;
    let first = f.agent_of("a").await;
    steered(&f, json!({"decide": [{"task": "a", "do": "retry", "note": "The file belongs into another folder."}]})).await;
    let (w, _) = f.ended().await;
    let t = w.task("a").unwrap();
    assert_eq!((w.state, t.tried.len(), w.spend.agents), (WorkflowState::Done, 1, 3), "{w:#?}");
    assert_ne!(t.agent, Some(first.id));
    assert_eq!(f.on(&first.spec.name, "a.txt").await.as_deref(), Some("a was here\n"), "what the first one had written is on its branch");
}

/// The merge of a task waits for the orchestrator, and the owner goes on without that task: the merge is given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skipping_a_task_gives_up_its_waiting_merge() {
    let f = project(
        Team::ruled_without_combining(|n, a, _| {
            Some(match (n, a) {
                ("left" | "right", 0) => put("shared.txt", n),
                ("right", 1) => finish("Wrote shared.txt.").after("right"),
                _ => does(n, a),
            })
        }),
        &[],
    )
    .await;
    f.start(unseen(vec![phase("one", vec![task("left"), task("right")]), phase("two", vec![needs("on-right", &["right"])])])).await.unwrap();
    f.until("left is merged", |w| done(w, "left")).await;
    f.team.open("right");
    let w = f.until("the merge of right waits", |w| w.waiting.as_ref().is_some_and(|x| x.merge.is_some())).await;
    let skip = TaskDecision { task: "right".into(), act: mlc_protocol::workflow::steer::Act::Skip, note: String::new(), effort: None };
    f.c.call(Request::SteerWorkflow { id: w.id, action: WorkflowAction::Decide { tasks: vec![skip] } }).await.unwrap();
    let (w, report) = f.ended().await;
    assert!(done(&w, "on-right") && w.task("right").unwrap().waived, "{w:#?}");
    assert_eq!((w.state, f.merges().await.len()), (WorkflowState::Done, 0), "{report}");
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("left\n"));
    assert!(report.contains(&f.branch("right").await), "its work is named: {report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_that_cannot_run_as_written_is_refused_with_what_to_do() {
    let f = project(team(|_, _, _| None), &[]).await;
    let check = |c: &str| unseen(vec![phase("one", vec![TaskSpec { check: Some(c.into()), ..task("api") }])]);
    let e = f.start(check("sudo make install")).await.unwrap_err();
    assert!(e.contains("the check of \"api\" (`sudo make install`)"), "{e}");
    f.set("agents.pragma.max_agents", json!(10)).await;
    let many = TaskSpec { each: (0..11).map(|i| format!("p{i}")).collect(), goal: "The {item} is finished.".into(), ..task("part") };
    let e = f.start(unseen(vec![phase("one", vec![many])])).await.unwrap_err();
    assert!(e.contains("starts 11 agents") && e.contains("agents.pragma.max_agents"), "{e}");
    f.set("agents.pragma.review_rounds", json!(0)).await;
    f.set("agents.pragma.budget_usd", json!(7)).await;
    let w = f.start(plan(vec![phase("one", vec![task("a")])])).await.unwrap();
    assert!(w.notes.iter().any(|n| n.starts_with("The owner turned off the reviews by fresh agents")), "{:?}", w.notes);
    assert_eq!(w.budget_micro_usd, Some(7_000_000));
    let (w, _) = f.ended().await;
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 1), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_of_the_first_engine_goes_on_after_the_update() {
    let f = project(team(|n, a, _| (n == "b" && a == 1).then(|| finish("Wrote b.txt.").after("b"))), &[]).await;
    f.start(unseen(vec![phase("one", vec![task("a"), task("b")]), phase("two", vec![task("c")])])).await.unwrap();
    f.until("a is done, b works", |w| done(w, "a") && w.task("b").is_some_and(|t| t.state == TaskState::Running)).await;
    f.when("b wrote its file", |t| t.results("b").len() == 1).await;
    let f = f
        .restart(|rec| {
            let r = rec.as_object_mut().unwrap();
            r.insert("v".into(), json!(1));
            r.insert("room_note".into(), json!("1 of 4 agents run at once: it is full."));
            for new in ["ledger", "base", "past", "from", "asked", "told_ms", "outage", "cut", "at_once"] {
                r.remove(new);
            }
            // Its tasks ended before their work was merged, and what was reported was only in the status.
            for x in r["runs"].as_object_mut().unwrap().values_mut() {
                x.as_object_mut().unwrap().retain(|k, _| ["agent", "name", "branch", "message", "delivered", "nudges", "retries", "merged", "merged_head", "unrecorded", "released", "waits_since"].contains(&k.as_str()));
            }
            r["runs"]["a"]["merged"] = json!(false);
            r["runs"]["a"].as_object_mut().unwrap().remove("merged_head");
            r["status"]["notes"] = json!(["1 of 4 agents run at once: it is full."]);
            r["status"].as_object_mut().unwrap().remove("spend");
        })
        .await;
    f.team.open("b");
    let (w, _) = f.ended().await;
    assert_eq!((w.state, w.progress(), &w.notes), (WorkflowState::Done, (3, 3), &vec![]), "{w:#?}");
    assert_eq!(f.workers().await, ["a", "b", "c"], "nobody is started twice");
    for n in ["a", "b", "c"] {
        assert_eq!(f.on("boss", &format!("{n}.txt")).await, Some(format!("{n} was here\n")));
    }
}

/// The events of 200 tasks, with long reports, stay small enough for every client, and there are few of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hundred_tasks() {
    let f = project(team(|n, a, _| (a == 1).then(|| finish(&format!("Wrote {n}.txt. {}", "It says what it says. ".repeat(80))))), &[]).await;
    let each: Vec<String> = (0..200).map(|i| format!("part {i:03}")).collect();
    let t = TaskSpec { each, goal: format!("The {{item}} is finished, {}.", "and that is seen ".repeat(12)), ..task("part") };
    let watcher = mlc_client::Client::connect_as(f.daemon.socket_path(), "watcher", Some(BuildInfo { wants: vec![mlc_protocol::build::caps::PRAGMA_V1.into()], ..mlc_protocol::build::current("test") })).await.unwrap();
    let mut events = watcher.events();
    watcher.call(Request::Subscribe { category: None }).await.unwrap();
    let seen = tokio::spawn(async move {
        let (mut n, mut most, mut last) = (0, 0, None);
        loop {
            match events.recv().await {
                Ok(Event::WorkflowChanged(w)) => {
                    n += 1;
                    most = most.max(serde_json::to_string(&w).unwrap().len());
                    if w.state.is_finished() {
                        return (n, most, w);
                    }
                    last = Some(w);
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => panic!("{last:#?}"),
            }
        }
    });
    let started = Instant::now();
    f.start(unseen(vec![phase("all", vec![t])])).await.unwrap();
    let (n, most, w) = tokio::time::timeout(Duration::from_secs(300), seen).await.expect("200 tasks end").unwrap();
    let took = started.elapsed();
    assert_eq!((w.state, w.progress(), w.spend.agents), (WorkflowState::Done, (200, 200), 200));
    assert!(most < 300_000, "an event of {most} bytes");
    assert!(n as u128 <= took.as_millis() / 250 + 4, "{n} events in {took:?}");
    println!("200 tasks: {took:?}, {n} events, the largest {most} bytes");
    assert_eq!(f.files("boss").await.iter().filter(|p| p.starts_with("part")).count(), 200);
}
