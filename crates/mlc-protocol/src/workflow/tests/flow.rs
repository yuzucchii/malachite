//! What may start, what never can, items, changes of the plan, decisions and faults.

use super::super::faults::*;
use super::super::graph::*;
use super::super::steer::*;
use super::super::*;
use super::{names, phase, plan, strings, task};
use crate::ids::AgentId;

/// A plan that runs, with short ways to say what happened.
struct Run {
    spec: WorkflowSpec,
    st: WorkflowStatus,
}

fn run(spec: WorkflowSpec) -> Run {
    spec.validate().unwrap_or_else(|e| panic!("{e}"));
    let spec = spec.expand();
    let st = WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &spec, 1);
    Run { spec, st }
}

impl Run {
    fn set(&mut self, t: &str, state: TaskState) -> &mut Self {
        let row = self.st.task_mut(t).unwrap_or_else(|| panic!("no task {t}"));
        if state != TaskState::Waiting && state != TaskState::Skipped {
            row.agent.get_or_insert_with(AgentId::new);
        }
        row.state = state;
        settle(&self.spec, &mut self.st);
        self
    }

    fn done(&mut self, all: &[&str]) -> &mut Self {
        for t in all {
            self.set(t, TaskState::Done { summary: format!("{t} is done") });
        }
        self
    }

    fn fail(&mut self, t: &str) -> &mut Self { self.set(t, TaskState::Failed { error: "it broke".into() }) }

    /// It failed and the orchestrator is asked.
    fn ask(&mut self, t: &str, fault: TaskFault) -> &mut Self {
        self.st.task_mut(t).unwrap().agent.get_or_insert_with(AgentId::new);
        ask(&mut self.st, t, fault, "it broke", false, 7);
        settle(&self.spec, &mut self.st);
        self
    }

    fn ready(&self) -> Vec<String> { ready(&self.spec, &self.st, None) }

    fn steer(&mut self, s: Steer) -> Result<(), String> {
        let r = s.apply(&mut self.spec, &mut self.st, "@atlas", 99);
        settle(&self.spec, &mut self.st);
        r
    }

    fn state(&self, t: &str) -> &TaskState { &self.st.task(t).unwrap().state }

    fn phases(&self) -> Vec<PhaseState> { self.st.phases.iter().map(|p| p.state).collect() }
}

fn needs(t: TaskSpec, n: &[&str]) -> TaskSpec { TaskSpec { needs: Some(strings(n)), ..t } }

fn ask_mode(spec: WorkflowSpec) -> WorkflowSpec { WorkflowSpec { on_failure: OnFailure::Ask, ..spec } }

fn decide(task: &str, act: Act, note: &str) -> TaskDecision { TaskDecision { task: task.into(), act, note: note.into(), effort: None } }

#[test]
fn a_phase_waits_for_the_whole_one_before() {
    let mut r = run(plan(vec![phase("survey", vec![task("a", "a"), task("b", "b")]), phase("build", vec![task("c", "c")])]));
    assert_eq!(r.ready(), ["a", "b"]);
    assert_eq!(readiness(&r.spec, &r.st, "c"), Readiness::Waits(vec![Need::Phase(0)]));
    r.set("a", TaskState::Running);
    assert_eq!((r.ready(), r.phases()), (vec!["b".to_string()], vec![PhaseState::Running, PhaseState::Waiting]));
    r.done(&["a"]);
    assert_eq!(r.ready(), ["b"]);
    r.done(&["b"]);
    assert_eq!((r.ready(), r.st.current_phase), (vec!["c".to_string()], 1));
    assert_eq!(verdict(&r.spec, &r.st), None);
    r.done(&["c"]);
    assert_eq!((verdict(&r.spec, &r.st), r.phases()), (Some(WorkflowState::Done), vec![PhaseState::Done, PhaseState::Done]));
    assert!(!settle(&r.spec, &mut r.st), "doing it again changes nothing");
}

