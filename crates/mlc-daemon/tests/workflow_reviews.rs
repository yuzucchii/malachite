//! Fresh agents that try to prove the work of a swarm wrong (docs/specs/pragma-engine.md §7, §14 E3): one task before it is
//! merged, the whole result at the end, repairs in between, and what `finish_task` refuses.

mod workflow_swarm;

use mlc_protocol::workflow::ReviewSpec;
use mlc_protocol::workflow::review::ReviewState;
use mlc_protocol::workflow::steer::{Act, TaskDecision, WorkflowAction};
use mlc_protocol::*;
use serde_json::json;
use workflow_swarm::*;

const SEEN: &str = "WORKFLOW_CHANGES.diff";

fn rounds(n: u8) -> ReviewSpec { ReviewSpec { rounds: n, ..Default::default() } }

/// One phase whose tasks are looked at before they are merged; nobody looks at the whole.
fn looked_at(tasks: Vec<TaskSpec>) -> WorkflowSpec {
    let p = PhaseSpec { review: Some(rounds(3)), ..phase("p1", tasks) };
    WorkflowSpec { review: Some(rounds(0)), ..plan(vec![p]) }
}

/// The whole result is looked at from one angle ("break-it-in-every-way").
fn whole(tasks: Vec<TaskSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(ReviewSpec { angles: vec!["break it in every way".into()], ..rounds(3) }), ..plan(vec![phase("p1", tasks)]) } }

fn answers(list: &[(&str, &str)]) -> Step { report(json!({"summary": "Fixed what was found.", "answers": list.iter().map(|(i, s)| answer(i, s)).collect::<Vec<_>>()})) }

/// Who looks again: rules on these, and found nothing new.
fn rules(list: &[(&str, &str)]) -> Step { report(json!({"summary": "Looked again.", "findings": [], "answers": list.iter().map(|(i, s)| answer(i, s)).collect::<Vec<_>>()})) }

fn look() -> Step { bash(&format!("cat *.txt {SEEN}")) }

fn wrong() -> Step { found(vec![finding("api.txt says wrong", "api.txt:1", "blocker")]) }

