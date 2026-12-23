//! Random plans with random luck, driven the way the engine drives them: nothing starts before what it needs, nothing is
//! lost, and every workflow comes to an end.

use super::super::faults::{NextStep, TaskFault, TaskTry, next_step, shared_failure, spare_agents};
use super::super::graph::{Need, NeedState, Readiness, count_out, due_templates, need_state, needs_of, readiness, ready, settle, sources, stop_rest, stops, verdict};
use super::super::review::{self, Answer, Effect, Finding, FindingState, Ledger, Limits, ReviewState, Severity, TaskForm, TaskReport, Verdict};
use super::super::steer::{Act, Questions, Steer, TaskDecision, ask, asked};
use super::super::*;
use super::{plan, task};
use crate::ids::AgentId;
use std::collections::HashMap;

/// Always the same numbers for the same seed.
struct Luck(u64);

impl Luck {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
    fn percent(&mut self, p: usize) -> bool { self.below(100) < p }
    fn pick<'a, T>(&mut self, l: &'a [T]) -> &'a T { &l[self.below(l.len())] }
}

const PROOF: &str = "ran it and saw it fail with my own eyes";

fn random_plan(luck: &mut Luck) -> WorkflowSpec {
    let mut phases: Vec<PhaseSpec> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for p in 0..1 + luck.below(5) {
        let mut tasks = Vec::new();
        let open = p > 0 && luck.percent(15);
        for i in 0..if open { 0 } else { 1 + luck.below(5) } {
            let mut t = task(&format!("t{p}-{i}"), &format!("part {p} {i}"));
            if !names.is_empty() && luck.percent(35) {
                t.needs = Some((0..luck.below(3)).map(|_| luck.pick(&names).clone()).collect::<HashSet<_>>().into_iter().collect());
            }
            if luck.percent(20) {
                t.each = (0..1 + luck.below(5)).map(|k| format!("src/t{p}{i}/f{k}.rs")).collect();
            } else if !names.is_empty() && luck.percent(20) {
                let from: Vec<&String> = names.iter().filter(|n| n.starts_with('t')).collect();
                t.each_from = Some((*luck.pick(&from)).clone());
            }
            if luck.percent(20) {
                t.writes = Some(vec![]);
            }
            tasks.push(t);
        }
        names.extend(tasks.iter().map(|t| t.name.clone()));
        let review = luck.percent(30).then(|| ReviewSpec { angles: if luck.percent(30) { vec!["Break it with hostile input.".into(), "Hold it against the task.".into()] } else { vec![] }, rounds: 1 + luck.below(3) as u8, effort: None });
        phases.push(PhaseSpec { review, ..super::phase(&format!("p{p}"), tasks) });
        names.push(format!("p{p}"));
    }
    let on_failure = *luck.pick(&[OnFailure::Ask, OnFailure::Ask, OnFailure::Continue, OnFailure::StopAll]);
    WorkflowSpec { requirements: vec!["It works.".into(), "It is fast.".into()], on_failure, review: luck.percent(30).then(|| ReviewSpec { rounds: luck.below(4) as u8, ..Default::default() }), ..plan(phases) }
}

/// Every phase and its tasks, short enough to read.
fn show(st: &WorkflowStatus) -> String {
    let state = |t: &TaskStatus| match &t.state {
        TaskState::Done { .. } => "done".to_string(),
        TaskState::Failed { .. } if t.ask.is_some() => "asked".into(),
        TaskState::Failed { .. } => "failed".into(),
        TaskState::Skipped if t.waived => "waived".into(),
        TaskState::Running => format!("{:?}", t.step),
        s => format!("{s:?}"),
    };
    st.phases.iter().map(|p| format!("\n  {} {:?}: {}", p.name, p.state, p.tasks.iter().map(|t| format!("{}={}", t.name, state(t))).collect::<Vec<_>>().join(" "))).collect()
}

struct World {
    spec: WorkflowSpec,
    st: WorkflowStatus,
    ledger: Ledger,
    left: usize,
    items: HashMap<String, Vec<String>>,
    /// Needs of a task when it started: they had to be met.
    started: usize,
}

impl World {
    fn row(&mut self, n: &str) -> &mut TaskStatus { self.st.task_mut(n).unwrap_or_else(|| panic!("no row {n}")) }

