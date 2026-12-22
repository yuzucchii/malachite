//! The words of a workflow, on one that ran: groundwork, a build with a review, a list, a repair.

use super::*;
use mlc_protocol::workflow::faults::{TaskAsk, TaskTry};
use mlc_protocol::workflow::review::{self, Answer, Finding, Limits, Severity, Verdict};
use mlc_protocol::workflow::steer;
use mlc_protocol::*;
use std::collections::HashMap;

const PROOF: &str = "curl -d '' localhost/api prints 500; src/api.rs:88 unwraps the body";

struct World {
    spec: WorkflowSpec,
    st: WorkflowStatus,
    ledger: Ledger,
    said: HashMap<String, String>,
}

fn task(name: &str, writes: Option<&[&str]>) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        goal: format!("The part {name} of the reports page works."),
        task: format!("In web/{name}.ts write the part {name} with the signatures of core/csv.ts, follow web/list.ts for the style, and leave web/index.ts alone."),
        acceptance: format!("`npm test -- {name}` passes with a new test for an empty file."),
        writes: writes.map(|w| w.iter().map(|s| s.to_string()).collect()),
        effort: Some("high".into()),
        ..Default::default()
    }
}

fn phase(name: &str, tasks: Vec<TaskSpec>) -> PhaseSpec { PhaseSpec { name: name.into(), goal: format!("Everything of {name} is done."), tasks, ..Default::default() } }

fn world(phases: Vec<PhaseSpec>) -> World {
    let spec = WorkflowSpec {
        name: "csv-reports".into(),
        goal: "Reports can be imported and exported as CSV.".into(),
        requirements: vec!["Add CSV import and export to the reports page.".into(), "Show what went wrong in a file.".into()],
        context: "Types are in core/, routes in api/. `npm test` passes today. No new dependency.".into(),
        phases,
        on_failure: OnFailure::Ask,
        ..Default::default()
    };
    spec.validate().unwrap_or_else(|e| panic!("{e}"));
    let spec = spec.expand();
    let st = WorkflowStatus::from_spec("wf_01TEST".into(), CategoryId::new(), None, &spec, 1_000);
    World { ledger: Ledger::new(&spec.requirements), spec, st, said: HashMap::new() }
}

/// Groundwork, then two builders whose phase has a review, then a phase nobody wrote yet.
fn csv() -> World {
    let build = PhaseSpec { review: Some(ReviewSpec::default()), ..phase("build", vec![TaskSpec { check: Some("npm test -- import".into()), ..task("import", Some(&["web/import.ts", "api/import.ts"])) }, task("export", None)]) };
    world(vec![phase("groundwork", vec![task("format", Some(&["core/csv.ts"]))]), build, phase("integrate", vec![])])
}

impl World {
    fn done(&mut self, t: &str, said: &str) {
        self.said.insert(t.into(), said.into());
        let row = self.st.task_mut(t).unwrap_or_else(|| panic!("no task {t}"));
        row.agent = Some(AgentId::new());
        row.state = TaskState::Done { summary: clip(said, 300) };
        row.finished_ms = Some(60_000);
        graph::settle(&self.spec, &mut self.st);
    }

    fn view<T>(&self, f: impl FnOnce(&View) -> T) -> T {
        let agent = |t: &str| self.st.task(t).and_then(|r| r.agent).map(|_| if t == "import" { "import-2".to_string() } else { t.to_string() });
        let report = |t: &str| self.said.get(t).cloned();
        f(&View { orchestrator: "atlas", spec: &self.spec, status: &self.st, ledger: &self.ledger, agent: &agent, report: &report })
    }

    fn brief(&self, t: &str) -> String { self.view(|v| v.brief(t, false)).unwrap_or_else(|| panic!("no task {t}")) }

