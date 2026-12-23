//! Limits of a workflow that take many minutes in life, with shorter times here (`SwarmTimes`; docs/specs/pragma-engine.md
//! §4, §6): a long `delegate`, many turns without a report, an orchestrator that does not end its turn. And a second
//! workflow beside one whose merge waits.

mod workflow_swarm;

use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::*;
use serde_json::json;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use workflow_swarm::*;

const SILENT: Duration = Duration::from_secs(4);
const SILENT_DELEGATE: Duration = Duration::from_secs(11);
const OWNER_TURN: Duration = Duration::from_secs(3);

/// `gemini` for `delegate`: answers after 7 seconds, or never.
const CLI: &str = "#!/bin/sh\ncase \"$*\" in\n  *FOREVER*) exec sleep 300 ;;\nesac\nsleep 7\necho 'ANSWER from gemini'\n";

async fn start(team: std::sync::Arc<Team>, spec: WorkflowSpec) -> Fx {
    static BIN: OnceLock<std::path::PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::Builder::new().prefix("mlcwlbin").tempdir().unwrap().keep();
        std::fs::write(bin.join("gemini"), CLI).unwrap();
        std::fs::set_permissions(bin.join("gemini"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // SAFETY: once, before the first daemon of this binary starts.
        unsafe { std::env::set_var("MLC_DELEGATE_PATH", &bin) };
        bin
    });
    TWEAK.get_or_init(|| |cfg| (cfg.swarm.silent, cfg.swarm.silent_delegate, cfg.swarm.owner_turn) = (SILENT, SILENT_DELEGATE, OWNER_TURN));
    let f = project(team, &[]).await;
    // The agents get `delegate` too (the preset of a weak model leaves it out).
    f.set(tuning::settings::GUARDRAILS_DEFAULT, json!("basic")).await;
    f.start(spec).await.unwrap();
    f
}

/// Without a review of the whole result.
fn job(name: &str, phases: Vec<PhaseSpec>) -> WorkflowSpec { WorkflowSpec { name: name.into(), review: Some(ReviewSpec { rounds: 0, ..Default::default() }), ..plan(phases) } }

fn delegates(what: &str) -> Step { call("delegate", json!({"task": what, "cli": "gemini"})) }

/// What the system said to the first agent of a task.
async fn told_first(f: &Fx, task: &str) -> Vec<String> {
    let a = f.agents().await.into_iter().filter(|a| a.meta.workflow.as_ref().is_some_and(|w| w.task == task)).min_by_key(|a| a.created_ms).expect("its first agent");
    let Response::Messages(m) = f.c.call(Request::History { room: a.room, before: None, limit: 200 }).await.unwrap() else { panic!() };
    m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect()
}

/// Whoever waits for `delegate` is not silent as early as others are; one whose helper never answers is cut in the end, told
/// to go on, and does its task without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_delegate_is_waited_for_and_an_endless_one_is_cut() {
    let rest = |n: &str| vec![write(&format!("{n}.txt"), "it works\n"), finish("Wrote it.")];
    let steps = |what: &str, n: &str| [vec![delegates(what)], rest(n)].concat();
    let team = Team::new(vec![("patient", steps("Look at the README.", "patient")), ("stuck", steps("FOREVER", "stuck"))], vec![]);
    let began = Instant::now();
    let f = start(team, job("job", vec![phase("p1", vec![task("patient"), task("stuck")])])).await;
    f.until("the long one is answered", |w| w.task("patient").unwrap().is_done()).await;
    assert!(f.team.results("patient")[0].contains("ANSWER from gemini"), "{:?}", f.team.results("patient"));
    let back = |told: &[String]| told.iter().filter(|t| t.starts_with("You are back after an interruption")).count();
    if began.elapsed() < SILENT_DELEGATE {
        assert_eq!(back(&told_first(&f, "stuck").await), 0, "cut before its time");
    }
    let (w, _) = f.ended().await;
    assert!(began.elapsed() >= SILENT_DELEGATE, "{:?}", began.elapsed());
    assert_eq!((w.state, w.tasks().map(|t| t.tried.len()).sum::<usize>()), (WorkflowState::Done, 0), "{w:#?}");
    assert_eq!((back(&told_first(&f, "patient").await), back(&told_first(&f, "stuck").await)), (0, 1));
    f.daemon.shutdown().await;
}

/// An agent that gets further each turn and never reports is told to go on 40 times; then another one has the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_forty_turns_without_a_report_another_agent_has_the_task() {
    const GO_ON: &str = "Your turn ended, your task has not";
    let team = Team::ruled(|n, a, _| {
        Some(match (n, a) {
            ("long", 4) => write("part4.txt", "done\n").after("later"),
            ("long", a) if a % 2 == 0 => write(&format!("part{a}.txt"), "done\n"),
            ("long", _) => say("The next part comes in my next turn."),
            ("long#2", 0) => write("rest.txt", "done\n"),
            ("long#2", 1) => finish("Finished it."),
            _ => say("ok"),
        })
    });
    let f = start(team, job("job", vec![phase("p1", vec![task("long")])])).await;
    f.when("its third turn", |t| t.turns("long") == 3).await;
    let count = |told: Vec<String>| told.iter().filter(|t| t.starts_with(GO_ON)).count();
    let before = count(told_first(&f, "long").await);
    assert_eq!(before, 2);
    // As if 36 more turns had gone by.
    let f = f
        .restart(|rec| {
            let goes = &mut rec["runs"]["long"]["helped"]["goes"];
            assert_eq!(*goes, json!(2));
            *goes = json!(38);
        })
        .await;
    f.team.open("later");
    let (w, _) = f.ended().await;
    let t = w.task("long").unwrap();
    assert_eq!((w.state, t.tried.len(), t.tried[0].fault), (WorkflowState::Done, 1, TaskFault::NoReport), "{w:#?}");
    assert!(t.tried[0].why.starts_with("no report in 40 turns; its last words: The next part"), "{}", t.tried[0].why);
    assert_eq!(count(told_first(&f, "long").await), before + 2, "40 in all");
    // The second one has what the first one did.
    assert!(f.files("boss").await.contains(&"part4.txt".to_string()));
    f.daemon.shutdown().await;
}

