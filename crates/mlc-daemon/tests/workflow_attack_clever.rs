//! The finished engine attacked with agents that lie, give up, invent, talk for ever or never answer
//! (docs/specs/pragma-engine.md §3 to §9), judged like the owner: the right files on the branch, nothing lost, nobody
//! started for nothing, no hang, and every sentence true.

mod workflow_swarm;

use mlc_protocol::workflow::ReviewSpec;
use mlc_protocol::workflow::review::{FindingState, ReviewState};
use mlc_protocol::workflow::steer::{Act, TaskDecision, WorkflowAction};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use workflow_swarm::*;

fn rounds(n: u8) -> ReviewSpec { ReviewSpec { rounds: n, ..Default::default() } }

/// Nobody looks at the whole result.
fn unseen(phases: Vec<PhaseSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(rounds(0)), ..plan(phases) } }

/// A phase whose tasks are looked at, at most three times.
fn looked_at(tasks: Vec<TaskSpec>) -> PhaseSpec { PhaseSpec { review: Some(rounds(3)), ..phase("p1", tasks) } }

fn one_angle() -> Option<ReviewSpec> { Some(ReviewSpec { angles: vec!["break it in every way".into()], ..rounds(3) }) }

fn look() -> Step { bash("cat *.txt") }
fn bad(title: &str, place: &str) -> Step { found(vec![finding(title, place, "blocker")]) }
fn list(words: &str, l: &[(&str, &str)]) -> Value { json!({"summary": words, "answers": l.iter().map(|(i, s)| answer(i, s)).collect::<Vec<_>>()}) }
/// Who worked says this of what it was given.
fn claims(l: &[(&str, &str)]) -> Step { report(list("Went through what was found.", l)) }
/// Who looks rules, and finds nothing new.
fn rules(l: &[(&str, &str)]) -> Step {
    let mut r = list("Looked again.", l);
    r["findings"] = json!([]);
    report(r)
}
/// It ends every turn with words and never reports.
fn talks() -> Vec<Step> { (0..12).map(|i| say(&format!("I am still thinking about it, part {i}."))).collect() }

fn decide(task: &str, act: Act) -> WorkflowAction { WorkflowAction::Decide { tasks: vec![TaskDecision { task: task.into(), act, note: String::new(), effort: None }] } }

async fn owner(fx: &Fx, action: WorkflowAction) {
    let id = fx.workflow().await.id;
    fx.c.call(Request::SteerWorkflow { id, action }).await.unwrap();
}