    /// The agent of `import` reported and fresh agents look at it.
    fn looked_at(&mut self) {
        self.done("format", "csv.ts reads and writes: `parse(text): Row[]`, `print(rows): string`.\nI ran `npm test -- csv`: 14 passed.");
        self.said.insert("import".into(), "Import works from the page.\nI ran `npm test -- import`: 9 passed.".into());
        let row = self.st.task_mut("import").unwrap();
        row.agent = Some(AgentId::new());
        row.state = TaskState::Running;
        row.step = TaskStep::Review;
        row.check = Some(TaskCheck { passed: true, tail: String::new(), ms: 5 });
        self.step();
    }

    fn step(&mut self) { review::step(&mut self.spec, &mut self.st, &mut self.ledger, &mut Limits { rounds: 3, agents: 50 }); }

    fn report(&mut self, t: &str, r: TaskReport) {
        let spec = self.spec.task(t).unwrap().clone();
        self.ledger.report(&spec, &r);
        if spec.role.looks() {
            self.done(t, &r.summary);
        } else {
            self.st.task_mut(t).unwrap().step = TaskStep::Review;
        }
        self.step();
    }
}

fn found(title: &str, place: &str) -> Finding { Finding { title: title.into(), place: place.into(), evidence: PROOF.into(), severity: Severity::Blocker } }

fn says(id: &str, status: Verdict) -> Answer { Answer { id: id.into(), status, evidence: PROOF.into() } }

fn has(text: &str, needles: &[&str]) {
    for n in needles {
        assert!(text.contains(n), "{n:?} is missing in:\n{text}");
    }
}

// ───────────────────────────────── agents ─────────────────────────────────

#[test]
fn a_worker_is_told_everything_it_cannot_ask() {
    let mut w = csv();
    w.done("format", "csv.ts reads and writes: `parse(text): Row[]`, `print(rows): string`.\nI ran `npm test -- csv`: 14 passed.");
    let b = w.brief("import");
    assert!(b.starts_with("Task from @atlas (workflow \"csv-reports\", phase 2/3 \"build\", task \"import\").\n\n## What the owner asked for (your task is one part of it)\nR1. Add CSV import"), "{b}");
    has(&b, &[
        "## What every agent of this workflow knows\nTypes are in core/",
        "## Your task\nGoal: The part import",
        "Done when: `npm test -- import` passes",
        "Malachite runs `npm test -- import` in your working copy: only exit code 0 counts as done",
        "tries to prove your work wrong",
        "Change only: `web/import.ts`, `api/import.ts`.",
        "## What was done before you\nClaims, not facts",
        "- format: csv.ts reads and writes: `parse(text): Row[]`, `print(rows): string`.\nI ran `npm test -- csv`: 14 passed.",
        "made from @atlas's branch",
        "\"FAILED:\"",
        "`replan` in finish_task is only for this",
    ]);
    for no in ["You take this task over", "`items`", "{{", "@@", "## \n"] {
        assert!(!b.contains(no), "{no:?} in:\n{b}");
    }
    // A file nobody else gets is named.
    w.st.task_mut("format").unwrap().changed = Some(TaskChange { files: 1, unrecorded: vec!["dist/csv.js".into()], ..Default::default() });
    has(&w.brief("export"), &["14 passed. (You do not have `dist/csv.js`: the project ignores it, so it was not committed.)"]);
    // Not said whose files are whose, and nothing before it.
    let b = w.brief("export");
    has(&b, &["change only what your task names"]);
    assert!(!b.contains("Malachite runs"));
    let b = w.brief("format");
    assert!(!b.contains("What was done before you") && !b.contains("prove your work wrong"), "{b}");
    assert!(w.view(|v| v.brief("nobody", false)).is_none());
}