#[test]
fn needs_let_a_task_overtake_the_barrier() {
    let mut r = run(plan(vec![
        phase("base", vec![task("types", "types"), task("slow", "slow")]),
        phase("build", vec![needs(task("api", "api"), &["types"]), needs(task("docs", "docs"), &[]), task("rest", "rest")]),
        phase("last", vec![needs(task("ship", "ship"), &["api", "base"])]),
    ]));
    assert_eq!(r.ready(), ["types", "slow", "docs"], "docs needs nothing");
    r.done(&["types"]);
    assert_eq!(r.ready(), ["slow", "api", "docs"]);
    r.set("api", TaskState::Running);
    assert_eq!((r.phases(), r.st.current_phase), (vec![PhaseState::Running, PhaseState::Running, PhaseState::Waiting], 0));
    r.done(&["api", "docs"]);
    assert_eq!(readiness(&r.spec, &r.st, "ship"), Readiness::Waits(vec![Need::Phase(0)]));
    r.done(&["slow"]);
    assert_eq!(r.ready(), ["rest", "ship"]);
    // While the orchestrator has to answer first, nothing of the last phase starts.
    assert_eq!(ready(&r.spec, &r.st, Some(2)), ["rest"]);
    assert_eq!(describe(&r.spec, &Need::Phase(0)), "phase \"base\"");
}

#[test]
fn a_failure_travels_only_to_what_needs_it() {
    let mut s = plan(vec![
        phase("build", vec![task("api", "api"), task("ui", "ui")]),
        phase("test", vec![needs(task("test-api", "ta"), &["api"]), needs(task("test-ui", "tu"), &["ui"]), needs(task("test-both", "tb"), &["test-api"])]),
        phase("end", vec![task("ship", "ship")]),
    ]);
    s.on_failure = OnFailure::Continue;
    let mut r = run(s);
    r.done(&["ui"]).fail("api");
    assert_eq!((r.state("test-api"), r.state("test-both")), (&TaskState::Skipped, &TaskState::Skipped), "skipping one makes the next one hopeless");
    assert_eq!(r.st.task("test-api").unwrap().note.as_deref(), Some("needs `api`, which was not done"));
    assert_eq!(r.ready(), ["test-ui"]);
    r.done(&["test-ui"]);
    assert_eq!(r.ready(), ["ship"], "a phase with something done lets the next one start");
    r.done(&["ship"]);
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));

    // Nothing of a phase is done: the next one has nothing to stand on.
    let mut r = run(WorkflowSpec { on_failure: OnFailure::Continue, ..plan(vec![phase("one", vec![task("a", "a"), task("b", "b")]), phase("two", vec![task("c", "c")]), phase("three", vec![task("d", "d")])]) });
    r.fail("a").fail("b");
    assert_eq!((r.state("c"), r.state("d")), (&TaskState::Skipped, &TaskState::Skipped));
    assert_eq!(r.phases(), [PhaseState::Failed, PhaseState::Waiting, PhaseState::Waiting], "a phase that never began did not fail");
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Failed));
}

#[test]
fn stop_all_ends_the_rest() {
    let mut r = run(plan(vec![phase("one", vec![task("a", "a"), task("b", "b"), task("c", "c")]), phase("two", vec![task("d", "d")]), phase("later", vec![])]));
    r.done(&["a"]).set("b", TaskState::Running);
    assert!(!stops(&r.spec, &r.st));
    r.fail("c");
    assert!(stops(&r.spec, &r.st));
    stop_rest(&mut r.spec, &mut r.st);
    assert_eq!((r.state("b"), r.state("d")), (&TaskState::Cancelled, &TaskState::Skipped));
    assert_eq!(r.phases(), [PhaseState::Failed, PhaseState::Waiting], "a phase nobody wrote goes away");
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Failed));
}

#[test]
fn two_hundred_tasks_are_looked_at_quickly() {
    let phases = (0..4).map(|p| phase(&format!("p{p}"), (0..50).map(|i| task(&format!("t{p}-{i}"), &format!("part {p} {i}"))).collect())).collect();
    let mut r = run(plan(phases));
    for t in &mut r.st.phases[0].tasks {
        t.state = TaskState::Done { summary: "done".into() };
    }
    let t = std::time::Instant::now();
    for _ in 0..20 {
        settle(&r.spec, &mut r.st);
        assert_eq!(r.ready().len(), 50);
    }
    assert!(t.elapsed().as_millis() < 2_000, "{:?} for 20 looks", t.elapsed());
}

// ───────────────────────────────── lists from reports ─────────────────────────────────