/// A blocker goes back to the same agent, a fresh one rules on the repair, and the work is merged once. Who looks has the
/// work and the diff in its copy, and nothing it does there reaches the project.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_checker_proves_goes_back_to_the_same_agent_and_a_fresh_one_rules() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "right\n"), answers(&[("F1", "fixed")])]),
            ("check-api", vec![look(), bash("echo junk > junk.txt; echo spoiled > api.txt"), wrong()]),
            ("check-api-2", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(looked_at(vec![task("api")])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    let first = fx.team.results("check-api").join("\n");
    assert!(first.contains("+wrong") && first.contains("1 file changed, +1 -0"), "{first}");
    let second = fx.team.results("check-api-2").join("\n");
    assert!(second.contains("+right") && !second.contains("spoiled"), "{second}");
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"));
    let files = fx.files("boss").await;
    assert!(!files.iter().any(|f| f == "junk.txt" || f == SEEN), "{files:?}");
    assert_eq!(fx.team.briefs("api").len(), 1, "the same agent repaired it");
    assert_eq!(fx.told_to("api").await.iter().filter(|t| t.contains("tried to prove your work")).count(), 1);
    assert!(fx.merged("api").await <= 1);
    let api = w.task("api").unwrap();
    assert_eq!(api.review.as_ref().map(|r| (r.look, r.state)), Some((2, ReviewState::Passed)), "{api:#?}");
    assert_eq!(w.spend.agents, 3);
    fx.daemon.shutdown().await;
}

/// What stands after the last look is asked about, never merged by itself; what the owner accepts is merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_three_looks_what_stands_is_a_question() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "wrong 2\n"), answers(&[("F1", "fixed")]), put("api.txt", "wrong 3\n"), answers(&[("F1", "fixed")])]),
            ("check-api", vec![look(), wrong()]),
            ("check-api-2", vec![look(), rules(&[("F1", "open")])]),
            ("check-api-3", vec![look(), rules(&[("F1", "open")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(looked_at(vec![task("api")])).await.unwrap();
    let w = fx.until("it is asked", |w| w.task("api").unwrap().ask.is_some()).await;
    assert!(w.task("api").unwrap().ask.as_ref().unwrap().why.contains("api.txt says wrong"), "{w:#?}");
    assert_eq!(fx.on("boss", "api.txt").await, None, "nothing is merged before the answer");
    let took = WorkflowAction::Decide { tasks: vec![TaskDecision { task: "api".into(), act: Act::Accept, note: "good enough".into(), effort: None }] };
    fx.c.call(Request::SteerWorkflow { id: w.id.clone(), action: took }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("wrong 3\n"));
    assert_eq!(w.spend.agents, 4, "three looks, not four: {report}");
    assert!(report.contains("api.txt says wrong"), "what stands is in the report: {report}");
    fx.daemon.shutdown().await;
}

/// An agent that looks and never reports is replaced once; then the work is merged and marked as not looked at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_nobody_can_look_the_work_is_merged_and_says_so() {
    let silent = || vec![say("I am done.")];
    let team = Team::new(vec![("api", vec![write("api.txt", "fine\n"), finish("Wrote api.txt.")]), ("check-api", silent()), ("check-api#2", silent())], vec![]);
    let fx = project(team, &[]).await;
    fx.start(looked_at(vec![task("api")])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("fine\n"));
    assert_eq!(w.task("api").unwrap().review.as_ref().map(|r| r.state), Some(ReviewState::Unchecked), "{report}");
    assert_eq!(w.spend.agents, 3, "it was replaced once: {report}");
    assert!(w.tasks().all(|t| t.ask.is_none()), "nobody is asked about an agent that only looks");
    fx.daemon.shutdown().await;
}

/// The whole result: what the review proves is repaired by agents that share no file, a fresh review rules, and that is all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_whole_result_is_reviewed_repaired_and_reviewed_again() {
    let team = Team::new(
        vec![
            ("all", vec![calls(vec![("write_file", json!({"path": "a.txt", "content": "bad\n"})), ("write_file", json!({"path": "b.txt", "content": "bad\n"})), ("write_file", json!({"path": "c.txt", "content": "bad\n"}))]), finish("Wrote a, b and c.")]),
            ("break-it-in-every-way", vec![look(), found(vec![finding("a is bad", "a.txt:1", "blocker"), finding("a and b disagree", "a.txt:1, b.txt:1", "blocker"), finding("c is bad", "c.txt:1", "blocker")])]),
            ("as-asked", vec![look(), rules(&[("R1", "fixed")])]),
            ("fix-a", vec![bash("echo good > a.txt; echo good > b.txt"), answers(&[("F1", "fixed"), ("F2", "fixed")])]),
            ("fix-c", vec![put("c.txt", "good\n"), answers(&[("F3", "fixed")])]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F1", "fixed"), ("F2", "fixed"), ("F3", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(WorkflowSpec { requirements: vec!["There are three files.".into()], ..whole(vec![task("all")]) }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    let names: Vec<&str> = w.phases.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["p1", "review", "repair", "review-2"], "{report}");
    for f in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(fx.on("boss", f).await.as_deref(), Some("good\n"), "{f}");
    }
    assert!(fx.team.results("break-it-in-every-way").join("\n").contains("3 files changed, +3 -0"), "the diff is that of the whole workflow");
    assert!(fx.team.results("break-it-in-every-way-2").join("\n").contains("+good"));
    // Who repairs shares no file with another who repairs.
    let (a, c) = (fx.team.briefs("fix-a").join("\n"), fx.team.briefs("fix-c").join("\n"));
    assert!(a.contains("F1") && a.contains("F2") && !a.contains("F3") && c.contains("F3") && !c.contains("F2"), "{a}\n\n{c}");
    assert_eq!(w.spend.agents, 6, "{report}");
    assert!(!report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// Nothing was found: that was the review.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_first_look_at_the_whole_ends_it() {
    let team = Team::new(vec![("api", vec![write("api.txt", "fine\n"), finish("Wrote api.txt.")]), ("break-it-in-every-way", vec![look(), found(vec![])])], vec![]);
    let fx = project(team, &[]).await;
    fx.start(whole(vec![task("api")])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.phases.len(), w.spend.agents), (WorkflowState::Done, 2, 2), "{report}");
    fx.daemon.shutdown().await;
}

/// No agent is left for the review: the report says that nobody looked, never that it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_agents_left_it_says_not_looked_at() {
    const NAMES: [&str; 10] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9"];
    let team = Team::new(NAMES.map(|n| (n, vec![bash(&format!("echo {n} > {n}.txt")), finish("Wrote it.")])).to_vec(), vec![]);
    let fx = project(team, &[]).await;
    fx.set(tuning::settings::PRAGMA_MAX_AGENTS, json!(10)).await;
    fx.start(whole(NAMES.map(task).to_vec())).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.phases.len(), w.spend.agents), (1, 10), "{report}");
    assert!(report.contains("was not looked at by fresh agents"), "{report}");
    fx.daemon.shutdown().await;
}

/// `finish_task` refuses a report that does not say what it has to, in the same turn, and names what is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incomplete_report_is_refused_in_the_same_turn() {
    let short = report(json!({"summary": "Bad.", "findings": [{"title": "it is wrong", "where": "api.txt:1", "evidence": "I think so", "severity": "blocker"}]}));
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "right\n"), finish("Fixed it."), answers(&[("F9", "fixed")]), answers(&[("F1", "fixed")])]),
            ("check-api", vec![wrong(), look(), finish("Looked."), short, wrong()]),
            ("check-api-2", vec![look(), found(vec![]), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(looked_at(vec![task("api")])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    let said = |who: &str, words: &str| assert!(fx.team.results(who).iter().any(|r| r.contains(words)), "{who} was not told {words:?}: {:#?}", fx.team.results(who));
    said("check-api", "You have not opened a file or run a command");
    said("check-api", "`findings` is missing");
    said("check-api", "show how you know");
    said("api", "did not answer F1");
    said("api", "which is not one of yours (F1)");
    said("check-api-2", "did not answer F1");
    assert_eq!((fx.team.turns("check-api"), fx.team.turns("check-api-2"), fx.team.turns("api")), (1, 1, 2));
    fx.daemon.shutdown().await;
}

/// mlcd restarts while one looks, while its agent repairs, while the next one rules and while the whole is looked at:
/// everybody goes on, and nobody is started, told or merged twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_at_each_step_starts_nothing_twice() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "right\n").after("repair"), answers(&[("F1", "fixed")])]),
            ("check-api", vec![look(), wrong().after("look")]),
            ("check-api-2", vec![look(), rules(&[("F1", "fixed")]).after("rule")]),
            ("break-it-in-every-way", vec![look(), found(vec![]).after("whole")]),
        ],
        vec![],
    );
    let mut fx = project(team, &[]).await;
    let spec = looked_at(vec![task("api")]);
    fx.start(WorkflowSpec { review: whole(Vec::new()).review, ..spec }).await.unwrap();
    for (gate, who, turns) in [("look", "check-api", 1), ("repair", "api", 2), ("rule", "check-api-2", 1), ("whole", "break-it-in-every-way", 1)] {
        fx.when(who, |t| t.turns(who) >= turns && (gate == "repair" || !t.results(who).is_empty())).await;
        fx = fx.restart(|_| {}).await;
        fx.team.open(gate);
    }
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!((fx.workers().await.len(), w.spend.agents), (4, 4), "{report}");
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"));
    assert!(fx.merged("api").await <= 1);
    assert_eq!(fx.told_to("api").await.iter().filter(|t| t.contains("tried to prove your work")).count(), 1);
    fx.daemon.shutdown().await;
}

