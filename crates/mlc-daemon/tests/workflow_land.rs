//! How the work of a swarm meets on the orchestrator's branch (docs/specs/pragma-engine.md §5, §14 E3): who comes second
//! combines on its own branch, its check runs again on both together, and only what it cannot settle in two rounds waits
//! for the orchestrator, while everything else goes on.

mod workflow_swarm;

use mlc_protocol::*;
use serde_json::json;
use std::time::Duration;
use workflow_swarm::*;

const CONFLICT: &str = "others were merged first";

async fn started(team: std::sync::Arc<Team>, files: &[(&str, &[u8])], spec: WorkflowSpec) -> Fx {
    let fx = project(team, files).await;
    // These tests are about merging: nobody looks at the result at the end.
    fx.set(tuning::settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    fx.start(spec).await.unwrap();
    fx
}

fn conflicts(told: &[String]) -> usize { told.iter().filter(|t| t.contains(CONFLICT)).count() }

fn checked(name: &str, check: &str) -> TaskSpec { TaskSpec { check: Some(check.into()), ..task(name) } }

/// `right` changed the line `left` changed, and was merged second.
fn left_then_right(last: Vec<Step>) -> Vec<(&'static str, Vec<Step>)> {
    let mut right = vec![put("shared.txt", "right\n"), write("right.txt", "only right\n"), finish("Wrote right into shared.txt.").after("right")];
    right.extend(last);
    vec![("left", vec![put("shared.txt", "left\n"), finish("Wrote left into shared.txt.")]), ("right", right)]
}

fn combines() -> Vec<Step> { vec![call("merge_conflicts", json!({})), put("shared.txt", "left and right\n"), pick("shared.txt", "combined"), land(), finish("Both lines are in shared.txt.")] }

/// Two agents change one line. The second combines both on its own branch; the orchestrator is told nothing but the report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_comes_second_combines_and_the_orchestrator_hears_only_the_report() {
    let team = Team::new(left_then_right(combines()), vec![]);
    let spec = plan(vec![phase("p1", vec![task("left"), checked("right", "grep -q right shared.txt")]), phase("p2", vec![task("check")])]);
    let fx = started(team, &[], spec).await;
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(fx.on("boss", "shared.txt").await.as_deref(), Some("left and right\n"));
    assert_eq!(fx.on("boss", "right.txt").await.as_deref(), Some("only right\n"));
    let told = fx.told().await;
    assert!(!told.iter().any(|t| t.contains(NOTICE) || t.contains(REMINDER)), "{told:#?}");
    assert_eq!(fx.team.turns("boss"), 1, "only the report woke it: {told:#?}");
    let right = fx.told_to("right").await;
    assert_eq!(conflicts(&right), 1, "{right:#?}");
    assert!(right.iter().any(|t| t.contains("`shared.txt` (@")), "it is told whose change it met: {right:#?}");
    assert!(fx.merges().await.is_empty());
    assert!(matches!(state(&w, "right"), TaskState::Done { summary } if summary.contains("Both lines")), "{w:#?}");
    assert!(fx.merged("left").await <= 1 && fx.merged("right").await <= 1, "merged once each");
    fx.daemon.shutdown().await;
}

/// mlcd restarts while the second one combines: the same merge goes on, and nobody is told twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_while_one_combines_asks_nobody_twice() {
    let mut last = combines();
    last[0] = last[0].clone().after("combine");
    let team = Team::new(left_then_right(last), vec![]);
    let fx = started(team, &[], plan(vec![phase("p1", vec![task("left"), task("right")])])).await;
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    fx.until("right combines", |w| w.task("right").unwrap().note.as_deref().is_some_and(|n| n.contains("combines"))).await;
    let before = fx.merges().await;
    let fx = fx.restart(|_| {}).await;
    fx.team.open("combine");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(before.len(), 1);
    assert_eq!(fx.on("boss", "shared.txt").await.as_deref(), Some("left and right\n"));
    let right = fx.told_to("right").await;
    assert_eq!(conflicts(&right), 1, "{right:#?}");
    assert_eq!(fx.workers().await.len(), 2, "nobody was started again");
    fx.daemon.shutdown().await;
}

