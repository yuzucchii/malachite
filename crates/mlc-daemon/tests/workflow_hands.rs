//! The agents of a workflow at work, on a real daemon with scripted agents (docs/specs/pragma-engine.md §3, §6, §14 E2): how
//! they are helped on, how what they report is judged, who takes over when one does not get it done, and what the owner's
//! own click does. Reviews are off here (`workflow_reviews.rs`).

mod workflow_swarm;

use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use workflow_swarm::*;

async fn swarm(rule: impl Fn(&str, usize, &str) -> Option<Step> + Send + Sync + 'static) -> Fx {
    // An agent that says nothing for this long is silent.
    TWEAK.get_or_init(|| |cfg| (cfg.swarm.silent, cfg.swarm.gather) = (Duration::from_secs(5), Duration::from_millis(1_500)));
    project(Team::ruled(rule), &[]).await
}

/// A worker that writes its own file and reports it.
fn does(name: &str, answered: usize) -> Step {
    match answered {
        0 => write(&format!("{name}.txt"), "it works\n"),
        1 => finish(&format!("Wrote {name}.txt.")),
        _ => say("ok"),
    }
}

/// Without a review of the whole result.
fn job(tasks: Vec<TaskSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(ReviewSpec { rounds: 0, ..Default::default() }), ..plan(vec![phase("p1", tasks)]) } }

/// Its file has to hold "it works".
fn checked(name: &str) -> TaskSpec { TaskSpec { check: Some(format!("grep 'it works' {name}.txt")), writes: Some(vec![format!("{name}.txt")]), ..task(name) } }

fn row<'a>(w: &'a WorkflowStatus, task: &str) -> &'a TaskStatus { w.task(task).unwrap() }

fn asked(w: &WorkflowStatus, task: &str) -> Option<TaskFault> { row(w, task).ask.as_ref().map(|a| a.fault) }

async fn skip(f: &Fx, tasks: &[&str]) {
    let decide: Vec<Value> = tasks.iter().map(|t| json!({"task": t, "do": "skip", "note": "not needed"})).collect();
    let o = f.tool("steer_workflow", json!({"decide": decide})).await;
    assert!(!o.is_error, "{o:?}");
}