#[test]
fn a_second_agent_is_told_why_there_is_one() {
    let mut w = csv();
    w.done("format", "Done.");
    w.st.task_mut("import").unwrap().tried = vec![TaskTry::new(AgentId::new(), TaskFault::CheckFailed, "`npm test -- import` fails: quotes in a field are cut", None, 1)];
    has(&w.brief("import"), &["## You take this task over\nThe agent before you reported done, but its check fails: `npm test -- import` fails: quotes in a field are cut\nIts work is not in your copy."]);
    has(&w.view(|v| v.brief("import", true)).unwrap(), &["What it did is on your branch. Read it first"]);
    assert!(!w.brief("import").contains("What was proved"));
    // What fresh agents proved about the work of the first one goes along.
    let mut w = csv();
    w.looked_at();
    w.report("check-import", TaskReport { findings: Some(vec![found("Quotes are cut", "web/import.ts:40")]), ..TaskReport::of_summary("One thing.") });
    has(&w.view(|v| v.brief("import", true)).unwrap(), &["## What was proved about the work before yours\n- F1 [blocker] web/import.ts:40: Quotes are cut", "Answer each of F1 in `answers` of finish_task."]);
}

#[test]
fn many_reports_are_one_line_each_failures_first() {
    let mut wide = task("page", Some(&[]));
    wide.each = (0..34).map(|i| format!("web/p{i}.ts")).collect();
    let mut w = world(vec![phase("read", vec![wide]), phase("sum", vec![task("sum", None)])]);
    let names: Vec<String> = w.spec.phases[0].tasks.iter().map(|t| t.name.clone()).collect();
    for n in &names {
        w.done(n, &format!("{n} has 3 calls.\nAnd many more lines nobody needs here."));
    }
    let row = w.st.task_mut(&names[20]).unwrap();
    row.state = TaskState::Failed { error: "the file is empty".into() };
    let b = w.brief("sum");
    has(&b, &["One line each (34 agents).", "thread = the agent's name.\n- page-p20 FAILED: the file is empty\n- page-p0: page-p0 has 3 calls.\n"]);
    assert!(!b.contains("nobody needs") && b.len() < 12_000, "{}", b.len());
    has(&w.brief("page-p3"), &["You only report: try what you need in your own copy, none of it is merged.", "In web/page.ts"]);
}

#[test]
fn an_agent_of_a_list_knows_who_found_its_part() {
    let look = TaskSpec { writes: Some(vec![]), ..task("attack", None) };
    let fix = TaskSpec { each_from: Some("attack".into()), task: "Repair this: {item}. Add a test that fails without your repair, and change nothing else in the file.".into(), ..task("fix", None) };
    let mut w = world(vec![phase("find", vec![look]), phase("repair", vec![fix])]);
    has(&w.brief("attack"), &["Your report feeds other agents, one per entry of `items`"]);
    w.done("attack", "Two things are broken.\nBoth in the import.");
    graph::count_out(&mut w.spec, &mut w.st, "fix", &[("attack".into(), "quotes are cut".into())], 9);
    let b = w.brief("fix-quotes-are-cut");
    has(&b, &["Repair this: quotes are cut.", "Your part was reported by @attack, an agent like you: a claim, not an order. Its whole report:\nTwo things are broken.\nBoth in the import."]);
}

#[test]
fn who_looks_at_a_task_gets_the_task_and_not_its_reasons() {
    let mut w = csv();
    w.looked_at();
    let b = w.brief("check-import");
    has(&b, &[
        "task \"check-import\").",
        "## The work you look at\n@import-2 did this task and says it is done.\nGoal: The part import",
        "What it says (claims):\nImport works from the page.",
        "Others do these at the same time, so what is missing of them is no defect here: export.",
        "## Your angle\nUse it for real",
        "`WORKFLOW_CHANGES.diff` at its top",
        "never merged",
        "No evidence, no finding",
    ]);
    assert!(!b.contains("Raised before") && !b.contains("replan") && !b.contains("cannot start agents"), "{b}");

    // It proves something; the worker gets it, answers, and the next one is told both sides.
    w.report("check-import", TaskReport { findings: Some(vec![found("Quotes are cut", "web/import.ts:40")]), ..TaskReport::of_summary("One thing.") });
    let s = w.view(|v| v.send_back("import"));
    has(&s, &["your work on \"import\" wrong. This stands:\n- F1 [blocker] web/import.ts:40: Quotes are cut\n  Evidence: curl", "one entry in `answers` for each of F1."]);
    assert!(!s.contains("another agent confirmed it"));
    w.report("import", TaskReport { answers: vec![says("F1", Verdict::Refuted)], ..TaskReport::of_summary("It is not real.") });
    let b = w.brief("check-import-2");
    has(&b, &["This is look 2 of at most 3", "## Raised before\nRule on each by your own evidence", "- F1 [blocker] web/import.ts:40: Quotes are cut", "Its author says: not real. curl"]);
    w.report("check-import-2", TaskReport { findings: Some(vec![]), answers: vec![says("F1", Verdict::Open)], ..TaskReport::of_summary("Still there.") });
    has(&w.view(|v| v.send_back("import")), &["You said that it is not real, and another agent confirmed it: fix it."]);
}