#[test]
fn a_list_from_a_report_becomes_agents() {
    let mut find = task("attack", "x");
    find.each = strings(&["as a guest", "with an expired token"]);
    let confirm = TaskSpec { each_from: Some("attack".into()), task: "Another agent reported: {item}. Reproduce it, and say whether it is real and why, with the command and its output.".into(), writes: Some(vec![]), ..task("confirm", "y") };
    let fix = needs(task("fix", "z"), &["confirm"]);
    let mut r = run(plan(vec![phase("find", vec![find]), phase("check", vec![confirm, fix])]));
    assert_eq!(names(&r.spec), ["attack-as-a-guest", "attack-with-an-expired", "confirm", "fix"]);
    assert_eq!(r.ready(), ["attack-as-a-guest", "attack-with-an-expired"]);
    assert!(r.spec.is_listed_from(r.spec.task("attack-as-a-guest").unwrap()), "each of its agents is asked for the list");
    r.done(&["attack-as-a-guest"]);
    assert!(due_templates(&r.spec, &r.st, None).is_empty());
    r.done(&["attack-with-an-expired"]);
    assert!(r.ready().is_empty(), "a template never starts itself");
    assert_eq!(due_templates(&r.spec, &r.st, None), ["confirm"]);
    assert_eq!(sources(&r.spec, &r.st, "confirm"), ["attack-as-a-guest", "attack-with-an-expired"]);
    assert_eq!(readiness(&r.spec, &r.st, "fix"), Readiness::Waits(vec![Need::Task("confirm".into())]));

    let items = |l: &[(&str, &str)]| l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
    let found = items(&[("attack-as-a-guest", "src/api.rs:9 lists drafts"), ("attack-with-an-expired", "SRC/api.rs:9 lists drafts."), ("attack-with-an-expired", "the session survives a logout")]);
    let c = count_out(&mut r.spec, &mut r.st, "confirm", &found, 50);
    assert_eq!((c.made, c.left_out.len()), (2, 0), "the same thing twice is one item");
    assert_eq!(names(&r.spec), ["attack-as-a-guest", "attack-with-an-expired", "confirm-api", "confirm-the-session-survives", "fix"]);
    assert_eq!(r.ready(), ["confirm-api", "confirm-the-session-survives"]);
    let t = r.spec.task("confirm-the-session-survives").unwrap();
    assert_eq!((t.each_from.as_deref(), t.of.as_deref()), (Some("attack-with-an-expired"), Some("confirm")), "it knows who found it");
    assert!(t.task.contains("reported: the session survives a logout. Reproduce"));
    assert!(due_templates(&r.spec, &r.st, None).is_empty(), "counted out once");
    r.done(&["confirm-api", "confirm-the-session-survives"]);
    assert_eq!(r.ready(), ["fix"], "needs names the template and means all its agents");
}

#[test]
fn an_empty_list_is_work_done_and_a_long_one_is_cut_and_said() {
    let list = || {
        let mut r = run(plan(vec![phase("find", vec![task("look", "x")]), phase("fix", vec![TaskSpec { each_from: Some("look".into()), ..task("fix", "y") }]), phase("end", vec![task("ship", "z")])]));
        r.done(&["look"]);
        r
    };
    let mut r = list();
    assert_eq!(count_out(&mut r.spec, &mut r.st, "fix", &[], 9), Counted::default());
    settle(&r.spec, &mut r.st);
    assert_eq!(r.state("fix"), &TaskState::Done { summary: "Nothing to do: `look` reported no items.".into() });
    assert_eq!(r.ready(), ["ship"]);

    let many: Vec<(String, String)> = (0..250).map(|i| ("look".into(), format!("src/f{i}.rs has a typo"))).collect();
    let mut r = list();
    let c = count_out(&mut r.spec, &mut r.st, "fix", &many, 500);
    assert_eq!((c.made, c.left_out.len()), (MAX_TASKS - 2, 250 - (MAX_TASKS - 2)));
    assert_eq!((r.spec.agent_count(), r.st.tasks().count()), (MAX_TASKS, MAX_TASKS));
    let mut r = list();
    assert_eq!(count_out(&mut r.spec, &mut r.st, "fix", &many, 0).left_out.len(), 250);
    settle(&r.spec, &mut r.st);
    assert!(matches!(r.state("fix"), TaskState::Failed { error } if error.contains("no room for its 250 agents")));
}

