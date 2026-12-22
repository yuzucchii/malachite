//! What people are shown of a running workflow (docs/specs/pragma-engine.md §12): which lines, in what order, with which
//! words. The card in the chat and `mlc workflow show` say the same, for 3 tasks and for 200.

use super::faults::nth_agent;
use super::review::{FindingState, RequirementState, ReviewState};
use super::{PhaseState, PhaseStatus, TaskRole, TaskState, TaskStatus, TaskStep, WorkflowState, WorkflowStatus};
use crate::usage::format_usd;
use std::collections::HashMap;

/// A list with more agents than this is one line.
pub const FOLD_ABOVE: usize = 3;

/// One task with the agents that check its work, the last look first.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry<'a> {
    pub task: &'a TaskStatus,
    pub checkers: Vec<&'a TaskStatus>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Line<'a> {
    Task(Entry<'a>),
    /// The agents of one task with a list, what needs somebody first.
    List { name: &'a str, tasks: Vec<Entry<'a>> },
}

/// Who has to look first: 0 what waits for the owner, then what the orchestrator decides, what failed, what runs, what
/// waits, what is over.
fn rank(t: &TaskStatus) -> u8 {
    match (&t.ask, &t.state) {
        (Some(a), _) if a.owner => 0,
        (Some(_), _) => 1,
        (None, TaskState::Failed { .. }) => 2,
        (None, TaskState::Running) => 3,
        (None, TaskState::Waiting) => 4,
        _ => 5,
    }
}

/// The lines of a phase: tasks in the order of the plan, long lists as one line, checkers below their task. What needs
/// somebody or failed comes first; the rest keeps its place, so that lines do not jump while people read them.
pub fn lines(phase: &PhaseStatus) -> Vec<Line<'_>> {
    let mut checkers: HashMap<&str, Vec<&TaskStatus>> = HashMap::new();
    let mut lists: HashMap<&str, usize> = HashMap::new();
    let known = |name: &str| phase.tasks.iter().any(|t| t.name == name && t.role != TaskRole::Checker);
    for t in &phase.tasks {
        let Some(of) = t.of.as_deref() else { continue };
        if t.role != TaskRole::Checker {
            *lists.entry(of).or_default() += 1;
        } else if checkers.contains_key(of) || known(of) {
            checkers.entry(of).or_default().insert(0, t);
        }
    }
    let mut out: Vec<Line> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for t in &phase.tasks {
        if t.role == TaskRole::Checker && t.of.as_deref().is_some_and(|of| checkers.contains_key(of)) {
            continue;
        }
        let entry = Entry { task: t, checkers: checkers.get(t.name.as_str()).cloned().unwrap_or_default() };
        let list = t.of.as_deref().filter(|of| t.role != TaskRole::Checker && lists[of] > FOLD_ABOVE);
        match list.map(|of| (of, at.get(of).copied())) {
            None => out.push(Line::Task(entry)),
            Some((_, Some(i))) => {
                if let Line::List { tasks, .. } = &mut out[i] {
                    tasks.push(entry);
                }
            }
            Some((of, None)) => {
                at.insert(of, out.len());
                out.push(Line::List { name: of, tasks: vec![entry] });
            }
        }
    }
    for l in &mut out {
        if let Line::List { tasks, .. } = l {
            tasks.sort_by_key(|e| rank(e.task));
        }
    }
    out.sort_by_key(|l| match l {
        Line::Task(e) => rank(e.task).min(3),
        Line::List { tasks, .. } => tasks.first().map_or(3, |e| rank(e.task).min(3)),
    });
    out
}

/// Somebody has to decide about a task of this phase, or it runs: its lines are shown without a click.
pub fn is_open(phase: &PhaseStatus) -> bool { phase.state == PhaseState::Running || phase.tasks.iter().any(|t| t.ask.is_some()) }