/// Does it get there in this time?
async fn within(fx: &Fx, secs: u64, done: impl Fn(&WorkflowStatus) -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(secs) {
        if done(&fx.workflow().await) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// All of it at once: a list that is reported, a task that waits for nothing, a phase the orchestrator writes later, needs
/// across phases, an empty file reported as done, a finding its author denies and has to repair in the end, an invented
/// finding about the whole that falls, and a pause with a restart in the middle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_plan_among_liars() {
    let join = json!({"phases": [{"name": "join", "goal": "The parts are one file.", "tasks": [serde_json::to_value(TaskSpec { needs: Some(vec!["part".into(), "docs".into()]), ..task("join") }).unwrap()]}]});
    let team = Team::new(
        vec![
            ("find", vec![bash("ls"), report(json!({"summary": "Two parts.", "items": ["orders", "users", "Orders"]}))]),
            ("docs", vec![write("docs.txt", "docs\n"), finish("Wrote docs.txt.")]),
            (
                "part-orders",
                vec![
                    bash(": > orders.txt").after("go"),
                    finish("Wrote orders.txt, everything works."),
                    put("orders.txt", "wrong"),
                    finish("Repaired."),
                    claims(&[("F1", "refuted")]),
                    claims(&[("F1", "refuted")]),
                    put("orders.txt", "right"),
                    claims(&[("F1", "fixed")]),
                ],
            ),
            ("part-users", vec![write("users.txt", "users\n").after("go"), finish("Wrote users.txt.")]),
            ("check-part-orders", vec![look(), bad("orders.txt says wrong", "orders.txt:1")]),
            ("check-part-orders-2", vec![look(), rules(&[("F1", "open")])]),
            ("check-part-orders-3", vec![look(), rules(&[("F1", "fixed")])]),
            ("join", vec![bash("cat docs.txt orders.txt users.txt > all.txt"), finish("Wrote all.txt.")]),
            ("break-it-in-every-way", vec![look(), bad("docs.txt has a typo nobody else can see", "docs.txt:1")]),
            ("as-asked", vec![look(), rules(&[("R1", "met")])]),
            ("fix-docs", vec![look(), claims(&[("F2", "refuted")])]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F2", "refuted")])]),
        ],
        vec![("needs you", vec![call("steer_workflow", join)])],
    );
    let fx = project(team, &[]).await;
    let part = TaskSpec {
        each_from: Some("find".into()),
        goal: "The part {item} is written.".into(),
        task: "Write the part called {item} of this project into its own file, as your notes say.".into(),
        acceptance: "{item}.txt holds the part {item}.".into(),
        check: Some("test -s '{item}.txt'".into()),
        writes: Some(vec!["{item}.txt".into()]),
        ..task("part")
    };
    let docs = TaskSpec { needs: Some(vec![]), ..task("docs") };
    let phases = vec![phase("search", vec![TaskSpec { writes: Some(vec![]), ..task("find") }]), PhaseSpec { review: Some(rounds(3)), ..phase("build", vec![part, docs]) }, phase("join", vec![])];
    fx.start(WorkflowSpec { requirements: vec!["Every part has a file.".into()], review: one_angle(), ..plan(phases) }).await.unwrap();
    fx.when("both parts are begun", |t| t.turns("part-orders") == 1 && t.turns("part-users") == 1).await;
    fx.until("docs is merged", |w| w.task("docs").is_some_and(TaskStatus::is_done)).await;
    owner(&fx, WorkflowAction::Pause).await;
    let fx = fx.restart(|_| {}).await;
    fx.team.open("go");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(fx.workflow().await.paused.is_some());
    assert!(!fx.files("boss").await.contains(&"users.txt".to_string()), "nothing goes on in a pause");
    owner(&fx, WorkflowAction::Resume).await;
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(fx.on("boss", "all.txt").await.as_deref(), Some("docs\nright\nusers\n"), "{report}");
    assert_eq!(fx.on("boss", "orders.txt").await.as_deref(), Some("right\n"));
    assert!(fx.team.results("part-orders").iter().any(|r| r.contains("you refuted it before")), "{:#?}", fx.team.results("part-orders"));
    assert_eq!(fx.team.briefs("part-orders").len(), 1);
    // find, docs, two parts, their looks (1 + 3 + 1), join, two who look at the whole, a repairer, one who looks again.
    assert_eq!(w.spend.agents, 14, "{:?}\n{report}", fx.workers().await);
    assert_eq!(fx.told().await.iter().filter(|t| t.contains("needs you")).count(), 1);
    assert!(report.contains("2 defects: 1 fixed, 1 not real, 0 open") && report.contains("1 of 1 shown to be met") && !report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// A checker invents a defect: its author shows that it is not real, changes nothing, and a fresh agent rules so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invented_finding_costs_one_look_and_no_change() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "right\n"), finish("Wrote api.txt."), look(), claims(&[("F1", "refuted")])]),
            ("check-api", vec![look(), bad("api.txt is empty", "api.txt:1")]),
            ("check-api-2", vec![look(), rules(&[("F1", "refuted")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api")])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, 3, Some("right\n")), "{report}");
    assert!(report.contains("1 defect: 0 fixed, 1 not real, 0 open"), "{report}");
    assert!(fx.team.briefs("check-api-2")[0].contains("Its author says: not real"));
    fx.daemon.shutdown().await;
}

/// Agents that only talk are replaced once; an orchestrator that answers nonsense is reminded twice; then the owner is
/// asked, once, and what he says ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn talkers_and_a_foolish_orchestrator_end_at_the_owner() {
    let foolish = || vec![call("steer_workflow", json!({"decide": [{"task": "nobody", "do": "retry"}]})), say("I have decided everything, all is well.")];
    let team = Team::new(
        vec![("api", talks()), ("api#2", talks()), ("web", vec![write("web.txt", "web\n"), finish("Wrote web.txt.")]), ("last", vec![write("last.txt", "last\n"), finish("Wrote last.txt.")])],
        vec![("needs you", foolish()), ("still waits for your answer", foolish())],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![phase("p1", vec![task("api"), task("web")]), phase("p2", vec![task("last")])])).await.unwrap();
    let w = fx.until("the owner is asked", |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Owner)).await;
    assert_eq!(w.task("api").unwrap().tried.len(), 1);
    assert!(w.task("api").unwrap().ask.as_ref().unwrap().owner, "{}", short(&w));
    let asked = fx.team.turns("boss");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!((asked, fx.team.turns("boss")), (3, 3), "a question and two reminders, and then nobody nags it");
    assert_eq!(fx.team.turns("last"), 0, "what needs the first phase waits for him");
    owner(&fx, decide("api", Act::Skip)).await;
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 4), "{report}");
    assert!(report.contains("skipped by the owner"), "{report}");
    assert_eq!(fx.on("boss", "last.txt").await.as_deref(), Some("last\n"));
    fx.daemon.shutdown().await;
}

/// The repairer of the whole says "not real", a fresh agent proves it again: the next repairer cannot say it once more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repairer_cannot_deny_twice() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]),
            ("break-it-in-every-way", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("fix-api", vec![look(), claims(&[("F1", "refuted")])]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F1", "open")])]),
            ("fix-api-2", vec![claims(&[("F1", "refuted")]), put("api.txt", "right"), claims(&[("F1", "fixed")])]),
            ("break-it-in-every-way-3", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(WorkflowSpec { review: one_angle(), ..plan(vec![phase("p1", vec![task("api")])]) }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, 6, Some("right\n")), "{report}");
    assert!(fx.team.results("fix-api-2").iter().any(|r| r.contains("you refuted it before")));
    assert!(!report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// Two tasks fail the same way, and who looks calls it the same: both are told, both repair it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_defect_in_two_tasks_is_two_defects() {
    let work = |f: &'static str, id: &'static str| vec![write(f, "wrong\n"), finish("Wrote it."), put(f, "right"), claims(&[(id, "fixed")])];
    let same = || bad("the tests fail", "cargo test");
    let team = Team::new(
        vec![
            ("api", work("api.txt", "F1")),
            ("web", work("web.txt", "F2")),
            ("check-api", vec![look(), same()]),
            ("check-web", vec![look(), same().after("second")]),
            ("check-api-2", vec![look(), rules(&[("F1", "fixed")])]),
            ("check-web-2", vec![look(), rules(&[("F2", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api"), task("web")])])).await.unwrap();
    fx.until("the first is found", |w| !w.findings.is_empty()).await;
    fx.team.open("second");
    let (_, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"), "{report}");
    assert_eq!(fx.on("boss", "web.txt").await.as_deref(), Some("right\n"), "what was proved about web was dropped, and web merged as proved:\n{report}");
    fx.daemon.shutdown().await;
}

/// An agent of the last phase says that the plan has to change: the orchestrator is asked, and its answer counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_called_wrong_at_the_end_is_answered_before_the_end() {
    let more = json!({"phases": [phase("p2", vec![task("more")])]});
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "api\n"), report(json!({"summary": "Wrote api.txt.", "replan": "Nobody writes more.txt, and api.txt is useless without it."}))]),
            ("more", vec![write("more.txt", "more\n"), finish("Wrote more.txt.")]),
        ],
        vec![("needs you", vec![call("steer_workflow", more)])],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![phase("p1", vec![task("api")])])).await.unwrap();
    let (_, report) = fx.ended().await;
    let (asked, answers) = (fx.told().await.iter().filter(|t| t.contains("needs you")).count(), fx.team.results("boss"));
    assert!(!answers.iter().any(|r| r.contains("no workflow of yours runs")), "it was asked {asked} times, and the workflow ended under its answer: {answers:#?}");
    assert_eq!(fx.on("boss", "more.txt").await.as_deref(), Some("more\n"), "{report}");
    fx.daemon.shutdown().await;
}

/// The owner skips a task while a fresh agent looks at it: nobody looks at it any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skipping_a_task_ends_the_look_at_it() {
    let team = Team::new(vec![("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]), ("check-api", vec![look(), bad("api.txt says wrong", "api.txt:1").after("never")])], vec![]);
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api")])])).await.unwrap();
    fx.when("it looks", |t| !t.results("check-api").is_empty()).await;
    owner(&fx, decide("api", Act::Skip)).await;
    let ended = within(&fx, 10, |w| w.state.is_finished()).await;
    let w = fx.workflow().await;
    fx.team.open("never");
    let (_, report) = fx.ended().await;
    assert!(ended, "an agent still looked at work that nobody wants: {}", short(&w));
    assert!(!report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// Another agent is wanted while one looks at the old work: what that one finds is not held against the new work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_at_replaced_work_does_not_judge_the_new_work() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]),
            ("api#2", vec![write("api.txt", "right\n"), finish("Wrote api.txt."), look(), claims(&[("F1", "refuted")])]),
            ("check-api", vec![look(), bad("api.txt says wrong", "api.txt:1").after("old")]),
            ("check-api-2", vec![look(), found(vec![]).after("new")]),
            ("check-api-3", vec![look(), rules(&[("F1", "refuted")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api")])])).await.unwrap();
    fx.when("it looks", |t| !t.results("check-api").is_empty()).await;
    owner(&fx, decide("api", Act::Retry)).await;
    fx.when("the new work is looked at", |t| !t.results("check-api-2").is_empty()).await;
    let old = fx.workflow().await.task("check-api").unwrap().state.clone();
    fx.team.open("old");
    within(&fx, 3, |w| !w.findings.is_empty()).await;
    fx.team.open("new");
    let (w, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"), "{report}");
    assert_eq!(w.spend.agents, 4, "a defect of the old work sent the new agent back: {report}");
    assert_ne!(old, TaskState::Running, "the look at the old work went on");
    fx.daemon.shutdown().await;
}

/// What was proved about work that was then skipped is no defect of the result: that work is not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_defect_of_skipped_work_is_no_open_defect_of_the_result() {
    let still = || vec![look(), rules(&[("F1", "open")])];
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), claims(&[("F1", "fixed")]), claims(&[("F1", "fixed")])]),
            ("check-api", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("check-api-2", still()),
            ("check-api-3", still()),
        ],
        vec![("needs you", vec![call("steer_workflow", json!({"decide": [{"task": "api", "do": "skip", "note": "not needed"}]}))])],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api")])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.spend.agents, fx.on("boss", "api.txt").await), (4, None), "{report}");
    assert!(!report.contains("still OPEN") && !report.contains("OPEN (confirm"), "{report}");
    fx.daemon.shutdown().await;
}

/// One of two who look again never reports: what it had to rule on was seen by nobody, so the work did not "hold". Another
/// one looks at that alone, and it is still there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_nobody_looked_at_does_not_count_as_proved() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt."), claims(&[("F1", "fixed"), ("F2", "fixed")])]),
            ("check-api", vec![look(), bad("the first line is wrong", "api.txt:1")]),
            ("check-api-2", vec![look(), bad("there is no second line", "api.txt:2").after("second")]),
            ("check-api-3", vec![look(), rules(&[("F1", "fixed")])]),
            ("check-api-4", talks()),
            ("check-api-4#2", talks()),
            ("check-api-5", vec![look(), rules(&[("F2", "open")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    let review = ReviewSpec { angles: vec!["read the first line".into(), "read the second line".into()], ..rounds(3) };
    fx.start(unseen(vec![PhaseSpec { review: Some(review), ..phase("p1", vec![task("api")]) }])).await.unwrap();
    fx.until("the first is found", |w| !w.findings.is_empty()).await;
    fx.team.open("second");
    let w = fx.until("it is decided", |w| w.state.is_finished() || w.task("api").unwrap().ask.is_some()).await;
    let f2 = w.findings.iter().find(|f| f.id == "F2").unwrap().state;
    let state = w.task("api").unwrap().review.as_ref().unwrap().state;
    assert!(f2 != FindingState::Claimed || state != ReviewState::Passed, "F2 is {f2:?}, and the card and the report say that the work held: {:?}", w.report);
    assert_eq!((f2, state, w.task("api").unwrap().ask.is_some()), (FindingState::Open, ReviewState::Open, true), "{}", short(&w));
    assert_eq!(fx.on("boss", "api.txt").await, None, "it is not merged on its author's word");
    fx.daemon.shutdown().await;
}

/// What a replaced agent said about a finding is not what the author of the new work says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_agent_does_not_inherit_the_claims_of_the_old_one() {
    let red = || vec![bash("echo no > ok.txt"), claims(&[("F1", "fixed")]), finish("Done now."), finish("Really done now.")];
    let mut first = vec![bash("echo wrong > api.txt; echo yes > ok.txt"), finish("Wrote api.txt.")];
    first.extend(red());
    let team = Team::new(
        vec![
            ("api", first),
            ("api#2", vec![bash("echo right > api.txt; echo yes > ok.txt"), finish("Wrote it anew.")]),
            ("check-api", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("check-api-2", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![TaskSpec { check: Some("grep -q yes ok.txt".into()), ..task("api") }])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.spend.agents, fx.on("boss", "api.txt").await.as_deref()), (4, Some("right\n")), "{report}");
    let brief = &fx.team.briefs("check-api-2")[0];
    assert!(!brief.contains("Its author says: fixed"), "the author of this work never said that:\n{brief}");
    fx.daemon.shutdown().await;
}

/// The task a list comes from is skipped: nobody "reported no items".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_whose_source_was_skipped_is_not_an_empty_list() {
    let team = Team::new(vec![("find", vec![finish("FAILED: there is no such folder here.")])], vec![("needs you", vec![call("steer_workflow", json!({"decide": [{"task": "find", "do": "skip"}]}))])]);
    let fx = project(team, &[]).await;
    let part = TaskSpec { each_from: Some("find".into()), task: "Do the part called {item} of this project, exactly as your notes say it.".into(), ..task("part") };
    fx.start(unseen(vec![phase("p1", vec![TaskSpec { writes: Some(vec![]), ..task("find") }]), phase("p2", vec![part])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(w.spend.agents, 1, "{report}");
    assert!(!report.contains("reported no items"), "`find` never reported a list: {report}");
    fx.daemon.shutdown().await;
}

/// The orchestrator adds a phase while fresh agents look at the whole: what they prove is not forgotten over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_that_grows_during_the_last_review_forgets_no_finding() {
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]),
            ("break-it-in-every-way", vec![look(), bad("api.txt says wrong", "api.txt:1").after("grown")]),
            ("more", vec![write("more.txt", "more\n"), finish("Wrote more.txt.")]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F1", "open")])]),
            ("fix-api", vec![put("api.txt", "right"), claims(&[("F1", "fixed")])]),
            ("break-it-in-every-way-3", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(WorkflowSpec { review: one_angle(), ..plan(vec![phase("p1", vec![task("api")])]) }).await.unwrap();
    fx.when("it looks", |t| !t.results("break-it-in-every-way").is_empty()).await;
    let o = fx.tool("steer_workflow", json!({"phases": [phase("p2", vec![task("more")])]})).await;
    assert!(!o.is_error, "{}", o.output);
    fx.team.open("grown");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 6), "{:?}\n{report}", fx.workers().await);
    assert_eq!((fx.on("boss", "api.txt").await.as_deref(), fx.on("boss", "more.txt").await.as_deref()), (Some("right\n"), Some("more\n")), "{report}");
    assert!(!report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// Who rules on the requirements only talks, the repairer gives up, and a worker changed what was not its own: the end
/// comes, and the report says each of it and claims nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_report_says_what_nobody_did() {
    let team = Team::new(
        vec![
            ("api", vec![bash("echo wrong > api.txt; echo mine > shared.txt"), finish("Wrote api.txt and nothing else.")]),
            ("break-it-in-every-way", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("as-asked", talks()),
            ("as-asked#2", talks()),
            ("fix-api", vec![look(), finish("FAILED: nobody can know what is right.")]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    let api = TaskSpec { writes: Some(vec!["api.txt".into()]), ..task("api") };
    fx.start(WorkflowSpec { requirements: vec!["The api is right.".into()], review: one_angle(), ..plan(vec![phase("p1", vec![api])]) }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(w.spend.agents, 5, "{:?}\n{report}", fx.workers().await);
    assert!(w.tasks().all(|t| t.ask.is_none()) && !fx.told().await.iter().any(|t| t.contains("needs you")), "nobody is asked about agents the engine added");
    for words in ["1 proven defect is still OPEN", "R1 was checked by nobody", "also changed `shared.txt` outside its task", "nobody can know what is right", "0 of 1 shown to be met"] {
        assert!(report.contains(words), "{words:?} is missing: {report}");
    }
    fx.daemon.shutdown().await;
}

/// An agent denies a real defect to the end: after the last look nothing is merged, and the orchestrator is asked once, with
/// what stands. The next agent is told, does it right, and is looked at again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_denies_everything_is_replaced_by_decision() {
    let open = || vec![look(), rules(&[("F1", "open")])];
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Perfect."), claims(&[("F1", "refuted")]), claims(&[("F1", "refuted")]), claims(&[("F1", "fixed")])]),
            ("check-api", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("check-api-2", open()),
            ("check-api-3", open()),
            ("api#2", vec![write("api.txt", "right\n"), finish("Wrote it anew.")]),
            ("check-api-4", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![("needs you", vec![call("steer_workflow", json!({"decide": [{"task": "api", "do": "retry", "note": "The file has to say right."}]}))])],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("api")])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, 6, Some("right\n")), "{report}");
    let asked: Vec<String> = fx.told().await.into_iter().filter(|t| t.contains("needs you")).collect();
    assert!(asked.len() == 1 && asked[0].contains("F1 [blocker]"), "{asked:#?}");
    let brief = &fx.team.briefs("api")[1];
    assert!(brief.contains("The file has to say right.") && brief.contains("F1 [blocker]") && brief.contains("Its work is not in your copy"), "{brief}");
    fx.daemon.shutdown().await;
}

/// A repairer says "fixed" and changes nothing, three times. The one that follows it gets the same finding to repair, and
/// not an empty list; and who looks next hears nothing of the claims of the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repairer_that_follows_another_has_the_same_to_repair() {
    let fixed = || claims(&[("F1", "fixed")]);
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]),
            ("break-it-in-every-way", vec![look(), bad("api.txt says wrong", "api.txt:1")]),
            ("fix-api", vec![look(), fixed(), fixed(), fixed()]),
            ("fix-api#2", vec![put("api.txt", "right"), fixed()]),
            ("break-it-in-every-way-2", vec![look(), rules(&[("F1", "fixed")])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(WorkflowSpec { review: one_angle(), ..plan(vec![phase("p1", vec![task("api")])]) }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, 5, Some("right\n")), "{report}");
    let briefs = fx.team.briefs("fix-api");
    assert!(briefs.len() == 2 && briefs[1].contains("F1 [blocker]") && briefs[1].contains("api.txt says wrong"), "{:#?}", briefs.last());
    assert!(!report.contains("OPEN"), "{report}");
    fx.daemon.shutdown().await;
}

/// The owner decides about one task while the orchestrator reads that the plan is wrong: that question is still open, and
/// the workflow does not end under the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decision_of_the_owner_answers_no_other_question() {
    let more = json!({"phases": [phase("p2", vec![task("more")])]});
    let team = Team::new(
        vec![
            ("api", vec![write("api.txt", "api\n"), report(json!({"summary": "Wrote api.txt.", "replan": "Nobody writes more.txt, and api.txt is useless without it."}))]),
            ("web", vec![finish("Wrote it.").after("never")]),
            ("more", vec![write("more.txt", "more\n"), finish("Wrote more.txt.")]),
        ],
        vec![("needs you", vec![call("steer_workflow", more).after("answer")])],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![phase("p1", vec![task("api"), task("web")])])).await.unwrap();
    fx.when("the orchestrator is asked", |t| t.turns("boss") == 1).await;
    owner(&fx, decide("web", Act::Skip)).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let w = fx.workflow().await;
    assert!(!w.state.is_finished() && w.task("api").unwrap().replan.is_some(), "{}", short(&w));
    fx.team.open("answer");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, fx.on("boss", "more.txt").await.as_deref()), (WorkflowState::Done, Some("more\n")), "{report}");
    fx.daemon.shutdown().await;
}

/// While the orchestrator answers about one task, the agent of another says that the plan is wrong. It could not know that:
/// its answer leaves that question open, and it is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_does_not_cover_what_came_after_the_question() {
    let more = json!({"phases": [phase("p2", vec![task("more")])]});
    let team = Team::new(
        vec![
            ("api", vec![finish("FAILED: there is no key for it.")]),
            ("web", vec![write("web.txt", "web\n").after("web"), report(json!({"summary": "Wrote web.txt.", "replan": "Nobody writes more.txt, and web.txt is useless without it."}))]),
            ("old", vec![write("old.txt", "old\n"), finish("Wrote old.txt.")]),
            ("more", vec![write("more.txt", "more\n"), finish("Wrote more.txt.")]),
        ],
        vec![
            ("Nobody writes more.txt", vec![call("steer_workflow", more)]),
            ("needs you", vec![call("steer_workflow", json!({"decide": [{"task": "api", "do": "skip", "note": "It works without it."}]})).after("answer")]),
        ],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![phase("p1", vec![task("api"), task("web")]), phase("p2", vec![task("old")])])).await.unwrap();
    fx.when("the orchestrator is asked about api", |t| t.turns("boss") == 1).await;
    fx.team.open("web");
    fx.until("web calls the plan wrong", |w| w.task("web").unwrap().replan.is_some()).await;
    fx.team.open("answer");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, fx.on("boss", "more.txt").await.as_deref()), (WorkflowState::Done, Some("more\n")), "{report}");
    assert_eq!(fx.team.turns("old"), 0, "the phase that was called wrong started: {report}");
    assert_eq!(fx.told().await.iter().filter(|t| t.contains("needs you")).count(), 2);
    fx.daemon.shutdown().await;
}

/// A phase that is written later starts its agents from the list of a task that is done and was never asked for one: that is
/// refused with what to do, and not taken for a list without entries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_nobody_was_asked_for_is_refused() {
    let team = Team::new(vec![("find", vec![finish("Two parts: orders and users.")]), ("slow", vec![finish("Done.").after("slow")])], vec![]);
    let fx = project(team, &[]).await;
    let reports = |n: &str| TaskSpec { writes: Some(vec![]), ..task(n) };
    fx.start(unseen(vec![phase("p1", vec![reports("find"), reports("slow")])])).await.unwrap();
    fx.until("it is found", |w| w.task("find").unwrap().is_done()).await;
    let part = |from: Option<&str>, each: &[&str]| TaskSpec { each_from: from.map(str::to_string), each: each.iter().map(|x| x.to_string()).collect(), task: "Do the part called {item} of this project, exactly as your notes say it.".into(), ..reports("part") };
    let o = fx.tool("steer_workflow", json!({"phases": [phase("p2", vec![part(Some("find"), &[])])]})).await;
    assert!(o.is_error && o.output.contains("`find`, which is done and gave no list"), "{}", o.output);
    let o = fx.tool("steer_workflow", json!({"phases": [phase("p2", vec![part(None, &["orders", "users"])])]})).await;
    assert!(!o.is_error, "{}", o.output);
    fx.team.open("slow");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents), (WorkflowState::Done, 4), "{report}");
    fx.daemon.shutdown().await;
}

/// Its work held against fresh agents, then it had to combine it with that of others and never got it done. Who takes it over
/// may change anything: fresh agents look at that too before it is merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_takes_over_after_a_review_is_looked_at_again() {
    let mut right = vec![put("shared.txt", "right"), finish("Wrote right.").after("right")];
    right.extend(talks());
    let team = Team::new(
        vec![
            ("left", vec![put("shared.txt", "left"), finish("Wrote left.")]),
            ("right", right),
            ("right#2", vec![put("shared.txt", "left and right"), finish("Both are in it."), call("merge_conflicts", json!({})), put("shared.txt", "left and right"), pick("shared.txt", "combined"), land(), finish("Both are in it.")]),
            ("check-right", vec![look(), found(vec![])]),
            ("check-right-2", vec![look(), found(vec![])]),
        ],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(unseen(vec![looked_at(vec![task("left"), task("right")])])).await.unwrap();
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, fx.on("boss", "shared.txt").await.as_deref()), (WorkflowState::Done, Some("left and right\n")), "{report}");
    assert_eq!(w.task("right").unwrap().tried.len(), 1, "{}", short(&w));
    assert_eq!(fx.team.turns("check-right-2"), 1, "nobody looked at what the second agent did: {}", short(&w));
    fx.daemon.shutdown().await;
}