#[test]
fn a_list_nobody_made_is_no_empty_list() {
    let list = |each: &[&str]| run(ask_mode(plan(vec![phase("find", vec![TaskSpec { each: strings(each), ..task("look", "x") }]), phase("fix", vec![TaskSpec { each_from: Some("look".into()), ..task("fix", "y") }]), phase("end", vec![task("ship", "z")])])));
    let mut r = list(&[]);
    r.ask("look", TaskFault::GaveUp).steer(Steer { tasks: vec![decide("look", Act::Skip, "")], ..Default::default() }).unwrap();
    assert_eq!(due_templates(&r.spec, &r.st, None), ["fix"]);
    count_out(&mut r.spec, &mut r.st, "fix", &[], 9);
    settle(&r.spec, &mut r.st);
    let t = r.st.task("fix").unwrap();
    assert_eq!((&t.state, t.waived, t.note.as_deref()), (&TaskState::Skipped, true, Some("left out: `look`, which had to report its list, was not done")));
    assert_eq!(r.ready(), ["ship"], "the workflow does without it");
    // One of two got done, and has nothing to report.
    let mut r = list(&["a", "b"]);
    r.done(&["look-a"]).ask("look-b", TaskFault::GaveUp).steer(Steer { tasks: vec![decide("look-b", Act::Skip, "")], ..Default::default() }).unwrap();
    count_out(&mut r.spec, &mut r.st, "fix", &[], 9);
    assert_eq!(r.state("fix"), &TaskState::Done { summary: "Nothing to do: 1 of the 2 agents of `look` got done, and they reported no items.".into() });
}

// ───────────────────────────────── the orchestrator decides ─────────────────────────────────

#[test]
fn a_plan_called_wrong_by_the_last_agent_is_answered_before_the_end() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")])])));
    r.done(&["a"]);
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
    r.st.task_mut("a").unwrap().replan = Some("Nobody writes the table.".into());
    assert_eq!(verdict(&r.spec, &r.st), None, "somebody has to read that first");
    let mut told = run(r.spec.clone());
    told.st = r.st.clone();
    told.steer(Steer { phases: Some(vec![phase("two", vec![task("b", "b")])]), ..Default::default() }).unwrap();
    assert_eq!((told.ready(), verdict(&told.spec, &told.st)), (vec!["b".to_string()], None));
    // Who stops it all asks nobody any more, and the words stay.
    stop_rest(&mut r.spec, &mut r.st);
    assert_eq!((verdict(&r.spec, &r.st), r.st.notes.as_slice()), (Some(WorkflowState::Done), &["a said that the plan has to change: Nobody writes the table.".to_string()][..]));
}

#[test]
fn a_phase_without_tasks_is_written_when_its_turn_comes() {
    let mut r = run(ask_mode(plan(vec![phase("investigate", vec![task("by-order", "a"), task("by-storage", "b")]), phase("fix", vec![]), phase("refute", vec![])])));
    assert_eq!(to_plan(&r.spec, &r.st), None);
    r.done(&["by-order"]);
    assert_eq!((to_plan(&r.spec, &r.st), Questions::of(&r.spec, &r.st).is_empty()), (None, true));
    r.done(&["by-storage"]);
    assert_eq!(Questions::of(&r.spec, &r.st), Questions { plan: Some(1), ..Default::default() });
    assert_eq!(verdict(&r.spec, &r.st), None, "it waits, it is not over");

    let e = r.steer(Steer { context: Some("The cause is in the storage.".into()), ..Default::default() }).unwrap_err();
    assert!(e.contains("phase \"fix\" has no tasks yet"), "{e}");
    let e = r.steer(Steer { phases: Some(vec![phase("fix", vec![]), phase("refute", vec![task("x", "x")])]), ..Default::default() }).unwrap_err();
    assert!(e.contains("phase \"fix\" is next: write its `tasks` now"), "{e}");
    let e = r.steer(Steer { phases: Some(vec![phase("fix", vec![task("by-order", "z")])]), ..Default::default() }).unwrap_err();
    assert!(e.contains("used twice"), "names of agents that ran stay taken: {e}");
    assert!(!r.spec.context.contains("storage"), "a refused answer changes nothing");

    let mut wide = task("fix-it", "z");
    wide.each = strings(&["src/a.rs", "src/b.rs"]);
    r.steer(Steer { phases: Some(vec![phase("fix", vec![wide]), phase("again", vec![])]), context: Some("The cause is in the storage.".into()), ..Default::default() }).unwrap();
    assert_eq!(r.ready(), ["fix-it-a", "fix-it-b"]);
    assert_eq!(r.st.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["investigate", "fix", "again"]);
    assert!(r.spec.context.ends_with("Decided by @atlas after phase \"investigate\":\nThe cause is in the storage."), "{}", r.spec.context);
    r.done(&["fix-it-a", "fix-it-b"]);
    // Nothing more is planned.
    r.steer(Steer { phases: Some(vec![]), ..Default::default() }).unwrap();
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
}

