//! Reports, the ledger, and the rounds of a review.

use super::super::graph::{settle, verdict};
use super::super::review::*;
use super::super::*;
use super::{phase, plan, strings, task};

struct Run {
    spec: WorkflowSpec,
    st: WorkflowStatus,
    ledger: Ledger,
    limits: Limits,
}

const PROOF: &str = "curl -d '' localhost/api prints 500, src/api.rs:88 unwraps the body";

fn run(spec: WorkflowSpec) -> Run {
    spec.validate().unwrap_or_else(|e| panic!("{e}"));
    let spec = spec.expand();
    let st = WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &spec, 1);
    Run { ledger: Ledger::new(&spec.requirements), spec, st, limits: Limits { rounds: 3, agents: 50 } }
}

/// One task `api` in a phase with a review.
fn reviewed(angles: &[&str]) -> Run {
    let build = PhaseSpec { review: Some(ReviewSpec { angles: strings(angles), ..Default::default() }), ..phase("build", vec![task("api", "api")]) };
    run(WorkflowSpec { on_failure: OnFailure::Ask, ..plan(vec![build]) })
}

fn found(title: &str, place: &str) -> Finding { Finding { title: title.into(), place: place.into(), evidence: PROOF.into(), severity: Severity::Blocker } }

fn says(id: &str, status: Verdict) -> Answer { Answer { id: id.into(), status, evidence: PROOF.into() } }

impl Run {
    /// The agent of a task reports; what looks is done with that, what works goes to its review.
    fn reports(&mut self, name: &str, r: TaskReport) -> Vec<Effect> {
        let t = self.spec.task(name).unwrap_or_else(|| panic!("no task {name}")).clone();
        TaskForm::of(&self.spec, &t).check(&self.ledger.given(name), &r).unwrap_or_else(|e| panic!("{name}: {e}"));
        self.ledger.report(&t, &r);
        let step_to = after_check(&self.spec, &self.st, name, self.limits.rounds);
        let row = self.st.task_mut(name).unwrap();
        if t.role == TaskRole::Worker && step_to == TaskStep::Review {
            row.state = TaskState::Running;
            row.step = TaskStep::Review;
        } else {
            row.state = TaskState::Done { summary: r.summary.clone() };
            if t.role != TaskRole::Checker && t.role != TaskRole::Reviewer {
                row.changed = Some(TaskChange { files: 1, ..Default::default() });
            }
        }
        self.step()
    }

    fn step(&mut self) -> Vec<Effect> {
        let out = step(&mut self.spec, &mut self.st, &mut self.ledger, &mut self.limits);
        settle(&self.spec, &mut self.st);
        out
    }

    fn works(&mut self, name: &str, answers: Vec<Answer>) -> Vec<Effect> { self.reports(name, TaskReport { answers, ..TaskReport::of_summary("The route works, its tests pass.") }) }

    fn looks(&mut self, name: &str, findings: Vec<Finding>, answers: Vec<Answer>) -> Vec<Effect> {
        self.reports(name, TaskReport { findings: Some(findings), answers, ..TaskReport::of_summary("I ran the acceptance and hostile input.") })
    }

    /// Its work lands (or its row ends some other way).
    fn lands(&mut self, name: &str) {
        let row = self.st.task_mut(name).unwrap();
        assert_eq!((&row.state, row.step), (&TaskState::Running, TaskStep::Merge), "{name}");
        row.state = TaskState::Done { summary: "done".into() };
        row.changed = Some(TaskChange { files: 2, ..Default::default() });
        settle(&self.spec, &mut self.st);
    }

    fn close(&mut self) -> bool {
        let more = close(&mut self.spec, &mut self.st, &mut self.ledger, &mut self.limits);
        settle(&self.spec, &mut self.st);
        more
    }

    fn row(&self, name: &str) -> &TaskStatus { self.st.task(name).unwrap() }

    fn last(&self) -> Vec<&str> { self.spec.phases.last().unwrap().tasks.iter().map(|t| t.name.as_str()).collect() }

    fn state(&self, id: &str) -> FindingState { self.ledger.item(id).unwrap().state }

    fn review(&self, name: &str) -> &TaskReview { self.row(name).review.as_ref().unwrap() }
}

// ───────────────────────────────── one task ─────────────────────────────────