/// mlcd restarts while an agent repairs what the review of the whole result found, with half of it done: the same agent goes
/// on from there, nobody repairs it a second time, and the next look rules on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_while_one_repairs_the_whole_result() {
    let team = Team::new(
        vec![
            ("all", vec![bash("echo bad > a.txt; echo bad > b.txt"), finish("Wrote a and b.")]),
            ("break-it-in-every-way", vec![look(), found(vec![finding("a is bad", "a.txt:1", "blocker"), finding("a and b disagree", "a.txt:1, b.txt:1", "blocker")])]),
            ("fix-a", vec![put("a.txt", "good\n"), put("b.txt", "good\n").after("repair"), answers(&[("F1", "fixed"), ("F2", "fixed")])]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F1", "fixed"), ("F2", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(whole(vec![task("all")])).await.unwrap();
    fx.when("it repairs", |t| !t.results("fix-a").is_empty()).await;
    let fx = fx.restart(|_| {}).await;
    fx.team.open("repair");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(w.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["p1", "review", "repair", "review-2"], "{report}");
    assert_eq!((fx.workers().await.len(), w.spend.agents), (4, 4), "{report}");
    assert_eq!((fx.on("boss", "a.txt").await.as_deref(), fx.on("boss", "b.txt").await.as_deref()), (Some("good\n"), Some("good\n")));
    assert_eq!(fx.team.briefs("fix-a").len(), 1, "it was given its work once");
    fx.daemon.shutdown().await;
}