#[test]
fn a_task_is_decided_while_a_phase_is_still_to_be_written() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")]), phase("two", vec![]), phase("side", vec![needs(task("docs", "docs"), &[])])])));
    r.done(&["a"]).set("docs", TaskState::Running);
    r.ask("docs", TaskFault::GaveUp);
    assert_eq!(Questions::of(&r.spec, &r.st), Questions { tasks: strings(&["docs"]), plan: Some(1), ..Default::default() });
    r.steer(Steer { tasks: vec![decide("docs", Act::Retry, "The words are in notes/.")], context: Some("Look in notes/ first.".into()), ..Default::default() }).unwrap();
    assert_eq!(r.ready(), ["docs"]);
    assert_eq!(Questions::of(&r.spec, &r.st), Questions { plan: Some(1), ..Default::default() }, "the phase is still asked for");
    let e = r.steer(Steer { context: Some("Nothing new.".into()), ..Default::default() }).unwrap_err();
    assert!(e.contains("phase \"two\" has no tasks yet"), "{e}");
}

#[test]
fn a_task_that_waits_for_its_second_agent_stays_in_the_plan() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")]), phase("two", vec![task("b", "b")])])));
    r.ask("a", TaskFault::GaveUp);
    r.steer(Steer { tasks: vec![decide("a", Act::Retry, "Look in db/ instead.")], ..Default::default() }).unwrap();
    assert_eq!((r.state("a"), first_unstarted(&r.st), r.phases()[0]), (&TaskState::Waiting, 1, PhaseState::Running));
    r.steer(Steer { phases: Some(vec![phase("three", vec![task("c", "c")])]), ..Default::default() }).unwrap();
    assert_eq!(names(&r.spec), ["a", "c"]);
    // One that was left out happened too.
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")]), phase("two", vec![])])));
    r.ask("a", TaskFault::GaveUp);
    r.steer(Steer { tasks: vec![decide("a", Act::Skip, "")], ..Default::default() }).unwrap();
    r.steer(Steer { phases: Some(vec![]), ..Default::default() }).unwrap();
    assert_eq!((names(&r.spec), verdict(&r.spec, &r.st)), (vec!["a"], Some(WorkflowState::Done)));
}

#[test]
fn a_phase_that_others_overtook_is_written_in_its_place() {
    let make = || {
        let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")]), phase("two", vec![]), phase("side", vec![needs(task("docs", "docs"), &[])]), phase("last", vec![task("z", "z")])])));
        r.done(&["a"]).set("docs", TaskState::Running);
        assert_eq!((to_plan(&r.spec, &r.st), first_unstarted(&r.st)), (Some(1), 3));
        r
    };
    let mut r = make();
    r.steer(Steer { phases: Some(vec![phase("two", vec![task("b", "b")]), phase("last", vec![task("z", "z")])]), ..Default::default() }).unwrap();
    assert_eq!(r.spec.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["one", "two", "side", "last"]);
    assert_eq!(r.ready(), ["b"], "it does not wait for what overtook it");
    // Not named: it is not wanted any more.
    let mut r = make();
    r.steer(Steer { phases: Some(vec![phase("last", vec![task("z", "z")])]), ..Default::default() }).unwrap();
    assert_eq!((to_plan(&r.spec, &r.st), r.spec.phases.len()), (None, 3));
    let mut r = make();
    let e = r.steer(Steer { phases: Some(vec![phase("two", vec![])]), ..Default::default() }).unwrap_err();
    assert!(e.contains("phase \"two\" is next: write its `tasks` now"), "{e}");
    // Something that will not go away waits for it.
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a")]), phase("two", vec![]), phase("side", vec![needs(task("docs", "docs"), &[]), needs(task("sum", "sum"), &["two"])])])));
    r.done(&["a"]).set("docs", TaskState::Running);
    let e = r.steer(Steer { phases: Some(vec![]), ..Default::default() }).unwrap_err();
    assert!(e.contains("`sum` waits for `two`, which your `phases` leave out"), "{e}");
}