#[test]
fn who_looks_at_the_result_and_who_repairs_it() {
    let mut w = world(vec![phase("build", vec![task("import", None), task("export", None)])]);
    for t in ["import", "export"] {
        w.done(t, &format!("The {t} works.\nLong details."));
        w.st.task_mut(t).unwrap().changed = Some(TaskChange { files: 2, added: 90, removed: 3, ..Default::default() });
    }
    let mut limits = Limits { rounds: 3, agents: 50 };
    assert!(review::close(&mut w.spec, &mut w.st, &mut w.ledger, &mut limits));
    let b = w.brief("use-the-result-the-way");
    has(&b, &["## What was built\nGoal: Reports can be imported", "- import: The import works.\n- export: The export works.\nThese are claims.", "## Your angle\nUse the result the way the owner will", "is everything this workflow changed"]);
    let c = w.brief("as-asked");
    has(&c, &["You hold the result against the owner's words", "## The requirements to rule on\n- R1: Add CSV import and export to the reports page.\n- R2: Show what went wrong in a file."]);
    assert!(!c.contains("What the owner asked for") && !c.contains("Rule on each by your own evidence"), "said once: {c}");

    for (t, r) in [
        ("use-the-result-the-way", TaskReport { findings: Some(vec![found("The button does nothing", "web/import.ts:4")]), ..TaskReport::of_summary("x") }),
        ("break-it-malformed-empty", TaskReport { findings: Some(vec![]), ..TaskReport::of_summary("x") }),
        ("as-asked", TaskReport { findings: Some(vec![]), answers: vec![says("R1", Verdict::Fixed), says("R2", Verdict::Open)], ..TaskReport::of_summary("x") }),
    ] {
        w.report(t, r);
    }
    assert!(review::close(&mut w.spec, &mut w.st, &mut w.ledger, &mut limits));
    let f = w.brief("fix-import");
    has(&f, &["## What you repair\nAgents that attacked the finished result proved this:\n- F1 [blocker] web/import.ts:4: The button does nothing", "Change only `web/import.ts` and their tests", "one entry for each of F1.", "made from @atlas's branch"]);
    has(&w.brief("fix-r2"), &["- R2: Show what went wrong in a file.\n  Shown not to be met: curl"]);
    for t in ["fix-import", "fix-r2"] {
        let ids: Vec<Answer> = w.ledger.given(t).iter().map(|i| says(&i.id, Verdict::Fixed)).collect();
        let spec = w.spec.task(t).unwrap().clone();
        w.ledger.report(&spec, &TaskReport { answers: ids, ..TaskReport::of_summary("Fixed.") });
        w.done(t, "Fixed.");
    }
    assert!(review::close(&mut w.spec, &mut w.st, &mut w.ledger, &mut limits));
    has(&w.brief("break-it-malformed-empty-2"), &["## Known already, do not report it again\n- F1 (said to be fixed): The button does nothing [web/import.ts:4]"]);
}