async fn say_to(f: &Fx, room: Room, text: &str) { f.c.call(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await.unwrap(); }

async fn history(f: &Fx, room: Room) -> Vec<Message> {
    match f.c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

/// Wait until the system says this to the first agent of a task; how often it did.
async fn until_told(f: &Fx, task: &str, words: &str) -> usize {
    let started = std::time::Instant::now();
    loop {
        let first = f.agents().await.into_iter().filter(|a| a.meta.workflow.as_ref().is_some_and(|w| w.task == task)).min_by_key(|a| a.created_ms);
        if let Some(a) = first {
            let n = history(f, a.room).await.iter().filter(|m| m.author == Author::System && m.text().starts_with(words)).count();
            if n > 0 {
                return n;
            }
        }
        assert!(started.elapsed() < WAIT, "it was never told {words:?}: {:#?}", f.workflow().await);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_turns_that_get_further_are_no_fault() {
    // Its steps are used up after each file; only the last turn has the report.
    let f = swarm(|n, a, _| {
        Some(match (n, a) {
            ("long", a) if a < 10 && a % 2 == 0 => write(&format!("part{}.txt", a / 2), "done\n"),
            ("long", a) if a < 10 => say("The next part comes in my next turn."),
            ("long", 10) => finish("Wrote five parts."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![task("long")])).await.unwrap();
    let (w, _) = f.ended().await;
    assert_eq!((w.state, row(&w, "long").tried.len(), row(&w, "long").changed.as_ref().unwrap().files), (WorkflowState::Done, 0, 5), "{w:#?}");
    let told = f.told_to("long").await;
    assert_eq!(told.iter().filter(|t| t.starts_with("Your turn ended, your task has not")).count(), 5, "{told:#?}");
    assert!(f.files("boss").await.contains(&"part4.txt".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_reminders_then_a_second_agent_goes_on_from_the_first_ones_work() {
    let f = swarm(|n, a, brief| {
        Some(match (n, a) {
            ("quiet", 0) => write("half.txt", "half\n"),
            ("quiet", _) => say("I think that is all."),
            // Its copy has what the first one left behind.
            ("quiet#2", 0) => bash("cat half.txt"),
            ("quiet#2", 1) => write("rest.txt", if brief.contains("stopped without a report") { "it works\n" } else { "was not told\n" }),
            ("quiet#2", 2) => finish("Finished it."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![task("quiet")])).await.unwrap();
    let (w, _) = f.ended().await;
    let t = row(&w, "quiet");
    assert_eq!((w.state, t.tried.len(), t.tried[0].fault), (WorkflowState::Done, 1, TaskFault::NoReport), "{w:#?}");
    assert!(f.team.results("quiet#2")[0].contains("half"), "{:?}", f.team.results("quiet#2"));
    // Once further (the file), then twice reminded.
    assert_eq!(f.team.turns("quiet"), 4);
    // What the first one had not committed was not lost.
    assert_eq!((f.on("boss", "half.txt").await.as_deref(), f.on("boss", "rest.txt").await.as_deref()), (Some("half\n"), Some("it works\n")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_without_a_change_and_a_red_check_go_back_to_the_same_agent() {
    let f = swarm(|n, a, _| {
        Some(match (n, a) {
            ("api", 0) => finish("Did all of it."),
            ("api", 1) => write("api.txt", "it breaks\n"),
            ("api", 2) => finish("Now it is there."),
            ("api", 3) => bash("printf 'it works\\n' > api.txt"),
            ("api", 4) => finish("Repaired."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![checked("api")])).await.unwrap();
    let (w, _) = f.ended().await;
    let t = row(&w, "api");
    assert_eq!((w.state, t.tried.len(), t.check.as_ref().map(|c| c.passed)), (WorkflowState::Done, 0, Some(true)), "{w:#?}");
    assert!(matches!(&t.state, TaskState::Done { summary } if summary == "Repaired."), "an old finish was taken: {t:#?}");
    let told = f.told_to("api").await;
    assert_eq!(told.len(), 2, "{told:#?}");
    assert!(told[0].starts_with("You reported done, but your branch has no change") && told[1].contains("`grep 'it works' api.txt` fails") && told[1].contains("exit code 1, repair 2 of 2"), "{told:#?}");
    assert_eq!(f.on("boss", "api.txt").await.as_deref(), Some("it works\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_that_stays_red_gets_one_stronger_agent_and_then_a_question() {
    let f = swarm(|n, a, _| {
        Some(match a {
            _ if !n.starts_with("api") => say("ok"),
            0 => write("api.txt", "it breaks\n"),
            _ => finish("Done."),
        })
    })
    .await;
    f.start(job(vec![checked("api")])).await.unwrap();
    let w = f.until("a question", |w| asked(w, "api").is_some()).await;
    let t = row(&w, "api");
    assert_eq!((asked(&w, "api"), t.tried.len(), t.tried[0].fault), (Some(TaskFault::CheckFailed), 1, TaskFault::CheckFailed), "{w:#?}");
    let briefs = f.team.briefs("api");
    assert!(briefs.len() == 2 && briefs[1].contains("`grep 'it works' api.txt` fails"), "the second one is not told why: {briefs:#?}");
    // The second one began from the orchestrator's branch.
    assert!(!f.files("boss").await.contains(&"api.txt".to_string()));
    skip(&f, &["api"]).await;
    f.ended().await;
    assert_eq!(f.workers().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_gives_up_is_asked_about_at_once() {
    let f = swarm(|n, a, _| Some(if n == "api" && a == 0 { finish("FAILED: there is no such interface.") } else { does(n, a) })).await;
    f.start(job(vec![task("api"), task("web")])).await.unwrap();
    let w = f.until("a question and the other one done", |w| asked(w, "api").is_some() && row(w, "web").is_done()).await;
    assert!(asked(&w, "api") == Some(TaskFault::GaveUp) && row(&w, "api").ask.as_ref().unwrap().why.contains("no such interface") && row(&w, "api").tried.is_empty(), "{w:#?}");
    skip(&f, &["api"]).await;
    let (w, _) = f.ended().await;
    assert_eq!((w.state, f.workers().await.len()), (WorkflowState::Done, 2), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_wrong_check_for_a_whole_list_is_one_question() {
    let f = swarm(|n, a, _| {
        let name = n.split('#').next().unwrap();
        Some(if a == 0 { write(&format!("{name}.txt"), "it works\n") } else { finish("Done.") })
    })
    .await;
    let names: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let wrong = |n: &&str| TaskSpec { check: Some("grep 'no such words' README.md".into()), ..task(n) };
    f.start(WorkflowSpec { max_parallel: Some(3), ..job(names.iter().map(wrong).collect()) }).await.unwrap();
    let w = f.until("nobody works any more, and it is asked", |w| w.tasks().any(|t| t.ask.is_some()) && w.tasks().all(|t| t.state != TaskState::Running)).await;
    let begun = w.tasks().filter(|t| t.agent.is_some() || !t.tried.is_empty()).count();
    assert!(begun < 30, "{begun} were sent into it: {w:#?}");
    // Those who failed first got a second agent, before it was plain that the check is wrong for all.
    let before = f.workers().await.len();
    assert!(before <= begun + 3, "{before} agents for {begun} tasks");
    f.until("it asks", |w| w.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Plan || x.kind == WaitKind::Owner)).await;
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let questions = f.told().await.into_iter().filter(|t| t.contains("needs you")).count();
    assert_eq!(questions, 1, "{:#?}", f.told().await);
    assert_eq!(f.workers().await.len(), before);
    skip(&f, &names).await;
    f.ended().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_stops_one_of_four_and_his_next_message_goes_on() {
    // (A turn that was cut may or may not be in its conversation: its calls are counted here.)
    let calls = AtomicUsize::new(0);
    let f = swarm(move |n, a, _| {
        let a = if n == "one" { calls.fetch_add(1, Relaxed) } else { a };
        Some(match (n, a) {
            ("one", 0) => write("half.txt", "half\n"),
            ("one", 1) => say("never said").after("never"),
            (_, 0) => does(n, a),
            ("one", 2) => write("one.txt", "it works\n"),
            ("one", 3) => finish("Wrote one.txt."),
            _ => does(n, a).after("others"),
        })
    })
    .await;
    f.start(job(["one", "two", "three", "four"].iter().map(|n| task(n)).collect())).await.unwrap();
    f.when("all of them work", |t| t.total() >= 8).await;
    let one = f.agent_of("one").await;
    let turn = history(&f, one.room).await.into_iter().rev().find(|m| m.author == Author::Agent(one.id) && m.status == MessageStatus::Streaming).expect("a turn");
    f.c.call(Request::CancelMessage { id: turn.id }).await.unwrap();
    f.team.open("others");
    let w = f.until("the others are done", |w| w.tasks().filter(|t| t.is_done()).count() == 3 && asked(w, "one").is_some()).await;
    let ask = row(&w, "one").ask.clone().unwrap();
    assert!(ask.fault == TaskFault::Stopped && ask.owner && !w.state.is_finished(), "{w:#?}");
    // What it wrote is saved, and it is still there to talk to.
    let started = std::time::Instant::now();
    while f.on(&one.spec.name, "half.txt").await.is_none() {
        assert!(started.elapsed() < WAIT, "its half was not saved");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    say_to(&f, one.room, "Go on, please.").await;
    let (w, _) = f.ended().await;
    assert_eq!((w.state, row(&w, "one").tried.len(), f.workers().await.len()), (WorkflowState::Done, 0, 4), "{w:#?}");
    assert_eq!((f.on("boss", "one.txt").await.as_deref(), f.on("boss", "half.txt").await.as_deref()), (Some("it works\n"), Some("half\n")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_reported_after_the_owner_stopped_its_agent_is_the_list() {
    let calls = AtomicUsize::new(0);
    let f = swarm(move |n, a, _| {
        Some(match n {
            "look" => match calls.fetch_add(1, Relaxed) {
                0 => bash("true"),
                1 => say("never said").after("never"),
                2 => finish("Looked."),
                3 => report(json!({"summary": "Two places.", "items": ["east", "west"]})),
                _ => say("ok"),
            },
            _ => does(n, a),
        })
    })
    .await;
    let look = TaskSpec { writes: Some(vec![]), ..task("look") };
    let each = TaskSpec { each_from: Some("look".into()), goal: "This place is finished: {item}.".into(), ..task("job") };
    let spec = WorkflowSpec { phases: vec![phase("p1", vec![look]), phase("p2", vec![each])], ..job(vec![]) };
    f.start(spec).await.unwrap();
    f.when("it looks", |t| t.total() >= 2).await;
    let look = f.agent_of("look").await;
    let turn = history(&f, look.room).await.into_iter().rev().find(|m| m.author == Author::Agent(look.id) && m.status == MessageStatus::Streaming).expect("a turn");
    f.c.call(Request::CancelMessage { id: turn.id }).await.unwrap();
    f.until("it waits for the owner", |w| asked(w, "look") == Some(TaskFault::Stopped)).await;
    say_to(&f, look.room, "Go on, please.").await;
    let (w, _) = f.ended().await;
    // A report without the list is refused in the same turn, and what it lists then gets its agents.
    assert!(f.team.results("look").iter().any(|r| r.contains("items")), "{:#?}", f.team.results("look"));
    assert_eq!((w.state, w.phases[1].tasks.iter().filter(|t| t.is_done() && t.of.as_deref() == Some("job")).count()), (WorkflowState::Done, 2), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_agent_is_cut_and_told_to_go_on_and_then_replaced() {
    let f = swarm(|n, a, _| Some(if n == "still" { say("never said").after("never") } else { does("still", a) })).await;
    f.start(job(vec![task("still")])).await.unwrap();
    let words = until_told(&f, "still", "You are back after an interruption").await;
    assert_eq!(words, 1);
    let (w, _) = f.ended().await;
    let t = row(&w, "still");
    assert_eq!((w.state, t.tried.len(), t.tried[0].fault), (WorkflowState::Done, 1, TaskFault::Silent), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_makes_the_same_call_again_and_again_is_stopped_and_told() {
    let calls = AtomicUsize::new(0);
    let f = swarm(move |n, _, _| {
        Some(match n {
            "loop" => match calls.fetch_add(1, Relaxed) {
                0..6 => bash("ls README.md"),
                // Its turn is cut here.
                6 => bash("ls README.md").after("never"),
                _ => finish("There is only a README."),
            },
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![TaskSpec { writes: Some(vec![]), ..task("loop") }])).await.unwrap();
    until_told(&f, "loop", "You made the same call 6 times").await;
    let (w, _) = f.ended().await;
    assert_eq!((w.state, row(&w, "loop").tried.len()), (WorkflowState::Done, 0), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_and_the_orchestrator_get_answers_and_the_task_stays_open() {
    let f = swarm(|n, a, _| {
        Some(match (n, a) {
            ("api", 0) => write("api.txt", "it breaks\n"),
            ("api", 1) => say("More in my next turn.").after("first"),
            // To the owner.
            ("api", 2) => finish("It is half done."),
            ("api", 3) => bash("printf 'it works\\n' > api.txt"),
            ("api", 4) => finish("Wrote api.txt."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![checked("api")])).await.unwrap();
    f.when("it works", |t| t.total() >= 2).await;
    let api = f.agent_of("api").await;
    // It waits behind the turn that runs.
    say_to(&f, api.room, "How far are you?").await;
    f.team.open("first");
    let (w, _) = f.ended().await;
    assert!(w.state == WorkflowState::Done && matches!(&row(&w, "api").state, TaskState::Done { summary } if summary == "Wrote api.txt."), "{w:#?}");
    let told: Vec<String> = history(&f, api.room).await.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect();
    assert_eq!(told.iter().filter(|t| t.starts_with("You answered the owner")).count(), 1, "{told:#?}");
    assert!(!history(&f, f.boss.room).await.iter().any(|m| m.text().contains("your helper")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_child_gets_the_answer_of_a_worker_whose_task_is_open() {
    let f = swarm(|n, a, _| {
        Some(match (n, a) {
            ("api", 0) => write("api.txt", "it works\n"),
            ("api", 1) => say("More in my next turn.").after("first"),
            ("api", 2) => finish("The port is 8080."),
            ("api", 3) => finish("Wrote api.txt."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![checked("api")])).await.unwrap();
    f.when("it works", |t| t.total() >= 2).await;
    let ask = f.tool("ask_child", json!({"agent": "@api", "text": "Which port does it use?", "wait": true, "timeout_s": 30}));
    let open = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        f.team.open("first");
    };
    let (o, ()) = tokio::join!(ask, open);
    assert!(!o.is_error && format!("{o:?}").contains("The port is 8080."), "{o:?}");
    let (w, _) = f.ended().await;
    assert!(w.state == WorkflowState::Done && matches!(&row(&w, "api").state, TaskState::Done { summary } if summary == "Wrote api.txt."), "{w:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posts_of_an_agent_wake_nobody_and_the_eleventh_is_refused() {
    let f = swarm(|n, a, _| {
        Some(match a {
            _ if n != "chatty" => say("ok"),
            a if a < 11 => call("post_message", json!({"channel": "boss", "text": format!("News {a}")})),
            11 => write("chatty.txt", "it works\n"),
            12 => finish("Said enough."),
            _ => say("ok"),
        })
    })
    .await;
    f.start(job(vec![task("chatty")])).await.unwrap();
    let (w, _) = f.ended().await;
    let results = f.team.results("chatty");
    assert_eq!(w.state, WorkflowState::Done, "{w:#?}");
    assert!(results[10].contains("You have posted 10 messages") && !results[9].contains("You have posted"), "{results:#?}");
    let news = history(&f, f.boss.room).await.iter().filter(|m| m.text().starts_with("News")).count();
    assert_eq!((news, f.team.turns("boss")), (10, 1), "only the report wakes the orchestrator");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_keeps_uncommitted_edits_on_the_branch() {
    let f = swarm(|n, a, _| Some(if n == "api" && a > 0 { say("never said").after("never") } else { does(n, a) })).await;
    f.start(job(vec![task("api")])).await.unwrap();
    f.when("it has written", |t| t.total() >= 2).await;
    f.c.call(Request::CancelWorkflow { id: f.workflow().await.id }).await.unwrap();
    f.ended().await;
    let names = f.workers().await;
    assert_eq!((f.on(&names[0], "api.txt").await.as_deref(), f.on("boss", "api.txt").await), (Some("it works\n"), None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_owner_always_allows_the_orchestrator_its_agents_may_too() {
    let f = swarm(|n, a, _| {
        Some(match (n, a) {
            ("api", 0) => bash("frobnicate-xyz --now; true"),
            ("api", a) => does(n, a - 1),
            _ => say("ok"),
        })
    })
    .await;
    f.c.call(Request::SetPermissionMode { agent: f.boss.id, mode: PermissionMode::WorkspaceWrite }).await.unwrap();
    // The orchestrator runs it once, and the owner allows it always.
    let run = f.tool("bash", json!({"command": "frobnicate-xyz --now; true"}));
    let allow = async {
        let started = std::time::Instant::now();
        loop {
            let Response::Permissions(p) = f.c.call(Request::ListPermissions { category: Some(f.cat) }).await.unwrap() else { panic!() };
            if let Some(p) = p.first() {
                f.c.call(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Agent, reason: None }).await.unwrap();
                return;
            }
            assert!(started.elapsed() < WAIT, "nobody asked");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::join!(run, allow);
    f.start(job(vec![task("api")])).await.unwrap();
    let (w, _) = f.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{w:#?}");
    let Response::Permissions(left) = f.c.call(Request::ListPermissions { category: Some(f.cat) }).await.unwrap() else { panic!() };
    assert!(left.is_empty(), "its agent asked again: {left:?}");
}