    fn check(&self) {
        let of_spec: Vec<&str> = self.spec.tasks().map(|t| t.name.as_str()).collect();
        let of_status: Vec<&str> = self.st.tasks().map(|t| t.name.as_str()).collect();
        assert_eq!(of_spec, of_status, "the plan and its status hold the same tasks");
        assert_eq!(of_spec.iter().collect::<HashSet<_>>().len(), of_spec.len(), "a name is used twice");
        assert!(of_spec.iter().all(|n| is_handle(n)), "{of_spec:?}");
        assert!(self.spec.agent_count() <= MAX_TASKS);
        for t in self.st.tasks() {
            assert!(t.ask.is_none() || matches!(t.state, TaskState::Failed { .. }), "{t:?}");
            assert!(t.state != TaskState::Skipped || t.agent.is_none() || t.waived, "{t:?}");
        }
        for i in &self.ledger.items {
            let about = i.about.as_deref().and_then(|t| self.st.task(t));
            let holds = |t: &&TaskStatus| t.state == TaskState::Running && t.step == TaskStep::Merge && t.review.as_ref().is_some_and(|r| r.state == ReviewState::Passed);
            assert!(!about.as_ref().is_some_and(holds) || i.severity != Severity::Blocker || !matches!(i.state, FindingState::Open | FindingState::Claimed), "it is merged as proved, and nobody saw that {i:?} is gone");
            assert!(!about.is_some_and(|t| t.is_settled() && !t.is_done()) || !matches!(i.state, FindingState::Open | FindingState::Claimed), "{i:?} is about work that is not in the result");
            if let Some(w) = &i.with {
                assert!(self.st.task(w).is_some_and(|t| !t.state.is_finished()), "{} is with {w}, who will not answer", i.id);
            }
        }
    }

    fn fault(&mut self, n: &str, fault: TaskFault) {
        let role = self.spec.task(n).unwrap().role;
        let phase = self.spec.phase_of(n).unwrap();
        let spare = spare_agents(self.spec.agent_count()).saturating_sub(self.st.tasks().map(|t| t.tried.len()).sum());
        let alike = shared_failure(&self.st.phases[phase]).is_some();
        let on_failure = self.spec.on_failure;
        let row = self.row(n);
        let agents = row.tried.len() + 1;
        match next_step(fault, role, on_failure, agents, if self.left > 0 { spare } else { 0 }, alike) {
            NextStep::Fresh { .. } => {
                let t = self.spec.task(n).unwrap().clone();
                self.ledger.replaced(&t);
                let row = self.row(n);
                let agent = row.agent.take().unwrap_or_default();
                row.tried.push(TaskTry::new(agent, fault, "bad luck", None, 1));
                row.state = TaskState::Waiting;
                row.step = TaskStep::Work;
            }
            NextStep::Ask => {
                self.ledger.release(n);
                ask(&mut self.st, n, fault, "bad luck", fault == TaskFault::Stopped, 1);
            }
            NextStep::GiveUp => {
                self.ledger.release(n);
                self.row(n).state = TaskState::Failed { error: "bad luck".into() };
            }
            NextStep::TakeIt => self.row(n).step = TaskStep::Merge,
        }
    }

    fn reports(&mut self, n: &str, luck: &mut Luck) {
        let t = self.spec.task(n).unwrap().clone();
        let answers: Vec<Answer> = self
            .ledger
            .given(n)
            .iter()
            .map(|i| Answer { id: i.id.clone(), status: *luck.pick(if i.upheld && !t.role.looks() { &[Verdict::Fixed, Verdict::Open] } else { &[Verdict::Fixed, Verdict::Refuted, Verdict::Open] }), evidence: PROOF.into() })
            .collect();
        let findings = t.role.looks().then(|| (0..luck.below(3)).map(|_| Finding { title: format!("Defect {}", luck.below(9)), place: format!("src/f{}.rs:{}", luck.below(4), luck.below(99)), evidence: PROOF.into(), severity: if luck.percent(60) { Severity::Blocker } else { Severity::Minor } }).collect());
        let items = self.spec.is_listed_from(&t).then(|| (0..luck.below(4)).map(|k| format!("src/x{k}.rs is wrong")).collect::<Vec<_>>());
        let replan = (t.role == TaskRole::Worker && luck.percent(4)).then(|| "Nobody writes the table.".to_string());
        let r = TaskReport { findings, answers, items: items.clone(), replan: replan.clone(), ..TaskReport::of_summary("It went well.") };
        TaskForm::of(&self.spec, &t).check(&self.ledger.given(n), &r).unwrap_or_else(|e| panic!("{n}: {e}"));
        self.ledger.report(&t, &r);
        if let Some(l) = items {
            self.items.insert(n.into(), l);
        }
        if t.role.looks() {
            self.row(n).state = TaskState::Done { summary: r.summary };
        } else {
            let step = review::after_check(&self.spec, &self.st, n, 3);
            let row = self.row(n);
            (row.step, row.replan) = (step, replan);
        }
    }
}