#[test]
fn the_short_messages_say_what_to_do_next() {
    has(&check_failed("npm test", 1, "9 passed, 1 failed", 1, 2), &["`npm test` fails", "exit code 1, repair 1 of 2", "9 passed, 1 failed", "not the check"]);
    has(&looped("bash {\"command\": \"cargo test\"}", 6), &["the same call 6 times", "cargo test", "try something else"]);
    let c = conflict("mg_1", &[("src/a.rs".into(), "@api: \"add the route\"".into()), ("Cargo.lock".into(), String::new())]);
    has(&c, &["in 2 files:\n- `src/a.rs` (@api: \"add the route\")\n- `Cargo.lock`", "(merge `mg_1`)", "finish_merge", "finish_task again"]);
    for m in [CONTINUE, NUDGE, GO_ON, NO_CHANGE] {
        assert!(m.contains("finish_task"), "{m}");
    }
    assert!(POSTS_OVER.contains(&MAX_POSTS.to_string()));
}

// ───────────────────────────────── the orchestrator ─────────────────────────────────

#[test]
fn a_question_has_what_the_answer_needs() {
    let mut w = csv();
    w.done("format", "csv.ts reads and writes.\nMore.");
    w.done("export", "Export works.");
    let row = w.st.task_mut("export").unwrap();
    row.changed = Some(TaskChange { files: 3, added: 212, removed: 8, outside: vec!["package.json".into()], ..Default::default() });
    row.review = Some(TaskReview { look: 1, rounds: 3, open: 0, state: ReviewState::Passed });
    row.replan = Some("The page has two routers: the other tasks change the dead one.".into());
    w.st.task_mut("import").unwrap().agent = Some(AgentId::new());
    w.st.task_mut("import").unwrap().tried = vec![TaskTry::new(AgentId::new(), TaskFault::CheckFailed, "fails", None, 1)];
    w.st.task_mut("import").unwrap().check = Some(TaskCheck { passed: false, tail: "FAIL web/import.test.ts\n  quotes are cut".into(), ms: 3 });
    steer::ask(&mut w.st, "import", TaskFault::CheckFailed, "`npm test -- import` fails after two repairs", false, 70_000);
    graph::settle(&w.spec, &mut w.st);
    w.st.spend = WorkflowSpend { agents: 5, tokens: 9, micro_usd: 3_100_000, estimated: true };
    let q = Questions::of(&w.spec, &w.st);
    let m = w.view(|v| v.ask(&q, 0, 1_100_000));
    assert!(m.starts_with("Your workflow \"csv-reports\" (wf_01TEST) needs you: 1 task needs a decision; 1 agent found that the plan has to change. Nothing runs until you answer.\nGoal: Reports can be"), "{m}");
    has(&m, &[
        "2 of 3 tasks done, 5 agents, 18m 19s, $3.10 (est.).",
        "To decide:\n- import (@import-2, 2nd agent) reported done, but its check fails: `npm test -- import` fails after two repairs\n  Its check printed: FAIL web/import.test.ts quotes are cut",
        "The plan has to change, says @export: The page has two routers",
        "Done since you last heard:",
        "- export (@export; 3 files, +212 -8; also changed `package.json` outside its task; held against fresh agents): Export works.",
        "Still planned:\n- Phase 3 \"integrate\": Everything of integrate is done. (no tasks yet)",
        "answer with steer_workflow:\n- `decide`:",
        "- `phases`, only when the plan has to change",
    ]);
    // What it heard before is not said again.
    assert!(!w.view(|v| v.ask(&q, 65_000, 1_100_000)).contains("Done since"));
    // The next phase is to be written.
    let mut w = csv();
    w.spec.phases.remove(1);
    graph::follow(&w.spec, &mut w.st);
    w.done("format", "Done.");
    let q = Questions::of(&w.spec, &w.st);
    let m = w.view(|v| v.ask(&q, 0, 90_000));
    has(&m, &["needs you: phase 2 \"integrate\" has no tasks yet. Nothing runs until you answer.", "Phase \"integrate\" needs its tasks now: write them from what you learned.", "- format (@format; NOT checked): Done."]);
    assert!(!m.contains("`decide`"), "{m}");
}