/// "23 of 40, 2 failed": the agents of a list, or of a phase. The bool: something failed.
pub fn count<'a>(tasks: impl IntoIterator<Item = &'a TaskStatus>) -> (String, bool) {
    let (mut all, mut done, mut failed, mut asked, mut without) = (0, 0, 0, 0, 0);
    for t in tasks {
        all += 1;
        match &t.state {
            _ if t.ask.is_some() => asked += 1,
            TaskState::Done { .. } => done += 1,
            TaskState::Failed { .. } => failed += 1,
            TaskState::Skipped | TaskState::Cancelled => without += 1,
            _ => {}
        }
    }
    let mut out = format!("{done} of {all}");
    for (n, what) in [(asked, "to decide"), (failed, "failed"), (without, "not done")] {
        if n > 0 {
            out.push_str(&format!(", {n} {what}"));
        }
    }
    (out, failed + asked > 0)
}

/// What stands at the end of a phase's line. `orchestrator`: its name with the `@`.
pub fn phase_words(phase: &PhaseStatus, to_write: bool, orchestrator: &str) -> (String, bool) {
    if phase.tasks.is_empty() {
        let words = if to_write { format!("{orchestrator} writes its tasks") } else { "written when the results before it are in".into() };
        return (words, false);
    }
    count(phase.tasks.iter().filter(|t| t.role != TaskRole::Checker))
}

/// The phase whose tasks the orchestrator has to write now ([`super::graph::to_plan`], from what clients have).
pub fn to_write(w: &WorkflowStatus) -> Option<usize> {
    let i = w.phases.iter().position(|p| p.tasks.is_empty()).filter(|_| !w.state.is_finished())?;
    w.phases[..i].iter().flat_map(|p| &p.tasks).all(TaskStatus::is_settled).then_some(i)
}

/// The tasks that wait for the owner. Those with the same trouble are one question with one answer.
pub fn owner_asks(w: &WorkflowStatus) -> Vec<Vec<&TaskStatus>> {
    let mut out: Vec<Vec<&TaskStatus>> = Vec::new();
    for t in w.tasks().filter(|_| !w.state.is_finished()) {
        let Some(a) = t.ask.as_ref().filter(|a| a.owner) else { continue };
        let same = |g: &&mut Vec<&TaskStatus>| g[0].ask.as_ref().is_some_and(|b| b.fault == a.fault && b.why == a.why) && may_accept(g[0]) == may_accept(t);
        match out.iter_mut().find(same) {
            Some(g) => g.push(t),
            None => out.push(vec![t]),
        }
    }
    out
}

/// Has it a result that can be taken as it is? (Without an agent there is none.)
pub fn may_accept(t: &TaskStatus) -> bool { t.agent.is_some() }

/// "api", "api and types", "api, types and 3 more".
pub fn names(tasks: &[&TaskStatus]) -> String {
    let n = |i: usize| tasks[i].name.as_str();
    match tasks.len() {
        0 => String::new(),
        1 => n(0).into(),
        2 => format!("{} and {}", n(0), n(1)),
        3 => format!("{}, {} and {}", n(0), n(1), n(2)),
        more => format!("{}, {} and {} more", n(0), n(1), more - 2),
    }
}

/// Glyph-free words for the state of a task: "Running", "Checking", "Decide", "Done".
pub fn state_word(t: &TaskStatus) -> &'static str {
    match (&t.state, t.step) {
        _ if t.ask.is_some() => "Undecided",
        (TaskState::Waiting, _) => "Waiting",
        (TaskState::Running, _) if t.queued => "Waiting",
        (TaskState::Running, TaskStep::Check) => "Checking",
        (TaskState::Running, TaskStep::Review) => "In review",
        (TaskState::Running, TaskStep::Merge) => "Merging",
        (TaskState::Running, _) => "Running",
        (TaskState::Done { .. }, _) => "Done",
        (TaskState::Failed { .. }, _) => "Failed",
        (TaskState::Skipped, _) => "Skipped",
        (TaskState::Cancelled, _) => "Cancelled",
    }
}

/// What it says about itself in one line: why it failed, what it does or waits for, what came of it, else its goal.
pub fn about(t: &TaskStatus) -> String {
    let line = |s: &str| s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_string();
    let said = match (&t.ask, &t.state) {
        (Some(a), _) => line(&a.why),
        (None, TaskState::Failed { error }) => line(error),
        (None, TaskState::Done { summary }) => line(summary),
        (None, _) => t.note.as_deref().map(line).unwrap_or_default(),
    };
    if said.is_empty() { line(&t.goal) } else { said }
}