/// The next phase waits for the end of the orchestrator's turn, but not for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phase_does_not_wait_for_ever_for_the_end_of_a_turn() {
    let does = |n: &str| vec![write(&format!("{n}.txt"), "it works\n"), finish("Wrote it.")];
    let mut one = does("one");
    one[1] = one[1].clone().after("one");
    let team = Team::new(vec![("one", one), ("two", does("two"))], vec![("I think aloud", vec![say("Noted.").after("noted")])]);
    let f = start(team, job("job", vec![phase("p1", vec![task("one")]), phase("p2", vec![task("two")])])).await;
    f.c.call(Request::PostMessage { room: f.boss.room, text: "I think aloud about the plan.".into(), attachments: vec![] }).await.unwrap();
    f.when("the orchestrator is in a turn", |t| t.turns("boss") == 1).await;
    f.team.open("one");
    f.until("the next phase waits", |w| w.waiting.as_ref().is_some_and(|x| x.text == "Phase \"p2\" starts when @boss has ended its turn.")).await;
    let held = Instant::now();
    f.until("the next phase is done", |w| w.task("two").unwrap().is_done()).await;
    assert!(held.elapsed() > OWNER_TURN / 2, "it did not wait: {:?}", held.elapsed());
    assert_eq!(f.agents().await.iter().find(|a| a.id == f.boss.id).unwrap().state.lifecycle(), lifecycle::Lifecycle::Busy, "its turn goes on");
    f.team.open("noted");
    assert_eq!(f.ended().await.0.state, WorkflowState::Done);
    f.daemon.shutdown().await;
}

/// The merge of one workflow waits for its orchestrator. Another orchestrator's workflow starts beside it, brings its work
/// into its own branch and ends, and the first one ends when its merge is decided. Each report goes to its own room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_workflow_runs_beside_one_whose_merge_waits() {
    let team = Team::ruled_without_combining(|n, a, _| {
        Some(match (n, a) {
            ("right", 1) => finish("Wrote right.").after("right"),
            (n, 0) => put("shared.txt", n),
            (_, 1) => finish("Wrote it."),
            _ => say("ok"),
        })
    });
    let f = start(team, job("first", vec![phase("p1", vec![task("left"), task("right")])])).await;
    let spec = AgentSpec { name: "second-boss".into(), ..f.boss.spec.clone() };
    let Response::Agent(other) = f.c.call(Request::SpawnAgent { category: f.cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    let until = async |what: &str, name: &str, done: &dyn Fn(&WorkflowStatus) -> bool| {
        let since = Instant::now();
        loop {
            let Response::Workflows(l) = f.c.call(Request::ListWorkflows { category: None }).await.unwrap() else { panic!() };
            let w = l.iter().find(|w| w.name == name).unwrap();
            if done(w) {
                return w.clone();
            }
            assert!(since.elapsed() < WAIT, "never happened: {what}\n{}\n{:#?}", l.iter().map(short).collect::<String>(), f.told().await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    until("left is merged", "first", &|w| w.task("left").unwrap().is_done()).await;
    f.team.open("right");
    let waits = |w: &WorkflowStatus| w.waiting.as_ref().is_some_and(|x| x.merge.is_some());
    until("the merge of right waits", "first", &waits).await;

    let second = job("second", vec![phase("p1", vec![task("one")]), phase("p2", vec![task("two")])]);
    f.c.call(Request::StartWorkflow { category: f.cat, spec: second, owner: Some(other.id) }).await.unwrap();
    let second = until("the second one ends", "second", &|w| w.state.is_finished()).await;
    assert_eq!((second.state, second.notes.len()), (WorkflowState::Done, 0), "{second:#?}");
    assert_eq!((f.on("second-boss", "shared.txt").await.as_deref(), f.on("boss", "shared.txt").await.as_deref()), (Some("two\n"), Some("left\n")));
    assert!(waits(&until("the first one is there", "first", &|_| true).await), "it still waits");

    let merge = f.merges().await;
    assert_eq!(merge.len(), 1, "{merge:#?}");
    for (tool, input) in [
        ("resolve_conflict", json!({"merge": merge[0].id, "path": "shared.txt", "pick": "incoming", "why": "right is the newest"})),
        ("finish_merge", json!({"merge": merge[0].id})),
    ] {
        let o = f.tool(tool, input).await;
        assert!(!o.is_error, "{o:?}");
    }
    let first = until("the first one ends", "first", &|w| w.state.is_finished()).await;
    assert_eq!(first.state, WorkflowState::Done, "{first:#?}");
    assert_eq!((f.on("second-boss", "shared.txt").await.as_deref(), f.on("boss", "shared.txt").await.as_deref()), (Some("two\n"), Some("right\n")));
    for (room, own) in [(f.boss.room, "first"), (other.room, "second")] {
        let since = Instant::now();
        let reports = loop {
            let Response::Messages(m) = f.c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() else { panic!() };
            let r: Vec<String> = m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with(REPORT)).collect();
            if !r.is_empty() {
                break r;
            }
            assert!(since.elapsed() < WAIT, "no report of {own}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(reports.len() == 1 && reports[0].starts_with(&format!("{REPORT}{own}\"")), "{reports:#?}");
    }
    f.daemon.shutdown().await;
}