#[test]
fn a_reminder_is_short_and_says_how_to_answer() {
    let mut w = csv();
    w.done("format", "csv.ts reads and writes.");
    w.done("export", "Export works.");
    steer::ask(&mut w.st, "import", TaskFault::CheckFailed, "`npm test -- import` fails after two repairs", false, 70_000);
    let q = Questions::of(&w.spec, &w.st);
    let m = w.view(|v| v.remind(&q, false));
    assert!(m.starts_with("Your workflow \"csv-reports\" (wf_01TEST) still waits for your answer: 1 task needs a decision. What happened is in the message before."), "{m}");
    has(&m, &["steer_workflow:\n- `decide`: `retry`, `accept` or `skip` for each of `import`.", "ask the owner and say what you would do."]);
    assert!(!m.contains("`phases`") && !m.contains("last reminder") && !m.contains("Its check printed"), "{m}");
    // A phase to write, and only a plan that was called wrong.
    let m = w.view(|v| v.remind(&Questions { plan: Some(2), ..Default::default() }, true));
    has(&m, &["phase 3 \"integrate\" has no tasks yet", "phase \"integrate\" with its tasks ([] when nothing more should)", "after it the owner is asked"]);
    assert!(!m.contains("`decide`"), "{m}");
    has(&w.view(|v| v.remind(&Questions { replan: vec!["export".into()], ..Default::default() }, false)), &["a call with nothing in it when it can stay as it is"]);
}

#[test]
fn many_that_fail_alike_are_one_question() {
    let mut w = world(vec![phase("build", (0..5).map(|i| task(&format!("p{i}"), None)).collect())]);
    for i in 0..5 {
        w.st.task_mut(&format!("p{i}")).unwrap().agent = Some(AgentId::new());
        steer::ask(&mut w.st, &format!("p{i}"), TaskFault::CheckFailed, "`npm test` fails: cannot find module csv", false, 9);
    }
    let q = Questions::of(&w.spec, &w.st);
    has(&w.view(|v| v.ask(&q, 0, 10)), &["5 tasks need a decision", "5 tasks failed the same way (p0, p1, p2, p3, p4): `npm test` fails: cannot find module csv\nLook for the ONE cause first"]);
}

fn closing<'a>() -> Closing<'a> { Closing { pragma: true, ..Default::default() } }

#[test]
fn the_report_says_first_what_is_open_and_never_calls_a_claim_checked() {
    let mut w = csv();
    w.looked_at();
    w.report("check-import", TaskReport { findings: Some(vec![found("Quotes are cut", "web/import.ts:40")]), ..TaskReport::of_summary("One thing.") });
    w.done("import", "Import works.\nDetails.");
    w.st.task_mut("import").unwrap().changed = Some(TaskChange { files: 1, added: 5, removed: 0, ..Default::default() });
    w.done("export", "Export works.");
    w.st.task_mut("export").unwrap().changed = Some(TaskChange { unrecorded: vec!["dist/out.csv".into()], ..Default::default() });
    w.spec.phases.pop();
    graph::follow(&w.spec, &mut w.st);
    w.ledger.items[0].state = FindingState::Fixed;
    w.ledger.items[1].ruled = true;
    w.ledger.items[1].evidence = "A broken file says only \"error\".".into();
    w.ledger.show(&mut w.st);
    w.st.state = WorkflowState::Done;
    w.st.finished_ms = Some(861_000);
    let m = w.view(|v| v.closing(&closing()));
    assert!(m.starts_with("Workflow \"csv-reports\" (wf_01TEST) is done, but 2 proven defects are still OPEN: 3 of 3 tasks done, 0 agents, 14m 20s.\nAgents that did none of the work proved 1 defect: 0 fixed, 0 not real, 1 open.\nOPEN (confirm"), "{m}");
    has(&m, &[
        "- F1 [blocker] web/import.ts:40: Quotes are cut\n  Evidence: curl",
        "  Task: import.",
        "The owner's requirements: 1 of 2 shown to be met.\n- R2 NOT met: \"Show what went wrong in a file.\". A broken file says only \"error\".",
        "Phase 2 \"build\": done",
        "- import (@import-2; 1 file, +5 -0; `npm test -- import` passes): Import works.",
        "- export (@export; changed nothing; wrote `dist/out.csv`, which the project ignores: on no branch, only in its working copy; NOT checked): Export works.",
        "No fresh agent has looked at the whole result",
    ]);
    assert!(!m.contains("check-import"), "who looked is not a result: {m}");
}