/// Short marks behind a task: "2nd agent", "checked" or "not checked", "holds".
pub fn marks(t: &TaskStatus) -> Vec<String> {
    let mut out = Vec::new();
    // Engine notes say it too, while it runs.
    if let Some(n) = nth_agent(t.tried.len()).filter(|n| !t.note.as_deref().is_some_and(|x| x.contains(n.as_str())) || t.state.is_finished()) {
        out.push(n);
    }
    let changed = t.changed.as_ref().is_some_and(|c| c.files > 0);
    match &t.check {
        Some(c) if c.passed => out.push("checked".into()),
        Some(_) if t.step != TaskStep::Check || t.state.is_finished() => out.push("check fails".into()),
        None if t.is_done() && changed => out.push("not checked".into()),
        _ => {}
    }
    match t.review.as_ref().map(|r| (r.state, r.open)) {
        Some((ReviewState::Passed, _)) => out.push("holds".into()),
        Some((ReviewState::Open, n)) if n > 0 => out.push(format!("{n} open")),
        Some((ReviewState::Unchecked, _)) => out.push("nobody could look".into()),
        _ => {}
    }
    out
}

/// "Reviews proved 7 defects, 1 open". The bool: some are open. `None`: nothing was proved.
pub fn findings_words(w: &WorkflowStatus) -> Option<(String, bool)> {
    let proved = w.findings.iter().filter(|f| f.state != FindingState::Refuted).count();
    if proved == 0 {
        return None;
    }
    let open = w.findings.iter().filter(|f| matches!(f.state, FindingState::Open | FindingState::Claimed)).count();
    let what = if proved == 1 { "defect" } else { "defects" };
    Some((format!("Reviews proved {proved} {what}, {}", if open == 0 { "none open".into() } else { format!("{open} open") }), open > 0))
}

pub fn finding_word(s: FindingState) -> &'static str {
    match s {
        FindingState::Open => "open",
        FindingState::Claimed => "repaired, not looked at yet",
        FindingState::Fixed => "fixed",
        FindingState::Refuted => "not real",
        FindingState::LeftOut => "in work that was left out",
        FindingState::Other => "unknown",
    }
}

/// "5 of 6 requirements shown to be met". The bool: one was shown not to be.
pub fn requirements_words(w: &WorkflowStatus) -> Option<(String, bool)> {
    let n = |s: RequirementState| w.requirements.iter().filter(|r| r.state == s).count();
    let all = w.requirements.len();
    let what = if all == 1 { "requirement" } else { "requirements" };
    (all > 0).then(|| (format!("{} of {all} {what} shown to be met", n(RequirementState::Met)), n(RequirementState::Open) > 0))
}

pub fn requirement_word(s: RequirementState) -> &'static str {
    match s {
        RequirementState::Met => "met",
        RequirementState::Open => "not met",
        RequirementState::Dropped => "does not apply",
        RequirementState::Unchecked => "nobody has looked yet",
    }
}

/// "$12.40", with the budget when there is one: "$12.40 of $50.00". `None`: nothing the owner pays.
pub fn cost_words(w: &WorkflowStatus, with_budget: bool) -> Option<String> {
    let s = &w.spend;
    let mut out = (s.micro_usd > 0).then(|| format!("{}{}", if s.estimated { "~" } else { "" }, format_usd(s.micro_usd)))?;
    if let Some(b) = w.budget_micro_usd.filter(|_| with_budget) {
        out.push_str(&format!(" of {}", format_usd(b)));
    }
    Some(out)
}

/// "Phase 2 of 4: build".
pub fn progress_words(w: &WorkflowStatus, name: bool) -> String {
    match w.state {
        WorkflowState::Running => {
            let n = (w.current_phase + 1).min(w.phases.len());
            let name = w.phases.get(w.current_phase).filter(|_| name).map(|p| format!(": {}", p.name)).unwrap_or_default();
            format!("Phase {n} of {}{name}", w.phases.len())
        }
        WorkflowState::Done => "Done".into(),
        WorkflowState::Failed => "Failed".into(),
        WorkflowState::Cancelled => "Cancelled".into(),
    }
}