/// `late` meets others three times. Twice it combines; then the orchestrator is asked, and what does not need `late` goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_two_rounds_the_orchestrator_decides_and_the_others_go_on() {
    let round = |file: &str| vec![put(file, "both\n"), pick(file, "combined"), land()];
    let mut late = vec![bash("for f in f1 f2 f3; do echo late > $f.txt; done"), finish("Wrote the three files.").after("late1")];
    late.extend(round("f1.txt"));
    late.push(finish("Combined f1.").after("late2"));
    late.extend(round("f2.txt"));
    late.push(finish("Combined f2.").after("late3"));
    let one = |file: &str, gate: &'static str| vec![put(file, "other\n"), finish("Wrote it.").after(gate)];
    let team = Team::new(
        vec![("late", late), ("a", one("f1.txt", "a")), ("b", one("f2.txt", "b")), ("c", one("f3.txt", "c")), ("free", vec![write("free.txt", "free\n"), finish("Wrote free.txt.").after("free")])],
        vec![(NOTICE, vec![say("Later.")]), (REMINDER, vec![say("Later.")])],
    );
    let files: Vec<(&str, &[u8])> = vec![("f1.txt", b"base\n"), ("f2.txt", b"base\n"), ("f3.txt", b"base\n")];
    let fx = started(team, &files, plan(vec![phase("p1", ["late", "a", "b", "c", "free"].map(task).to_vec())])).await;
    let done = |t: &'static str| move |w: &WorkflowStatus| w.task(t).unwrap().is_done();
    for (other, mine, n) in [("a", "late1", 1), ("b", "late2", 2)] {
        fx.team.open(other);
        fx.until("the other is merged", done(other)).await;
        fx.team.open(mine);
        fx.when("late is told to combine", |t| t.turns("late") > n).await;
        assert!(!fx.told().await.iter().any(|t| t.contains(NOTICE)), "round {n} is late's own");
    }
    fx.team.open("c");
    fx.until("c is merged", done("c")).await;
    fx.team.open("late3");
    fx.until("late waits for the orchestrator", |w| w.task("late").unwrap().note.as_deref() == Some("its merge waits for a decision")).await;
    let merge = fx.merges().await[0].id.clone();
    fx.team.open("free");
    let w = fx.until("free is merged while late waits", done("free")).await;
    assert!(!w.task("late").unwrap().is_done());
    assert_eq!(fx.on("boss", "free.txt").await.as_deref(), Some("free\n"));
    assert_eq!(conflicts(&fx.told_to("late").await), 2);
    let o = fx.tool("resolve_conflict", json!({"merge": merge, "path": "f3.txt", "pick": "incoming", "why": "late has the newest"})).await;
    assert!(!o.is_error, "{o:?}");
    let o = fx.tool("finish_merge", json!({"merge": merge})).await;
    assert!(!o.is_error, "{o:?}");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!((fx.on("boss", "f1.txt").await.as_deref(), fx.on("boss", "f3.txt").await.as_deref()), (Some("both\n"), Some("late\n")));
    fx.daemon.shutdown().await;
}

/// Two changes that fit line by line and are wrong together: the check says so on the second one's branch, before anything
/// is on the orchestrator's, and its agent repairs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_is_clean_by_lines_but_red_goes_back_to_its_agent() {
    let lib = b"top\n1\n2\n3\n4\n5\n6\n7\n8\nend\n";
    let team = Team::new(
        vec![
            ("one", vec![edit("s/^top$/NEW/"), finish("Renamed top.")]),
            ("two", vec![edit("s/^end$/uses top/"), finish("Uses top.").after("two"), edit("s/^uses top$/uses NEW/"), finish("Uses NEW.")]),
        ],
        vec![],
    );
    let check = "if grep -q '^NEW$' lib.txt; then grep -q 'uses NEW' lib.txt; else grep -q 'uses top' lib.txt; fi";
    let fx = started(team, &[("lib.txt", lib)], plan(vec![phase("p1", vec![task("one"), checked("two", check)])])).await;
    fx.until("one is merged", |w| w.task("one").unwrap().is_done()).await;
    fx.team.open("two");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    let two = fx.told_to("two").await;
    assert!(two.iter().any(|t| t.contains("fails in your working copy")), "{two:#?}");
    assert_eq!(conflicts(&two), 0, "there was no conflict to decide: {two:#?}");
    let lib = fx.on("boss", "lib.txt").await.unwrap();
    assert!(lib.starts_with("NEW\n") && lib.ends_with("uses NEW\n"), "{lib}");
    assert!(fx.merged("two").await <= 1);
    fx.daemon.shutdown().await;
}

/// The `sed` of macOS wants a word after `-i`, the one of Linux none.
fn edit(how: &str) -> Step { bash(&format!("sed -i{} '{how}' lib.txt", if cfg!(target_os = "macos") { " ''" } else { "" })) }