#[test]
fn how_it_ended_decides_what_comes_next() {
    let mut w = world(vec![phase("one", vec![task("a", None), task("b", None)]), phase("two", vec![task("c", None)])]);
    w.done("a", "Done.");
    let row = w.st.task_mut("b").unwrap();
    row.agent = Some(AgentId::new());
    row.state = TaskState::Failed { error: "it broke".into() };
    w.st.phases[0].state = PhaseState::Failed;
    w.st.task_mut("c").unwrap().state = TaskState::Skipped;
    w.st.state = WorkflowState::Failed;
    let left = ["agent/b-x1 (@b)".to_string()];
    let more = ["Merging @a still waits.".to_string()];
    let m = w.view(|v| v.closing(&Closing { unmerged: &left, more: &more, pragma: false, ..Default::default() }));
    has(&m, &[
        "failed in phase 1 \"one\":",
        "Phase 1 \"one\": failed\n- b (@b) FAILED: it broke\n- a (@a; NOT checked): Done.",
        "Phase 2 \"two\": not started\nMerging @a still waits.\nNot merged into your branch: agent/b-x1 (@b).",
        "Pragma is off now",
        "Decide what to do next",
    ]);
    w.st.state = WorkflowState::Cancelled;
    let m = w.view(|v| v.closing(&Closing { stopped: Some("by the owner"), by_owner: true, ..closing() }));
    has(&m, &["was cancelled by the owner:", "Phase 1 \"one\": stopped"]);
    assert!(m.ends_with("say in a few words what is there, and wait for the owner."), "{m}");
}

#[test]
fn a_report_of_two_hundred_agents_fits() {
    let mut wide = task("page", None);
    wide.each = (0..198).map(|i| format!("web/p{i}.ts")).collect();
    let mut w = world(vec![phase("read", vec![wide]), phase("sum", vec![task("sum", None)])]);
    let names: Vec<String> = w.spec.tasks().map(|t| t.name.clone()).collect();
    for n in &names {
        w.done(n, &"It is done, and here is how: ".repeat(60));
    }
    w.st.task_mut("page-p7").unwrap().state = TaskState::Failed { error: "no such file".into() };
    w.st.state = WorkflowState::Done;
    let m = w.view(|v| v.closing(&closing()));
    assert!(m.chars().count() <= 24_000, "{}", m.chars().count());
    has(&m, &["- page: 197 of 198 done\n- page-p7", "FAILED: no such file", "Now judge it yourself"]);
    assert!(m.find("page-p7").unwrap() < m.find("page-p0 ").unwrap(), "what failed comes first");
}

/// `cargo test -p mlc-agent swarm::tests::print_the_words -- --ignored --nocapture` shows what agents read.
#[test]
#[ignore]
fn print_the_words() {
    let mut w = csv();
    w.looked_at();
    println!("{}\n\n=================\n\n{}", w.brief("import"), w.brief("check-import"));
    w.report("check-import", TaskReport { findings: Some(vec![found("Quotes are cut", "web/import.ts:40")]), ..TaskReport::of_summary("One thing.") });
    println!("\n\n=================\n\n{}", w.view(|v| v.send_back("import")));
    w.st.task_mut("import").unwrap().ask = Some(TaskAsk { fault: TaskFault::Refuted, why: "2 findings stand after 3 looks".into(), owner: false, since_ms: 1 });
    w.done("export", "Export works.\nI ran it.");
    let q = Questions::of(&w.spec, &w.st);
    println!("\n\n=================\n\n{}", w.view(|v| v.ask(&q, 0, 900_000)));
    w.st.state = WorkflowState::Done;
    w.st.task_mut("import").unwrap().ask = None;
    w.st.task_mut("import").unwrap().state = TaskState::Done { summary: "Import works.".into() };
    println!("\n\n=================\n\n{}", w.view(|v| v.closing(&closing())));
}