/// In a worker's own chat: whom it works for, and on what.
pub fn works_for(w: &WorkflowStatus, t: &TaskStatus, orchestrator: &str) -> String {
    match (t.role, &t.of) {
        (TaskRole::Checker, Some(of)) => format!("Checks the work of {of} for {orchestrator}"),
        (TaskRole::Checker | TaskRole::Reviewer, _) => format!("Looks at the whole result of {} for {orchestrator}", w.name),
        (TaskRole::Fixer, _) => format!("Repairs what a review of {} proved, for {orchestrator}", w.name),
        _ => format!("Works for {orchestrator}: {}, {}", w.name, t.name),
    }
}

#[cfg(test)]
mod tests {
    use super::super::faults::{TaskAsk, TaskFault, TaskTry};
    use super::super::review::{FindingLine, RequirementLine, Severity, TaskReview};
    use super::super::{TaskChange, TaskCheck, WorkflowSpend};
    use super::*;
    use crate::ids::AgentId;

    fn task(name: &str, state: TaskState) -> TaskStatus { TaskStatus { name: name.into(), goal: format!("{name} is done"), state, ..Default::default() } }
    fn done() -> TaskState { TaskState::Done { summary: "\n It works.\nMore".into() } }
    fn asked(name: &str, of: Option<&str>, owner: bool, why: &str) -> TaskStatus {
        TaskStatus {
            of: of.map(Into::into),
            agent: Some(AgentId::new()),
            ask: Some(TaskAsk { fault: TaskFault::CheckFailed, why: why.into(), owner, since_ms: 1 }),
            ..task(name, TaskState::Failed { error: why.into() })
        }
    }
    fn of(list: &str, i: usize, state: TaskState) -> TaskStatus { TaskStatus { of: Some(list.into()), ..task(&format!("{list}-{i}"), state) } }
    fn shape(p: &PhaseStatus) -> Vec<String> {
        let one = |e: &Entry| format!("{}{}", e.task.name, e.checkers.iter().map(|c| format!("/{}", c.name)).collect::<String>());
        lines(p)
            .iter()
            .map(|l| match l {
                Line::Task(e) => one(e),
                Line::List { name, tasks } => format!("{name}[{}]", tasks.iter().map(one).collect::<Vec<_>>().join(" ")),
            })
            .collect()
    }

    #[test]
    fn a_long_list_is_one_line_with_what_needs_somebody_first_and_checkers_are_below_their_task() {
        let check = |name: &str, on: &str| TaskStatus { role: TaskRole::Checker, of: Some(on.into()), ..task(name, done()) };
        let mut p = PhaseStatus { tasks: vec![task("docs", done()), check("check-docs", "docs"), check("check-docs-2", "docs")], ..Default::default() };
        p.tasks.extend([of("h", 1, done()), of("h", 2, TaskState::Waiting), of("h", 3, TaskState::Running), check("check-h-3", "h-3"), of("h", 4, TaskState::Failed { error: "x".into() })]);
        p.tasks.extend((1..=3).map(|i| of("few", i, done())));
        assert_eq!(shape(&p), ["h[h-4 h-3/check-h-3 h-2 h-1]", "docs/check-docs-2/check-docs", "few-1", "few-2", "few-3"]);
        p.tasks.push(asked("late", None, true, "why"));
        assert_eq!(shape(&p)[0], "late");
        // A checker whose task is not there is a line of its own, never lost.
        let p = PhaseStatus { tasks: vec![check("check-x", "x")], ..Default::default() };
        assert_eq!(shape(&p), ["check-x"]);
    }

    #[test]
    fn counts_say_what_failed_and_what_is_to_decide() {
        let tasks = [task("a", done()), task("b", TaskState::Running), task("c", TaskState::Failed { error: "x".into() }), asked("d", None, false, "y"), task("e", TaskState::Skipped)];
        assert_eq!(count(&tasks), ("1 of 5, 1 to decide, 1 failed, 1 not done".into(), true));
        assert_eq!(count(&tasks[..2]), ("1 of 2".into(), false));
        let mut w = WorkflowStatus { phases: vec![PhaseStatus { tasks: tasks[..1].to_vec(), ..Default::default() }, PhaseStatus::default()], ..Default::default() };
        assert_eq!(to_write(&w), Some(1));
        assert_eq!(phase_words(&w.phases[1], true, "@atlas").0, "@atlas writes its tasks");
        w.phases[0].tasks[0].state = TaskState::Running;
        assert_eq!(to_write(&w), None);
    }