/// mlcd dies just after the newest state came into the branch of `two`, and before that was written down: both together are
/// checked all the same before they are merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_after_two_changes_came_together_does_not_spare_the_check() {
    let lib = b"top\n1\n2\n3\n4\n5\n6\n7\n8\nend\n";
    let team = Team::new(vec![("one", vec![edit("s/^top$/NEW/"), finish("Renamed top.")]), ("two", vec![edit("s/^end$/END/"), finish("Renamed end.").after("two")])], vec![]);
    let counted = tempfile::tempdir().unwrap();
    let runs = counted.path().canonicalize().unwrap().join("runs");
    std::fs::write(&runs, "").unwrap();
    let count = || std::fs::read_to_string(&runs).unwrap().lines().filter(|l| *l == "both").count();
    let check = format!("if grep -q NEW lib.txt; then echo both >> {}; sleep 2; fi; grep -q END lib.txt", runs.display());
    let fx = started(team, &[("lib.txt", lib)], plan(vec![phase("p1", vec![task("one"), checked("two", &check)])])).await;
    fx.grant(counted.path()).await;
    fx.until("one is merged", |w| w.task("one").unwrap().is_done()).await;
    fx.team.open("two");
    fx.when("both are checked", |_| count() == 1).await;
    // The record as it was before the end of the merge was written into it.
    let fx = fx
        .restart(|rec| {
            rec["runs"]["two"]["bringing"] = json!(true);
            let row = rec["status"]["phases"][0]["tasks"].as_array_mut().unwrap().iter_mut().find(|t| t["name"] == "two").unwrap();
            (row["step"], row["note"]) = (json!("merge"), json!(null));
        })
        .await;
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, count()), (WorkflowState::Done, 2), "{report}");
    let lib = fx.on("boss", "lib.txt").await.unwrap();
    assert!(lib.starts_with("NEW\n") && lib.ends_with("END\n"), "{lib}");
    fx.daemon.shutdown().await;
}

/// An agent that was to change nothing changed something: nothing of it is merged, and the report says where it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_that_only_reports_is_done_and_its_files_are_named() {
    let team = Team::new(vec![("look", vec![write("notes.txt", "seen\n"), finish("Looked at everything.")])], vec![]);
    let fx = started(team, &[], plan(vec![phase("p1", vec![TaskSpec { writes: Some(Vec::new()), ..task("look") }])])).await;
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(fx.on("boss", "notes.txt").await, None);
    assert!(w.notes.iter().any(|n| n.contains("asked for a report only") && n.contains("changed 1 file")), "{:#?}", w.notes);
    fx.daemon.shutdown().await;
}

/// The agent says that both changes cannot be right: it is not asked to combine a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_that_cannot_combine_asks_and_leaves_no_merge_open() {
    let team = Team::new(left_then_right(vec![finish("FAILED: left deleted what right needs.")]), vec![]);
    let fx = started(team, &[], plan(vec![phase("p1", vec![task("left"), task("right")])])).await;
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    let w = fx.until("it is asked about", |w| w.task("right").unwrap().ask.is_some()).await;
    assert!(w.task("right").unwrap().ask.as_ref().unwrap().why.contains("left deleted"), "{w:#?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fx.merges().await.is_empty(), "the merge into its branch is closed");
    assert_eq!(fx.on("boss", "shared.txt").await.as_deref(), Some("left\n"));
    assert_eq!(conflicts(&fx.told_to("right").await), 1);
    fx.daemon.shutdown().await;
}

/// The orchestrator's provider does not answer while a merge waits for it. That is not a reminder it ignored: it is told once
/// more when its provider is back, decides, and the owner is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_of_the_orchestrator_does_not_hand_its_merge_to_the_owner() {
    let decides = || vec![pick("shared.txt", "incoming").down_until("back"), land()];
    let team = Team::new_without_combining(left_then_right(vec![]), vec![(REMINDER, decides()), (NOTICE, decides())]);
    let fx = started(team, &[], plan(vec![phase("p1", vec![task("left"), task("right")])])).await;
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    // More tries than there are reminders.
    fx.when("its provider is asked again and again", |t| t.turns("boss") >= 5).await;
    let w = fx.until("it is said why nothing moves", |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Provider)).await;
    assert_eq!(w.waiting.unwrap().text, "@boss has to answer, and its provider does not: it is tried again by itself.");
    fx.team.open("back");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(fx.on("boss", "shared.txt").await.as_deref(), Some("right\n"));
    let told = fx.told().await;
    assert_eq!((told.iter().filter(|t| t.contains(NOTICE)).count(), told.iter().filter(|t| t.contains(REMINDER)).count()), (1, 1), "{told:#?}");
    fx.daemon.shutdown().await;
}