#[test]
fn a_task_that_holds_passes_after_one_look() {
    let mut r = reviewed(&[]);
    assert!(r.works("api", vec![]).is_empty());
    assert_eq!(r.spec.phases[0].tasks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["api", "check-api"]);
    let c = r.spec.task("check-api").unwrap();
    assert_eq!((c.role, c.of.as_deref(), c.item.as_deref(), c.effort.as_deref()), (TaskRole::Checker, Some("api"), Some(TASK_ANGLE), Some("xhigh")));
    assert!(c.reports_only(), "its own copy is never merged");
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["check-api"], "it looks before anything else starts");
    assert_eq!((r.review("api").state, r.row("api").note.as_deref()), (ReviewState::Looking, Some("fresh agents look at it (1 of at most 3)")));
    assert!(r.step().is_empty() && r.spec.task_count() == 2, "asking again adds nobody");
    assert_eq!(r.st.progress(), (0, 1));
    r.looks("check-api", vec![], vec![]);
    assert_eq!((r.review("api").state, r.row("api").step, r.limits.agents), (ReviewState::Passed, TaskStep::Merge, 49));
    assert_eq!(after_check(&r.spec, &r.st, "api", 3), TaskStep::Merge, "a repaired merge is not reviewed again");
    r.lands("api");
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
}

#[test]
fn what_is_proved_goes_back_and_a_fresh_agent_rules() {
    let mut r = reviewed(&["Break it with malformed input.", "Hold it against the task, line by line."]);
    r.works("api", vec![]);
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["check-api", "check-api-2"]);
    assert!(r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88"), Finding { severity: Severity::Minor, ..found("The error text has a typo", "src/api.rs:90") }], vec![]).is_empty(), "the others still look");
    let sent = r.looks("check-api-2", vec![], vec![]);
    assert_eq!(sent, [Effect::SendBack { task: "api".into(), ids: vec!["F1".into(), "F2".into()] }]);
    assert_eq!((r.row("api").step, r.review("api")), (TaskStep::Work, &TaskReview { look: 2, rounds: 3, open: 1, state: ReviewState::Fixing }));
    assert_eq!(r.st.findings.iter().map(|f| (f.id.as_str(), f.place.as_str(), f.severity)).collect::<Vec<_>>(), [("F1", "src/api.rs:88", Severity::Blocker), ("F2", "src/api.rs:90", Severity::Minor)]);

    // Its agent has to answer each one, and its word does not settle it.
    let form = TaskForm::of(&r.spec, r.spec.task("api").unwrap());
    let e = form.check(&r.ledger.given("api"), &TaskReport { answers: vec![says("F1", Verdict::Fixed)], ..TaskReport::of_summary("Fixed.") }).unwrap_err();
    assert!(e.contains("you were given F1, F2 and did not answer F2"), "{e}");
    r.works("api", vec![says("F1", Verdict::Fixed), says("F2", Verdict::Refuted)]);
    assert_eq!((r.state("F1"), r.state("F2")), (FindingState::Claimed, FindingState::Claimed));
    // Only the angle that found something looks again.
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["check-api-3"]);
    assert_eq!(r.spec.task("check-api-3").unwrap().item.as_deref(), Some("Break it with malformed input."));
    assert_eq!(r.ledger.given("check-api-3").iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["F1", "F2"]);
    assert!(r.looks("check-api-3", vec![], vec![says("F1", Verdict::Fixed), says("F2", Verdict::Refuted)]).is_empty());
    assert_eq!((r.state("F1"), r.state("F2"), r.review("api").state), (FindingState::Fixed, FindingState::Refuted, ReviewState::Passed));
}