#[test]
fn what_has_not_started_can_be_replaced_while_the_rest_runs() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a"), task("b", "b")]), phase("two", vec![task("c", "c")]), phase("three", vec![task("d", "d")])])));
    r.set("a", TaskState::Running);
    assert_eq!(first_unstarted(&r.st), 1);
    r.steer(Steer { phases: Some(vec![phase("instead", vec![task("c", "c again"), needs(task("e", "e"), &["a"])])]), ..Default::default() }).unwrap();
    assert_eq!(names(&r.spec), ["a", "b", "c", "e"], "names that are gone may be used again");
    assert_eq!(r.state("a"), &TaskState::Running);
    let e = r.steer(Steer { phases: Some(vec![phase("instead", vec![needs(task("f", "f"), &["d"])])]), ..Default::default() }).unwrap_err();
    assert!(e.contains("names `d`, which this plan does not have"), "{e}");
    let e = r.steer(Steer { phases: Some((0..MAX_PHASES).map(|i| phase(&format!("p{i}"), vec![])).collect()), ..Default::default() }).unwrap_err();
    assert!(e.contains(&format!("at most {MAX_PHASES} phases")), "{e}");
}

#[test]
fn a_failed_task_is_tried_again_taken_or_left_out() {
    let make = || {
        let mut r = run(ask_mode(plan(vec![phase("build", vec![task("api", "a"), task("db", "b"), task("ui", "c")]), phase("next", vec![needs(task("test-api", "d"), &["api"]), task("ship", "e")])])));
        r.done(&["db", "ui"]).ask("api", TaskFault::GaveUp);
        r
    };
    let mut r = make();
    assert_eq!(Questions::of(&r.spec, &r.st).tasks, ["api"]);
    assert!(r.ready().is_empty() && verdict(&r.spec, &r.st).is_none(), "what needs it waits for the decision");
    assert_eq!(r.phases()[0], PhaseState::Running);

    // Again, with words, and more effort.
    let old = r.st.task("api").unwrap().agent.unwrap();
    r.steer(Steer { tasks: vec![TaskDecision { effort: Some("Max".into()), ..decide("api", Act::Retry, "The table is called `routes`, not `route`.") }], ..Default::default() }).unwrap();
    let row = r.st.task("api").unwrap();
    assert_eq!((&row.state, row.agent, row.ask.is_none(), row.effort.as_deref()), (&TaskState::Waiting, None, true, Some("max")));
    assert_eq!((row.tried.len(), row.tried[0].agent, row.tried[0].fault), (1, old, TaskFault::GaveUp));
    assert!(r.spec.task("api").unwrap().task.ends_with("@atlas adds, after another agent tried: The table is called `routes`, not `route`."));
    assert_eq!(r.ready(), ["api"]);

    // Taken as it is: it is merged like any other.
    let mut r = make();
    r.steer(Steer { tasks: vec![decide("api", Act::Accept, "The check itself is wrong.")], ..Default::default() }).unwrap();
    let row = r.st.task("api").unwrap();
    assert_eq!((&row.state, row.step, row.note.as_deref()), (&TaskState::Running, TaskStep::Merge, Some("accepted by @atlas: The check itself is wrong.")));

    // Left out: what needs it starts anyway.
    let mut r = make();
    r.steer(Steer { tasks: vec![decide("api", Act::Skip, "")], ..Default::default() }).unwrap();
    assert_eq!((r.state("api"), r.st.task("api").unwrap().waived), (&TaskState::Skipped, true));
    assert_eq!(r.ready(), ["test-api", "ship"]);
    r.done(&["test-api", "ship"]);
    assert_eq!(verdict(&r.spec, &r.st), Some(WorkflowState::Done));
    // A phase of which everything was left out does not stop the next one.
    let mut r = run(ask_mode(plan(vec![phase("docs", vec![task("write", "a")]), phase("next", vec![task("ship", "b")])])));
    r.ask("write", TaskFault::Crashed);
    r.steer(Steer { tasks: vec![decide("write", Act::Skip, "Not worth it.")], ..Default::default() }).unwrap();
    assert_eq!((r.ready(), r.phases()[0]), (vec!["ship".to_string()], PhaseState::Done));
}