    #[test]
    fn the_same_trouble_is_one_question() {
        let tasks = vec![asked("a", None, true, "no net"), asked("b", None, true, "no net"), asked("c", None, false, "no net"), asked("d", None, true, "other"), asked("e", None, true, "no net"), asked("f", None, true, "no net")];
        let mut w = WorkflowStatus { phases: vec![PhaseStatus { tasks, ..Default::default() }], ..Default::default() };
        let said: Vec<String> = owner_asks(&w).iter().map(|g| names(g)).collect();
        assert_eq!(said, ["a, b and 2 more", "d"]);
        // One that never had an agent has nothing to accept: another question.
        w.phases[0].tasks[0].agent = None;
        assert_eq!(owner_asks(&w).len(), 3);
        w.state = WorkflowState::Cancelled;
        assert!(owner_asks(&w).is_empty());
    }

    #[test]
    fn a_task_says_what_it_does_and_how_far_it_is_proved() {
        let mut t = task("a", TaskState::Running);
        assert_eq!((about(&t).as_str(), state_word(&t), marks(&t).len()), ("a is done", "Running", 0));
        t.note = Some("fresh agents look at it (1 of at most 3)".into());
        t.step = TaskStep::Review;
        t.check = Some(TaskCheck { passed: true, tail: String::new(), ms: 5 });
        t.tried.push(TaskTry::new(AgentId::new(), TaskFault::Crashed, "x", None, 1));
        assert_eq!((about(&t).as_str(), state_word(&t)), ("fresh agents look at it (1 of at most 3)", "In review"));
        assert_eq!(marks(&t), ["2nd agent", "checked"]);
        t.state = done();
        t.review = Some(TaskReview { state: ReviewState::Passed, ..Default::default() });
        assert_eq!((about(&t).as_str(), marks(&t).join(" ")), ("It works.", "2nd agent checked holds".into()));
        // Nothing was run: said only where there was something to check.
        let mut t = task("b", done());
        assert!(marks(&t).is_empty());
        t.changed = Some(TaskChange { files: 2, ..Default::default() });
        assert_eq!(marks(&t), ["not checked"]);
    }

    #[test]
    fn findings_requirements_money_and_whom_an_agent_works_for() {
        let f = |state| FindingLine { id: "F1".into(), title: "x".into(), place: String::new(), severity: Severity::Blocker, state, task: None };
        let r = |state| RequirementLine { text: "x".into(), state };
        let mut w = WorkflowStatus { name: "csv".into(), ..Default::default() };
        assert_eq!((findings_words(&w), requirements_words(&w), cost_words(&w, true)), (None, None, None));
        w.findings = vec![f(FindingState::Open), f(FindingState::Fixed), f(FindingState::Refuted)];
        w.requirements = vec![r(RequirementState::Met), r(RequirementState::Unchecked)];
        w.spend = WorkflowSpend { micro_usd: 12_400_000, ..Default::default() };
        w.budget_micro_usd = Some(50_000_000);
        assert_eq!(findings_words(&w), Some(("Reviews proved 2 defects, 1 open".into(), true)));
        assert_eq!(requirements_words(&w), Some(("1 of 2 requirements shown to be met".into(), false)));
        assert_eq!((cost_words(&w, false).unwrap(), cost_words(&w, true).unwrap()), ("$12.40".into(), "$12.40 of $50.00".into()));
        let mut t = task("import-api", TaskState::Running);
        assert_eq!(works_for(&w, &t, "@atlas"), "Works for @atlas: csv, import-api");
        t.role = TaskRole::Checker;
        t.of = Some("import-api".into());
        assert_eq!(works_for(&w, &t, "@atlas"), "Checks the work of import-api for @atlas");
    }
}