#[test]
fn a_refutation_that_did_not_hold_cannot_be_repeated() {
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    r.works("api", vec![says("F1", Verdict::Refuted)]);
    let sent = r.looks("check-api-2", vec![], vec![says("F1", Verdict::Open)]);
    assert!(matches!(&sent[..], [Effect::SendBack { .. }]));
    let i = r.ledger.item("F1").unwrap();
    assert_eq!((i.upheld, i.reopened, i.state), (true, 1, FindingState::Open));
    let form = TaskForm::of(&r.spec, r.spec.task("api").unwrap());
    let e = form.check(&r.ledger.given("api"), &TaskReport { answers: vec![says("F1", Verdict::Refuted)], ..TaskReport::of_summary("Not real.") }).unwrap_err();
    assert!(e.contains("you refuted it before") && e.contains("\"open\""), "{e}");
    // The third look is the last one: what stands then is somebody's decision.
    r.works("api", vec![says("F1", Verdict::Fixed)]);
    let sent = r.looks("check-api-3", vec![], vec![says("F1", Verdict::Open)]);
    assert_eq!(sent, [Effect::Stands { task: "api".into(), ids: vec!["F1".into()] }]);
    assert_eq!((r.review("api").state, r.review("api").open, r.ledger.item("F1").unwrap().reopened), (ReviewState::Open, 1, 2));
}

#[test]
fn a_look_that_fails_is_said_not_taken_for_a_yes() {
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.st.task_mut("check-api").unwrap().state = TaskState::Failed { error: "crashed twice".into() };
    r.step();
    assert_eq!((r.review("api").state, r.row("api").step), (ReviewState::Unchecked, TaskStep::Merge));
    // No agents left: the same, with a note.
    let mut r = reviewed(&[]);
    r.limits.agents = 0;
    r.works("api", vec![]);
    assert_eq!((r.review("api").state, r.row("api").step, r.spec.task_count()), (ReviewState::Unchecked, TaskStep::Merge, 1));
    assert!(r.st.notes[0].contains("as many agents as it may have"), "{:?}", r.st.notes);
    // The owner turned reviews off.
    let r = reviewed(&[]);
    assert_eq!(after_check(&r.spec, &r.st, "api", 0), TaskStep::Merge);
}

#[test]
fn a_new_agent_gets_new_looks_and_what_was_proved_before_is_asked_again() {
    use super::super::steer::{Act, Steer, TaskDecision, ask};
    let mut r = reviewed(&["Break it with malformed input.", "Hold it against the task, line by line."]);
    r.spec.phases[0].review.as_mut().unwrap().rounds = 1;
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    let sent = r.looks("check-api-2", vec![], vec![]);
    assert_eq!(sent, [Effect::Stands { task: "api".into(), ids: vec!["F1".into()] }], "one look: nobody repairs");
    ask(&mut r.st, "api", super::super::faults::TaskFault::Refuted, "1 finding stands", false, 5);
    let again = TaskDecision { task: "api".into(), act: Act::Retry, note: "Read the body with `body.as_deref()`.".into(), effort: None };
    Steer { tasks: vec![again], ..Default::default() }.apply(&mut r.spec, &mut r.st, "@atlas", 9).unwrap();
    assert!(r.row("api").review.is_none());
    r.works("api", vec![]);
    // The looks of the first agent's work are over: both angles look at the new one, and rule on what stood.
    assert_eq!((r.review("api").look, r.review("api").rounds), (2, 2));
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["check-api-3", "check-api-4"]);
    assert_eq!(r.ledger.given("check-api-3").len(), 1);
    r.looks("check-api-3", vec![], vec![says("F1", Verdict::Fixed)]);
    r.looks("check-api-4", vec![], vec![]);
    assert_eq!((r.review("api").state, r.row("api").step), (ReviewState::Passed, TaskStep::Merge));
}