#[test]
fn only_what_waits_for_a_decision_can_be_decided() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a"), task("b", "b"), task("c", "c"), task("d", "d")]), phase("two", vec![task("e", "e")])])));
    r.done(&["a"]).set("b", TaskState::Running).ask("c", TaskFault::CheckFailed);
    ask(&mut r.st, "d", TaskFault::NotStarted, "no agent", true, 7);
    let bad = |r: &mut Run, d: TaskDecision| r.steer(Steer { tasks: vec![d], ..Default::default() }).unwrap_err();
    assert!(bad(&mut r, decide("nope", Act::Skip, "")).contains("no task `nope`. These wait for a decision: `c`, `d`."));
    assert!(bad(&mut r, decide("a", Act::Retry, "x")).contains("is done and merged"));
    assert!(bad(&mut r, decide("b", Act::Accept, "x")).contains("still works"));
    assert!(bad(&mut r, decide("d", Act::Accept, "x")).contains("never had an agent"));
    assert!(bad(&mut r, decide("e", Act::Retry, "x")).contains("has not started"));
    let e = r.steer(Steer { tasks: vec![decide("c", Act::Skip, ""), decide("c", Act::Retry, "x"), decide("a", Act::Skip, "")], ..Default::default() }).unwrap_err();
    assert!(e.starts_with("2 things to fix") && e.contains("decided twice"), "{e}");
    // The owner's task is not the orchestrator's question, but either may answer it.
    assert_eq!(Questions::of(&r.spec, &r.st).tasks, ["c"]);
    r.steer(Steer { tasks: vec![decide("d", Act::Retry, ""), decide("b", Act::Retry, "It goes the wrong way.")], ..Default::default() }).unwrap();
    assert_eq!((r.state("b"), r.st.task("b").unwrap().tried[0].fault), (&TaskState::Waiting, TaskFault::Stopped));
    assert!(r.st.task("d").unwrap().tried.is_empty(), "nobody was tried");
}

#[test]
fn an_agent_can_call_the_plan_wrong() {
    let mut r = run(ask_mode(plan(vec![phase("one", vec![task("a", "a"), task("b", "b")]), phase("two", vec![task("c", "c")])])));
    r.done(&["a", "b"]);
    r.st.task_mut("a").unwrap().replan = Some("The interface cannot work.".into());
    let q = Questions::of(&r.spec, &r.st);
    assert_eq!((q.replan.as_slice(), q.hold(&r.st)), (&["a".to_string()][..], Some(1)));
    assert!(ready(&r.spec, &r.st, q.hold(&r.st)).is_empty());
    // Any answer is an answer: go on as planned.
    r.steer(Steer::default()).unwrap();
    assert!(Questions::of(&r.spec, &r.st).is_empty());
    assert_eq!(r.ready(), ["c"]);
}

#[test]
fn the_owners_actions_on_the_wire() {
    let w = |a: &WorkflowAction| serde_json::to_value(a).unwrap();
    assert_eq!(w(&WorkflowAction::Pause), serde_json::json!({"do": "pause"}));
    let limits = WorkflowAction::Limits { max_parallel: Some(12), budget_micro_usd: Some(None) };
    assert_eq!(w(&limits), serde_json::json!({"do": "limits", "max_parallel": 12, "budget_micro_usd": null}));
    for a in [limits, WorkflowAction::Limits { max_parallel: None, budget_micro_usd: None }, WorkflowAction::Decide { tasks: vec![decide("api", Act::Skip, "why")] }] {
        assert_eq!(serde_json::from_value::<WorkflowAction>(w(&a)).unwrap(), a);
    }
    assert_eq!(w(&WorkflowAction::Decide { tasks: vec![decide("api", Act::Retry, "")] }), serde_json::json!({"do": "decide", "tasks": [{"task": "api", "do": "retry"}]}));
}

// ───────────────────────────────── what went wrong ─────────────────────────────────