fn run(seed: u64) -> (WorkflowState, usize) {
    let mut luck = Luck(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let spec = random_plan(&mut luck);
    if let Err(e) = spec.validate() {
        // A list whose source it needs through its own phase and the like: refused is an answer too.
        assert!(e.contains("phase "), "{e}");
        return (WorkflowState::Cancelled, 0);
    }
    let spec = spec.expand();
    let st = WorkflowStatus::from_spec("wf_r".into(), CategoryId::new(), None, &spec, 1);
    let mut w = World { ledger: Ledger::new(&spec.requirements), spec, st, left: 20 + luck.below(120), items: HashMap::new(), started: 0 };
    let bad_luck = luck.below(30);
    for turn in 0..5_000 {
        settle(&w.spec, &mut w.st);
        if stops(&w.spec, &w.st) {
            stop_rest(&mut w.spec, &mut w.st);
            for t in w.st.tasks().filter(|t| t.state.is_finished()).map(|t| t.name.clone()).collect::<Vec<_>>() {
                w.ledger.release(&t);
            }
        }
        let due = due_templates(&w.spec, &w.st, None);
        for t in &due {
            let items: Vec<(String, String)> = sources(&w.spec, &w.st, t).into_iter().flat_map(|s| w.items.get(&s).cloned().unwrap_or_default().into_iter().map(move |i| (s.clone(), i))).collect();
            let room = w.left;
            count_out(&mut w.spec, &mut w.st, t, &items, room);
        }
        if !due.is_empty() {
            // Something changed: look again, like the engine.
            continue;
        }
        let mut limits = Limits { rounds: 3, agents: w.left };
        let effects = review::step(&mut w.spec, &mut w.st, &mut w.ledger, &mut limits);
        let decided = !effects.is_empty();
        for e in effects {
            match e {
                Effect::SendBack { task, ids } => {
                    assert!(!ids.is_empty() && w.ledger.given(&task).len() == ids.len());
                    let row = w.st.task(&task).unwrap();
                    assert_eq!((&row.state, row.step), (&TaskState::Running, TaskStep::Work));
                }
                Effect::Stands { task, .. } => w.fault(&task, TaskFault::Refuted),
            }
        }
        if decided {
            continue;
        }
        settle(&w.spec, &mut w.st);
        w.check();

        let q = Questions::of(&w.spec, &w.st);
        let can_start = ready(&w.spec, &w.st, q.hold(&w.st));
        let running: Vec<String> = w.st.tasks().filter(|t| t.state == TaskState::Running && t.step != TaskStep::Review).map(|t| t.name.clone()).collect();
        if let Some(v) = verdict(&w.spec, &w.st) {
            assert!(can_start.is_empty() && running.is_empty() && asked(&w.st).is_empty() && q.is_empty(), "over, and still something to do");
            let mut limits = Limits { rounds: 3, agents: w.left };
            if review::close(&mut w.spec, &mut w.st, &mut w.ledger, &mut limits) {
                w.check();
                continue;
            }
            // Whatever was needed was there first; what never ran says why.
            for t in w.st.tasks().filter(|t| t.state == TaskState::Skipped && !t.waived) {
                assert!(t.note.is_some() || w.spec.on_failure == OnFailure::StopAll, "{t:?}");
            }
            assert!(v == WorkflowState::Failed || w.st.phases.iter().zip(&w.spec.phases).filter(|(_, s)| !s.is_made()).all(|(p, _)| p.state == PhaseState::Done));
            return (v, turn);
        }
        assert!(!can_start.is_empty() || !running.is_empty() || !q.is_empty() || !asked(&w.st).is_empty(), "seed {seed}: stuck in turn {turn}: {}\n{:?}", show(&w.st), w.spec.tasks().filter(|t| w.st.task(&t.name).is_some_and(|r| r.state == TaskState::Waiting)).map(|t| (t.name.clone(), t.needs.clone(), t.each_from.clone(), t.item.clone(), readiness(&w.spec, &w.st, &t.name))).collect::<Vec<_>>());

        // The owner has another agent do it, or does without it, whatever its agent is doing.
        let open: Vec<String> = w.st.tasks().filter(|t| t.role == TaskRole::Worker && t.state == TaskState::Running).map(|t| t.name.clone()).collect();
        if !open.is_empty() && luck.percent(3) {
            let (n, act) = (luck.pick(&open).clone(), if w.left > 0 && luck.percent(60) { Act::Retry } else { Act::Skip });
            let d = TaskDecision { task: n.clone(), act, note: String::new(), effort: None };
            let asked = |st: &WorkflowStatus| st.tasks().filter(|t| t.name != n && t.replan.is_some()).count();
            let before = asked(&w.st);
            Steer { tasks: vec![d], ..Default::default() }.decide(&mut w.spec, &mut w.st, "the owner", 9).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            assert_eq!(asked(&w.st), before, "the owner did not answer that");
            w.ledger.release(&n);
            for t in w.st.tasks().filter(|t| t.state.is_finished()).map(|t| t.name.clone()).collect::<Vec<_>>() {
                w.ledger.release(&t);
            }
            if act == Act::Retry {
                let t = w.spec.task(&n).unwrap().clone();
                w.ledger.replaced(&t);
            }
            assert!(!w.st.tasks().any(|t| t.role == TaskRole::Checker && t.of.as_deref() == Some(&n) && !t.state.is_finished()), "somebody looks at work that is gone");
            continue;
        }

        // Something happens: an agent starts, one gets further, or somebody decides.
        if !can_start.is_empty() && (running.is_empty() || luck.percent(50)) {
            let n = luck.pick(&can_start).clone();
            let (t, p) = (w.spec.task(&n).unwrap().clone(), w.spec.phase_of(&n).unwrap());
            for need in needs_of(&w.spec, p, &t) {
                assert_eq!(need_state(&w.st, &need), NeedState::Met, "{n} started before {need:?}");
                if let Need::Phase(i) = need {
                    assert!(w.st.phases[i].tasks.iter().all(TaskStatus::is_settled));
                }
            }
            assert_eq!(readiness(&w.spec, &w.st, &n), Readiness::Ready);
            let row = w.row(&n);
            row.state = TaskState::Running;
            row.agent = Some(AgentId::new());
            w.left = w.left.saturating_sub(1);
            w.started += 1;
        } else if !running.is_empty() && (asked(&w.st).is_empty() || luck.percent(70)) {
            let n = luck.pick(&running).clone();
            let role = w.spec.task(&n).unwrap().role;
            match w.row(&n).step {
                TaskStep::Merge if luck.percent(3) => w.fault(&n, TaskFault::NotMerged),
                TaskStep::Merge => {
                    let files = u32::from(luck.percent(80));
                    let row = w.row(&n);
                    row.state = TaskState::Done { summary: "merged".into() };
                    row.changed = Some(TaskChange { files, ..Default::default() });
                }
                _ if luck.percent(bad_luck) => {
                    let faults = [TaskFault::Crashed, TaskFault::CheckFailed, TaskFault::GaveUp, TaskFault::NoReport, TaskFault::Stopped];
                    let f = if role == TaskRole::Worker { *luck.pick(&faults) } else { TaskFault::Crashed };
                    w.fault(&n, f);
                }
                _ => w.reports(&n, &mut luck),
            }
        } else {
            // The orchestrator (or the owner) answers.
            let tasks: Vec<TaskDecision> = asked(&w.st)
                .iter()
                .map(|t| TaskDecision { task: t.name.clone(), act: *luck.pick(if t.agent.is_some() { &[Act::Retry, Act::Accept, Act::Skip, Act::Skip] } else { &[Act::Retry, Act::Skip] }), note: "Look at the other table.".into(), effort: None })
                .collect();
            let phases = q.plan.map(|_| {
                // Phases without tasks that others wait for are written, the others now and then.
                let open: Vec<String> = w.spec.phases.iter().filter(|p| p.tasks.is_empty()).map(|p| p.name.clone()).collect();
                let wanted = |n: &String| w.spec.tasks().any(|t| t.needs.iter().flatten().any(|x| x == n));
                let mut l: Vec<PhaseSpec> = open.iter().enumerate().filter(|(_, n)| wanted(n) || luck.percent(50)).map(|(k, n)| super::phase(n, vec![task(&format!("w{turn}-{k}"), &format!("written {turn} {k}"))])).collect();
                l.extend((0..luck.below(3)).map(|k| super::phase(&format!("more{turn}-{k}"), if (k > 0 || !l.is_empty()) && luck.percent(30) { vec![] } else { vec![task(&format!("m{turn}-{k}"), &format!("more {turn} {k}"))] })).collect::<Vec<_>>());
                l
            });
            Steer { tasks, phases, context: luck.percent(20).then(|| "Use the other table.".into()), review: None }.apply(&mut w.spec, &mut w.st, "@atlas", 9).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
    }
    panic!("seed {seed} never ended: {}", show(&w.st));
}

#[test]
fn every_random_workflow_comes_to_an_end_and_nothing_starts_early() {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut longest = 0;
    let seeds = std::env::var("MLC_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(400);
    for seed in 1..=seeds {
        let (state, turns) = run(seed);
        *seen.entry(format!("{state:?}")).or_default() += 1;
        longest = longest.max(turns);
    }
    // The luck is spread: plans that end well and plans that fail. (20,000 seeds passed once, 2026-12-21; three holes in
    // `replan` were found this way.)
    assert!(seen["Done"] > 80 && seen["Failed"] > 15, "{seen:?}, longest {longest}");
}