#[test]
fn a_claim_nobody_looked_at_settles_nothing() {
    let fails = |r: &mut Run, n: &str| {
        r.st.task_mut(n).unwrap().state = TaskState::Failed { error: "crashed twice".into() };
        r.step()
    };
    let mut r = reviewed(&["Break it with malformed input.", "Hold it against the task, line by line."]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    r.looks("check-api-2", vec![found("The id is lost", "src/api.rs:9")], vec![]);
    r.works("api", vec![says("F1", Verdict::Fixed), says("F2", Verdict::Fixed)]);
    // One rules, the other one fails: what that one had to rule on is looked at again, and only that.
    r.looks("check-api-3", vec![], vec![says("F1", Verdict::Fixed)]);
    assert!(fails(&mut r, "check-api-4").is_empty());
    assert_eq!((r.review("api").look, r.review("api").state, r.row("api").step), (3, ReviewState::Looking, TaskStep::Review));
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["check-api-5"]);
    assert_eq!((r.spec.task("check-api-5").unwrap().item.as_deref(), r.ledger.given("check-api-5").len()), (Some("Hold it against the task, line by line."), 1));
    // The last look fails too: somebody decides. It is not merged on its author's word.
    assert_eq!(fails(&mut r, "check-api-5"), [Effect::Stands { task: "api".into(), ids: vec!["F2".into()] }]);
    assert_eq!((r.state("F2"), r.review("api").state), (FindingState::Claimed, ReviewState::Open));

    // The same when every agent of a look failed.
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    r.works("api", vec![says("F1", Verdict::Fixed)]);
    assert!(fails(&mut r, "check-api-2").is_empty());
    assert_eq!((r.row("api").step, r.review("api").state), (TaskStep::Review, ReviewState::Looking));
    r.looks("check-api-3", vec![], vec![says("F1", Verdict::Fixed)]);
    assert_eq!((r.row("api").step, r.review("api").state), (TaskStep::Merge, ReviewState::Passed));

    // And when the workflow may have no more agents.
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    r.limits.agents = 0;
    assert_eq!(r.works("api", vec![says("F1", Verdict::Fixed)]), [Effect::Stands { task: "api".into(), ids: vec!["F1".into()] }]);

    // Nothing was proved, and one of two could not look: it holds, and that is said.
    let mut r = reviewed(&["Break it with malformed input.", "Hold it against the task, line by line."]);
    r.works("api", vec![]);
    r.looks("check-api", vec![], vec![]);
    fails(&mut r, "check-api-2");
    assert_eq!(r.review("api").state, ReviewState::Passed);
    assert!(r.st.notes[0].starts_with("Not every look at a task was finished"), "{:?}", r.st.notes);
}

#[test]
fn what_one_task_is_told_says_nothing_about_another() {
    let build = PhaseSpec { review: Some(ReviewSpec::default()), ..phase("build", vec![task("api", "api"), task("ui", "ui")]) };
    let mut r = run(WorkflowSpec { on_failure: OnFailure::Ask, ..plan(vec![build]) });
    r.works("api", vec![]);
    r.works("ui", vec![]);
    let same = || vec![found("The tests fail", "cargo test")];
    assert!(matches!(&r.looks("check-api", same(), vec![])[..], [Effect::SendBack { task, .. }] if task == "api"));
    assert!(matches!(&r.looks("check-ui", same(), vec![])[..], [Effect::SendBack { task, .. }] if task == "ui"));
    assert_eq!(r.ledger.items.iter().map(|i| (i.id.as_str(), i.about.as_deref())).collect::<Vec<_>>(), [("F1", Some("api")), ("F2", Some("ui"))]);
}

#[test]
fn a_new_agent_starts_without_the_words_of_the_old_one() {
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    let (api, claims) = (r.spec.task("api").unwrap().clone(), |v| TaskReport { answers: vec![says("F1", v)], ..TaskReport::of_summary("Fixed.") });
    r.ledger.report(&api, &claims(Verdict::Fixed));
    assert_eq!((r.state("F1"), r.ledger.item("F1").unwrap().claimant.as_deref()), (FindingState::Claimed, Some("api")));
    // Its check fails: it reports again, and may say it again or say another thing.
    let form = TaskForm::of(&r.spec, &api);
    for again in [TaskReport::of_summary("Now the check passes."), claims(Verdict::Refuted)] {
        form.check_again(&r.ledger.given("api"), &r.ledger.answered_by("api"), &again).unwrap();
        r.ledger.report(&api, &again);
    }
    assert_eq!(r.ledger.item("F1").unwrap().claim.as_ref().unwrap().status, Verdict::Refuted);
    r.ledger.replaced(&api);
    let i = r.ledger.item("F1").unwrap();
    assert_eq!((i.state, &i.claim, &i.with), (FindingState::Open, &None, &None), "whoever looks next rules on it, and hears nothing of a repair");
    // Who repairs in the place of another has the same to repair.
    let mut r = built(&[]);
    r.close();
    r.looks("use-the-result-the-way", vec![found("An empty body returns 500", "src/api.rs:88"), found("The id is lost", "src/api.rs:9")], vec![]);
    r.looks("break-it-malformed-empty", vec![], vec![]);
    r.close();
    let fix = r.spec.task("fix-api").unwrap().clone();
    r.ledger.report(&fix, &TaskReport { answers: vec![says("F1", Verdict::Fixed), says("F2", Verdict::Open)], ..TaskReport::of_summary("Half of it.") });
    assert!(r.ledger.given("fix-api").is_empty());
    r.ledger.replaced(&fix);
    assert_eq!(r.ledger.given("fix-api").iter().map(|i| (i.id.as_str(), i.state, i.claim.is_none())).collect::<Vec<_>>(), [("F1", FindingState::Open, true), ("F2", FindingState::Open, true)]);
}