#[test]
fn one_more_agent_then_a_question() {
    use NextStep::*;
    let next = |fault, agents| next_step(fault, TaskRole::Worker, OnFailure::Ask, agents, 5, false);
    assert_eq!(next(TaskFault::Crashed, 1), Fresh { keep: true, stronger: false });
    assert_eq!(next(TaskFault::CheckFailed, 1), Fresh { keep: false, stronger: true });
    assert_eq!((next(TaskFault::Crashed, 2), next(TaskFault::CheckFailed, 2)), (Ask, Ask));
    assert_eq!((next(TaskFault::GaveUp, 1), next(TaskFault::Refuted, 1), next(TaskFault::Stopped, 1), next(TaskFault::NotMerged, 1)), (Ask, Ask, Ask, Ask), "a second agent would not know better");
    assert_eq!(next_step(TaskFault::Crashed, TaskRole::Worker, OnFailure::Ask, 1, 0, false), Ask, "no second agents left");
    assert_eq!(next_step(TaskFault::Crashed, TaskRole::Worker, OnFailure::Ask, 1, 5, true), Ask, "they all fail alike");
    // The plan said how to go on without asking; the owner's click still never ends a swarm.
    assert_eq!(next_step(TaskFault::GaveUp, TaskRole::Worker, OnFailure::StopAll, 1, 5, false), GiveUp);
    assert_eq!(next_step(TaskFault::Stopped, TaskRole::Worker, OnFailure::StopAll, 1, 5, false), Ask);
    assert_eq!(next_step(TaskFault::Refuted, TaskRole::Worker, OnFailure::Continue, 1, 5, false), TakeIt);
    // What the engine added never asks: the report says what was not looked at.
    assert_eq!(next_step(TaskFault::Silent, TaskRole::Checker, OnFailure::Ask, 1, 5, false), Fresh { keep: false, stronger: false });
    assert_eq!((next_step(TaskFault::Silent, TaskRole::Checker, OnFailure::Ask, 2, 5, false), next_step(TaskFault::GaveUp, TaskRole::Fixer, OnFailure::Ask, 1, 5, false)), (GiveUp, GiveUp));
    assert_eq!((spare_agents(3), spare_agents(60)), (3, 20));
    assert_eq!((nth_agent(0), nth_agent(1).as_deref(), nth_agent(3).as_deref()), (None, Some("2nd agent"), Some("4th agent")));
}

#[test]
fn many_that_fail_alike_have_one_cause() {
    let tasks = (0..6).map(|i| task(&format!("t{i}"), &format!("part {i}"))).collect();
    let mut r = run(ask_mode(plan(vec![phase("build", tasks)])));
    for i in 0..2 {
        ask(&mut r.st, &format!("t{i}"), TaskFault::CheckFailed, &format!("`cargo test -p t{i}` failed: error[E0432]: unresolved import `db`"), false, 7);
    }
    assert_eq!(shared_failure(&r.st.phases[0]), None);
    // A second agent that ran into the same wall counts too.
    let row = r.st.task_mut("t2").unwrap();
    row.tried.push(TaskTry::new(AgentId::new(), TaskFault::CheckFailed, "`cargo test -p t2` failed: error[E0432]: unresolved import `db`", None, 1));
    let (who, why) = shared_failure(&r.st.phases[0]).unwrap();
    assert_eq!(who, ["t0", "t1", "t2"]);
    assert!(why.contains("unresolved import"));
    r.done(&["t5"]);
    assert_eq!(shared_failure(&r.st.phases[0]), None, "one that is done shows that it can be done");
}

#[test]
fn whose_trouble_an_error_is() {
    for (e, t) in [
        ("rate limited: slow down", Trouble::Provider),
        ("HTTP 529: overloaded_error", Trouble::Provider),
        ("API Error: 503 upstream", Trouble::Provider),
        ("status code 502 from the gateway", Trouble::Provider),
        ("transport: connection reset by peer", Trouble::Provider),
        ("the agent backend ended the turn unexpectedly", Trouble::Provider),
        ("http 401: invalid x-api-key", Trouble::Setup),
        ("Your credit balance is too low", Trouble::Setup),
        ("Invalid API key · Please run /login", Trouble::Setup),
        ("prompt is too long: 210000 tokens", Trouble::Work),
        ("http 400: bad request", Trouble::Work),
    ] {
        assert_eq!(trouble_of(e), t, "{e}");
    }
    assert_eq!((0..8).map(probe_after_ms).collect::<Vec<_>>(), [30_000, 60_000, 120_000, 300_000, 600_000, 900_000, 900_000, 900_000]);
}

#[test]
fn one_level_up() {
    let levels = strings(&["low", "medium", "high", "max"]);
    assert_eq!(stronger(&levels, Some("medium")).as_deref(), Some("high"));
    assert_eq!(stronger(&levels, Some("high")).as_deref(), Some("max"), "a level the model does not have is stepped over");
    assert_eq!(stronger(&levels, Some("max")).as_deref(), Some("max"));
    assert_eq!(stronger(&levels, None).as_deref(), Some("max"), "without a word it ran at high");
    assert_eq!(stronger(&[], Some("high")).as_deref(), Some("high"));
}