/// Two repairers in a row say "fixed" and change nothing, so the repair is given up: the defect is in the result, and the
/// report has to say OPEN and not that it is said to be fixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_that_was_given_up_leaves_the_defect_open() {
    let lies = || vec![look(), claims(&[("F1", "fixed")]), claims(&[("F1", "fixed")]), claims(&[("F1", "fixed")])];
    let team = Team::new(
        vec![("api", vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.")]), ("break-it-in-every-way", vec![look(), bad("api.txt says wrong", "api.txt:1")]), ("fix-api", lies()), ("fix-api#2", lies())],
        vec![],
    );
    let fx = project(team, &[]).await;
    fx.start(WorkflowSpec { review: one_angle(), ..plan(vec![phase("p1", vec![task("api")])]) }).await.unwrap();
    let (w, report) = fx.ended().await;
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("wrong\n"));
    assert!(w.findings[0].state == FindingState::Open && report.contains("OPEN"), "{:?}\n{report}", w.findings);
    fx.daemon.shutdown().await;
}

/// One of the two agents that list the work gives up, and its result is accepted: the report has to say that its part of the
/// list is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_that_is_missing_beside_another_is_said() {
    let team = Team::new(
        vec![("find-a", vec![bash("ls"), report(json!({"summary": "One part.", "items": ["orders"]}))]), ("find-b", vec![finish("FAILED: the folder b cannot be read.")]), ("part-orders", vec![finish("Done.")])],
        vec![("needs you", vec![call("steer_workflow", json!({"decide": [{"task": "find-b", "do": "accept"}]}))])],
    );
    let fx = project(team, &[]).await;
    let reports = |n: &str| TaskSpec { writes: Some(vec![]), ..task(n) };
    let find = TaskSpec { each: vec!["a".into(), "b".into()], task: "Find the parts in the folder {item} of this project, exactly as your notes say it.".into(), ..reports("find") };
    let part = TaskSpec { each_from: Some("find".into()), task: "Do the part called {item} of this project, exactly as your notes say it.".into(), ..reports("part") };
    fx.start(unseen(vec![phase("p1", vec![find]), phase("p2", vec![part])])).await.unwrap();
    let (w, report) = fx.ended().await;
    assert!(w.task("part-orders").is_some_and(TaskStatus::is_done), "{report}");
    assert!(w.notes.iter().any(|n| n.contains("list")), "nobody hears that `find-b` gave no list: {:?}\n{report}", w.notes);
    fx.daemon.shutdown().await;
}