#[test]
fn work_that_is_left_out_has_no_defects_in_the_result() {
    use super::super::steer::{Act, Steer, TaskDecision};
    let build = PhaseSpec { review: Some(ReviewSpec::default()), ..phase("build", vec![task("api", "api"), task("ui", "ui")]) };
    let mut r = run(WorkflowSpec { on_failure: OnFailure::Ask, ..plan(vec![build]) });
    r.works("api", vec![]);
    r.works("ui", vec![]);
    r.looks("check-ui", vec![], vec![]);
    r.lands("ui");
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    r.works("api", vec![says("F1", Verdict::Fixed)]);
    // While the second look runs, the owner does without it: nobody looks on, nobody rules, nobody repairs.
    let skip = TaskDecision { task: "api".into(), act: Act::Skip, note: String::new(), effort: None };
    Steer { tasks: vec![skip], ..Default::default() }.apply(&mut r.spec, &mut r.st, "the owner", 9).unwrap();
    assert_eq!((&r.row("check-api-2").state, r.review("api").state), (&TaskState::Cancelled, ReviewState::Unchecked));
    r.step();
    assert_eq!((r.state("F1"), r.st.findings[0].state), (FindingState::LeftOut, FindingState::LeftOut));
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
    assert!(r.close());
    assert!(r.last().iter().all(|t| r.ledger.given(t).is_empty()), "nobody has to rule on it");
    // Somebody finds the same in the result: then it is one of the result.
    r.looks("use-the-result-the-way", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    assert_eq!((r.state("F1"), r.state("F2"), r.ledger.blockers(None).len()), (FindingState::LeftOut, FindingState::Open, 1));
}

// ───────────────────────────────── the report ─────────────────────────────────

#[test]
fn a_report_without_proof_is_refused_with_what_to_do() {
    let look = TaskForm { role: TaskRole::Checker, items: false };
    let err = |f: &TaskForm, r: TaskReport| f.check(&[], &r).unwrap_err();
    assert!(err(&look, TaskReport::of_summary("All good.")).contains("`findings` is missing"));
    let thin = TaskReport { findings: Some(vec![Finding { evidence: "I saw it".into(), ..found("It breaks", "x") }]), ..TaskReport::of_summary("Bad.") };
    assert!(err(&look, thin).contains("finding 1 (\"It breaks\"): show how you know"));
    let many = TaskReport { findings: Some(vec![found("x", "y"); 21]), ..TaskReport::of_summary("Bad.") };
    assert!(err(&look, many).contains("21 findings: report the 20 that matter most"));
    look.check(&[], &TaskReport { findings: Some(vec![]), ..TaskReport::of_summary("I ran it all and found nothing.") }).unwrap();
    let work = TaskForm::default();
    assert!(err(&work, TaskReport { answers: vec![says("F9", Verdict::Fixed)], ..TaskReport::of_summary("Done.") }).contains("given nothing to answer"));
    assert!(err(&work, TaskReport::default()).contains("`summary` is empty"));
    let lists = TaskForm { items: true, ..Default::default() };
    assert!(err(&lists, TaskReport::of_summary("Found some.")).contains("`items` is missing"));
    assert!(err(&lists, TaskReport { items: Some(vec!["a".into(), " ".into()]), ..TaskReport::of_summary("x") }).contains("one complete line per entry"));
    lists.check(&[], &TaskReport { items: Some(vec![]), ..TaskReport::of_summary("Nothing there.") }).unwrap();
    // Who cannot do it does not have to fill the form.
    let stuck = TaskReport::of_summary("Failed: the server does not build.");
    look.check(&[], &stuck).unwrap();
    assert_eq!(stuck.gave_up().as_deref(), Some("the server does not build."));
    assert_eq!((TaskReport::of_summary("It FAILED: once").gave_up(), TaskReport::of_summary("größer").gave_up()), (None, None));
    assert!(TaskReport::of_summary("FAILED:").gave_up().unwrap().contains("without a reason"));
}

#[test]
fn words_models_use_are_understood() {
    assert_eq!((Severity::read("Critical"), Severity::read(" nit"), Severity::read("spicy")), (Some(Severity::Blocker), Some(Severity::Minor), None));
    assert_eq!((Verdict::read("met"), Verdict::read("Not real"), Verdict::read("still open"), Verdict::read("maybe")), (Some(Verdict::Fixed), Some(Verdict::Refuted), Some(Verdict::Open), None));
}

// ───────────────────────────────── the whole result ─────────────────────────────────

fn built(requirements: &[&str]) -> Run {
    let mut r = run(WorkflowSpec { requirements: strings(requirements), on_failure: OnFailure::Ask, ..plan(vec![phase("build", vec![task("api", "api"), task("ui", "ui")])]) });
    r.works("api", vec![]);
    r.works("ui", vec![]);
    r
}

#[test]
fn the_result_is_attacked_repaired_and_attacked_again_until_nothing_is_left() {
    let mut r = built(&["Import CSV files.", "Show the errors."]);
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
    assert!(r.close());
    assert_eq!((r.st.phases[1].name.as_str(), r.last()), ("review", vec!["use-the-result-the-way", "break-it-malformed-empty", "as-asked"]));
    assert_eq!(graph::ready(&r.spec, &r.st, None).len(), 3);
    assert_eq!(verdict(&r.spec, &r.st), None);
    assert!(r.st.requirements.iter().all(|q| q.state == RequirementState::Unchecked));
    r.looks("use-the-result-the-way", vec![found("Import stops at a quote", "src/csv.rs:10"), found("The button does nothing", "web/import.ts:4 and `web/api.ts:9`")], vec![]);
    r.looks("break-it-malformed-empty", vec![found("An empty file crashes it", "src/csv.rs:31-40"), found("It is slow", "cargo bench"), Finding { severity: Severity::Minor, ..found("A typo", "web/api.ts:2") }], vec![]);
    r.looks("as-asked", vec![], vec![says("R1", Verdict::Fixed), says("R2", Verdict::Open)]);
    assert_eq!(r.st.requirements.iter().map(|q| q.state).collect::<Vec<_>>(), [RequirementState::Met, RequirementState::Open]);

    // Repairers share no file; an unmet requirement and what has no file are work of their own.
    assert!(r.close());
    let repair: Vec<(&str, Vec<&str>)> = r.spec.phases[2].tasks.iter().map(|t| (t.name.as_str(), r.ledger.given(&t.name).iter().map(|i| i.id.as_str()).collect())).collect();
    assert_eq!((r.st.phases[2].name.as_str(), repair), ("repair", vec![("fix-csv", vec!["F1", "F3"]), ("fix-api", vec!["F2", "F5"]), ("fix-f4", vec!["F4"]), ("fix-r2", vec!["R2"])]));
    assert_eq!(r.spec.task("fix-csv").unwrap().writes.as_deref().unwrap(), ["src/csv.rs"]);
    assert_eq!((r.spec.task("fix-csv").unwrap().effort.as_deref(), r.spec.task("fix-r2").unwrap().writes.as_ref()), (Some("high"), None));
    for (t, ids) in [("fix-csv", &["F1", "F3"][..]), ("fix-api", &["F2", "F5"]), ("fix-f4", &["F4"]), ("fix-r2", &["R2"])] {
        r.works(t, ids.iter().map(|i| says(i, Verdict::Fixed)).collect());
    }

    // New agents look again; the one for the requirements only gets what is not met yet.
    assert!(r.close());
    assert_eq!((r.st.phases[3].name.as_str(), r.last()), ("review-2", vec!["use-the-result-the-way-2", "break-it-malformed-empty-2", "as-asked-2"]));
    let given = |r: &Run, t: &str| r.ledger.given(t).iter().map(|i| i.id.clone()).collect::<Vec<_>>();
    assert_eq!((given(&r, "use-the-result-the-way-2"), given(&r, "break-it-malformed-empty-2"), given(&r, "as-asked-2")), (strings(&["F1", "F2"]), strings(&["F3", "F4", "F5"]), strings(&["R2"])));
    r.looks("use-the-result-the-way-2", vec![], vec![says("F1", Verdict::Fixed), says("F2", Verdict::Open)]);
    r.looks("break-it-malformed-empty-2", vec![], ["F3", "F4", "F5"].map(|i| says(i, Verdict::Fixed)).to_vec());
    r.looks("as-asked-2", vec![], vec![says("R2", Verdict::Fixed)]);
    assert!(r.close());
    assert_eq!((r.last(), r.spec.phases[4].tasks[0].effort.as_deref()), (vec!["fix-api-2"], Some("max")), "what came back gets more effort");
    r.works("fix-api-2", vec![says("F2", Verdict::Fixed)]);
    assert!(r.close());
    assert_eq!(r.last(), ["use-the-result-the-way-3", "break-it-malformed-empty-3"], "every requirement is met: nobody asks again");
    r.looks("use-the-result-the-way-3", vec![], vec![says("F2", Verdict::Fixed)]);
    r.looks("break-it-malformed-empty-3", vec![], vec![]);
    assert!(!r.close(), "nothing is left");
    assert_eq!((verdict(&r.spec, &r.st), r.ledger.blockers(None).len(), r.st.progress()), (Some(WorkflowState::Done), 0, (2, 2)));
}

#[test]
fn the_rounds_end_and_what_stands_is_said() {
    let mut r = built(&[]);
    r.spec.review = Some(ReviewSpec { angles: strings(&["Run it as a guest."]), rounds: 2, effort: Some("high".into()) });
    assert!(r.close());
    assert_eq!((r.last(), r.spec.phases[1].tasks[0].effort.as_deref()), (vec!["run-it-as-a-guest"], Some("high")));
    r.looks("run-it-as-a-guest", vec![found("Guests can delete", "src/api.rs:3")], vec![]);
    assert!(r.close());
    r.works("fix-api", vec![Answer { evidence: "It needs a role table that is not there.".into(), ..says("F1", Verdict::Open) }]);
    assert!(r.close());
    r.looks("run-it-as-a-guest-2", vec![found("A second thing", "src/b.rs:1")], vec![says("F1", Verdict::Open)]);
    assert!(!r.close(), "two looks were allowed");
    assert_eq!(r.ledger.blockers(None).iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["F1", "F2"]);
    // One look only finds.
    let mut r = built(&[]);
    r.spec.review = Some(ReviewSpec { rounds: 1, ..Default::default() });
    assert!(r.close());
    r.looks("use-the-result-the-way", vec![found("Broken", "src/api.rs:3")], vec![]);
    r.looks("break-it-malformed-empty", vec![], vec![]);
    assert!(!r.close() && r.ledger.blockers(None).len() == 1);
}

#[test]
fn a_repair_of_the_result_nobody_looked_at_is_looked_at_again() {
    let fails = |r: &mut Run, all: &[&str]| {
        for n in all {
            r.st.task_mut(n).unwrap().state = TaskState::Failed { error: "crashed twice".into() };
        }
        settle(&r.spec, &mut r.st);
    };
    let mut r = built(&[]);
    r.close();
    r.looks("use-the-result-the-way", vec![found("Broken", "src/api.rs:3")], vec![]);
    r.looks("break-it-malformed-empty", vec![], vec![]);
    assert!(r.close());
    r.works("fix-api", vec![says("F1", Verdict::Fixed)]);
    assert!(r.close());
    // Who had to rule on it fails, whether another one looks or not: the repair has only its author's word.
    fails(&mut r, &["use-the-result-the-way-2"]);
    r.looks("break-it-malformed-empty-2", vec![], vec![]);
    assert!(r.close());
    assert_eq!((r.st.phases.last().unwrap().name.as_str(), r.ledger.given("use-the-result-the-way-3").len()), ("review-3", 1));
    assert_eq!(graph::ready(&r.spec, &r.st, None).len(), 2);
    // It was the last look: the report says that nobody looked again.
    fails(&mut r, &["use-the-result-the-way-3", "break-it-malformed-empty-3"]);
    assert!(!r.close());
    assert_eq!(r.state("F1"), FindingState::Claimed);

    // All of them fail: the same, and what the orchestrator adds meanwhile does not wait for them for ever.
    let mut r = built(&[]);
    r.close();
    r.looks("use-the-result-the-way", vec![found("Broken", "src/api.rs:3")], vec![]);
    r.looks("break-it-malformed-empty", vec![], vec![]);
    r.close();
    r.works("fix-api", vec![says("F1", Verdict::Fixed)]);
    r.close();
    let mut late = r.spec.clone();
    late.phases.push(phase("more", vec![task("more", "more")]));
    fails(&mut r, &["use-the-result-the-way-2", "break-it-malformed-empty-2"]);
    let mut st = r.st.clone();
    graph::follow(&late, &mut st);
    settle(&late, &mut st);
    assert_eq!(graph::ready(&late, &st, None), ["more"], "a review that failed is nothing it needs");
    assert!(r.close());
    assert_eq!(graph::ready(&r.spec, &r.st, None), ["use-the-result-the-way-3", "break-it-malformed-empty-3"]);
}

#[test]
fn a_result_is_reviewed_only_when_there_is_one() {
    // Nothing was merged: reports are for the orchestrator to judge.
    let mut r = built(&["Find the cause."]);
    for t in ["api", "ui"] {
        r.st.task_mut(t).unwrap().changed = None;
    }
    assert!(!r.close());
    let mut r = built(&[]);
    r.spec.review = Some(ReviewSpec { rounds: 0, ..Default::default() });
    assert!(!r.close());
    let mut r = built(&[]);
    r.limits.rounds = 0;
    assert!(!r.close(), "the owner turned it off");
    let mut r = built(&[]);
    r.limits.agents = 1;
    assert!(!r.close());
    assert!(r.st.notes[0].starts_with("The whole result was not looked at by fresh agents at the end"), "{:?}", r.st.notes);
    // Every agent of the last look failed: that is not a yes.
    let mut r = built(&[]);
    assert!(r.close());
    for t in ["use-the-result-the-way", "break-it-malformed-empty"] {
        r.st.task_mut(t).unwrap().state = TaskState::Failed { error: "x".into() };
    }
    settle(&r.spec, &mut r.st);
    assert!(!r.close() && r.st.notes[0].starts_with("Nobody could look at the whole result"));
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done), "the plan itself is done");
}

#[test]
fn a_finding_is_known_once_and_comes_back_when_it_is_still_there() {
    let mut r = built(&[]);
    r.close();
    r.looks("use-the-result-the-way", vec![found("An empty body returns 500.", "src/api.rs:88")], vec![]);
    r.looks("break-it-malformed-empty", vec![found("an empty body returns 500", "`src/api.rs`, line 90"), found("an empty body returns 500", "src/other.rs")], vec![]);
    assert_eq!(r.ledger.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["F1", "F2"], "another file is another finding");
    r.close();
    for t in r.last().into_iter().map(str::to_string).collect::<Vec<_>>() {
        let ids: Vec<Answer> = r.ledger.given(&t).iter().map(|i| says(&i.id, Verdict::Refuted)).collect();
        r.works(&t, ids);
    }
    r.close();
    r.looks("use-the-result-the-way-2", vec![], vec![says("F1", Verdict::Refuted)]);
    // The other one finds it again by itself.
    r.looks("break-it-malformed-empty-2", vec![found("An empty body returns 500", "src/api.rs:91")], vec![says("F2", Verdict::Refuted)]);
    let i = r.ledger.item("F1").unwrap();
    assert_eq!((i.state, i.upheld, r.ledger.items.len()), (FindingState::Open, true, 2));
}

#[test]
fn the_ledger_survives_the_store() {
    let mut r = reviewed(&[]);
    r.works("api", vec![]);
    r.looks("check-api", vec![found("An empty body returns 500", "src/api.rs:88")], vec![]);
    let back: Ledger = serde_json::from_value(serde_json::to_value(&r.ledger).unwrap()).unwrap();
    assert_eq!(back, r.ledger);
    let f = serde_json::to_value(found("t", "p")).unwrap();
    assert_eq!(f, serde_json::json!({"title": "t", "where": "p", "evidence": PROOF, "severity": "blocker"}));
}
