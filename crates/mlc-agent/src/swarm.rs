//! The words of a workflow (docs/specs/pragma-engine.md §9): what its agents are told first, what they are told on the way,
//! the message that wakes the orchestrator, and the closing report.
//!
//! Everything is made from the plan as it is now, its status, the ledger and the agents' reports ([`View`]), so mlcd writes
//! the same message again after a restart. The fixed parts live in `prompts/swarm.md`; what the orchestrator itself is
//! taught is `prompts/pragma.md` (`preset.rs`).

use crate::preset::{render, segment};
use mlc_protocol::usage::format_usd;
use mlc_protocol::workflow::faults::nth_agent;
use mlc_protocol::workflow::graph::{self, Need};
use mlc_protocol::workflow::review::{Severity, Verdict, CRITIC_ANGLE};
use mlc_protocol::workflow::steer::Questions;
use mlc_protocol::workflow::{clip, faults};
use mlc_protocol::{
    FindingState, Ledger, LedgerItem, Millis, PhaseState, RequirementState, ReviewState, TaskRole, TaskSpec, TaskState, TaskStatus, WorkflowSpec, WorkflowState, WorkflowStatus,
};

const SWARM: &str = include_str!("../prompts/swarm.md");

/// The file at the top of the copy of an agent that looks: what was changed. mlcd writes it; the copy is never merged.
pub const CHANGES_FILE: &str = "WORKFLOW_CHANGES.diff";

/// Reports passed on in full, up to this many; more are one line each.
const PASSED_IN_FULL: usize = 8;
const PASSED_CHARS: usize = 2_000;
const PASSED_LINE_CHARS: usize = 240;
const PASSED_ALL_CHARS: usize = 16_000;
/// The report of the agent whose work is looked at.
const SUBJECT_CHARS: usize = 4_000;
/// Evidence of a finding in a message.
const EVIDENCE_CHARS: usize = 900;
/// The closing report, and the message that asks the orchestrator.
const REPORT_CHARS: usize = 23_800;
const REPORT_SUMMARY_CHARS: [usize; 5] = [1_500, 700, 300, 120, 60];

fn at_name(name: &str) -> String { if name.starts_with('@') { name.to_string() } else { format!("@{name}") } }

fn one_line(s: &str, max: usize) -> String { clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), max) }

/// The first line that says something.
fn first_line(s: &str, max: usize) -> String { one_line(s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default(), max) }

fn s(n: usize) -> &'static str { if n == 1 { "" } else { "s" } }

/// "14m 20s".
fn took(ms: Millis) -> String {
    let s = ms / 1000;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

// ───────────────────────────────── short messages to one agent ─────────────────────────────────

/// Its turn ended (steps used up) after it got further.
pub const CONTINUE: &str = "Your turn ended, your task has not. Go on where you stopped. Call finish_task when it is done.";
/// Its turn ended without a step further and without a report.
pub const NUDGE: &str = "You ended your turn without finish_task. Go on with your task, or call finish_task (start the summary with \"FAILED:\" if it cannot be done).";
/// It is back after an error, a restart, a pause or the online limit.
pub const GO_ON: &str = "You are back after an interruption. Look at your files, go on with your task where you stopped, and do not repeat finished steps. Call finish_task when it is done (start the summary with \"FAILED:\" if it cannot be done).";
/// It said done, its task writes files, and its branch has no change.
pub const NO_CHANGE: &str = "You reported done, but your branch has no change. If you did the work, look where it is and commit it. If you did not, do it now. If nothing had to change, call finish_task with a summary that starts with \"FAILED:\" and says why.";
/// It answered the owner with finish_task while its task is open.
pub const NOT_YOUR_TASK: &str = "You answered the owner. Your task is still open: go on with it, and call finish_task when it is done.";
/// Under a message of a person or an agent to one that waits for a place, or whose workflow is paused: it answers now.
pub const STANDS_STILL: &str = "(Your task stands still for now: its workflow is paused, or as many agents work as may at once. Answer this message. Do not go on with your task before you are told to, unless this message asks for it.)";
/// The most messages an agent of a workflow may post in rooms.
pub const MAX_POSTS: u8 = 10;
pub const POSTS_OVER: &str = "You have posted 10 messages in this task, the most an agent of a workflow may. Nobody is woken by them. Put the rest into your report (finish_task).";

/// It made the same call again and again. `call`: the tool and the start of its input.
pub fn looped(call: &str, times: usize) -> String {
    format!("You made the same call {times} times and changed nothing in between: {}. Its answer will not change. Say in one sentence what you expected and what came, then try something else, or call finish_task with \"FAILED:\" and what is in the way.", one_line(call, 200))
}

/// `finish_task` refused its report again and again. `why`: what it said the last time.
pub fn refused(why: &str, times: usize) -> String {
    format!("finish_task refused your report {times} times, and the last answer was: {}\nThe same report is refused again. Do first what this asks for, then call finish_task with every field it names. If you cannot, call finish_task with a summary that starts with \"FAILED:\" and says what is in the way: that is always taken.", one_line(why, 600))
}

/// Its check failed: `round` of `rounds` times it may repair it.
pub fn check_failed(command: &str, exit: i32, tail: &str, round: u8, rounds: u8) -> String {
    format!(
        "Your report says done, but `{command}` fails in your working copy (exit code {exit}, repair {round} of {rounds}):\n\n{}\n\nFind the cause and fix the code, not the check. Run it yourself before you report again. If the check itself is wrong, call finish_task with \"FAILED:\" and say why.",
        clip(tail, 3_000)
    )
}

/// Its finished work met what others merged first. `files`: the path, and whose change it is ("@api: \"add the route\"").
pub fn conflict(merge: &str, files: &[(String, String)]) -> String {
    let list: Vec<String> = files.iter().take(20).map(|(f, who)| if who.is_empty() { format!("- `{f}`") } else { format!("- `{f}` ({})", one_line(who, 160)) }).collect();
    let more = if files.len() > 20 { format!("\n- and {} more", files.len() - 20) } else { String::new() };
    format!(
        "Your work is finished, but others were merged first and changed the same places in {} file{}:\n{}{more}\nNothing is lost. The newest state is being merged into YOUR branch (merge `{merge}`), and you decide, because you know your change.\n\
1. merge_conflicts shows the versions of each file. Usually both changes are wanted: settle each conflict with resolve_conflict, or write the combined file with your edit tools and pick = combined. Take one side only when it already holds the other. For a lock file or a generated file pick incoming, then generate it again.\n\
2. finish_merge, then run your check again: it has to pass on the combined state.\n\
3. finish_task again, with one line on how you combined them.\n\
Do not undo the work of others. If both cannot be right, follow the owner's newest words, else the side that was checked, and say in your report what contradicted what.",
        files.len(),
        s(files.len()),
        list.join("\n")
    )
}

/// The merge of its work was done by others or by itself, and is over: used when only the report is missing.
pub const MERGED_REPORT: &str = "The merge into your branch is finished. Run your check on the combined state, then call finish_task with one line on how you combined the changes.";

// ───────────────────────────────── what the words are made from ─────────────────────────────────

/// A workflow as it is now.
pub struct View<'a> {
    /// The orchestrator's name.
    pub orchestrator: &'a str,
    /// The living plan: every task that was added is in it.
    pub spec: &'a WorkflowSpec,
    pub status: &'a WorkflowStatus,
    pub ledger: &'a Ledger,
    /// The name of a task's agent, when it has one.
    pub agent: &'a dyn Fn(&str) -> Option<String>,
    /// The whole `finish_task` summary of a task's agent, when it has reported (the status holds only its start).
    pub report: &'a dyn Fn(&str) -> Option<String>,
}

impl View<'_> {
    fn me(&self) -> String { at_name(self.orchestrator) }

    fn who(&self, task: &str) -> Option<String> { (self.agent)(task).map(|n| at_name(&n)) }

    /// What a task's agent said, or why there is nothing.
    fn said(&self, t: &TaskStatus) -> String {
        match &t.state {
            TaskState::Done { summary } => (self.report)(&t.name).unwrap_or_else(|| summary.clone()),
            TaskState::Failed { error } => error.clone(),
            _ => t.note.clone().unwrap_or_default(),
        }
    }

    // ───────────────────────────── the first message of an agent ─────────────────────────────

    /// The first message of the agent of `task`. `takes_over`: its branch goes on from the work of the agent before it (else
    /// a second agent starts from the orchestrator's branch).
    pub fn brief(&self, task: &str, takes_over: bool) -> Option<String> {
        let (t, i) = (self.spec.task(task)?, self.spec.phase_of(task)?);
        let mut out = format!("Task from {} (workflow \"{}\", phase {}/{} \"{}\", task \"{task}\").", self.me(), self.spec.name, i + 1, self.spec.phases.len(), self.spec.phases[i].name);
        let mut part = |title: &str, text: String| {
            if !text.trim().is_empty() {
                out.push_str(&format!("\n\n## {title}\n{}", text.trim()));
            }
        };
        let asked = self.requirements();
        match t.role {
            TaskRole::Checker => {
                part("What the owner asked for (this task is one part of it)", asked);
                part("What every agent of this workflow knows", self.spec.context.clone());
                part("The work you look at", self.subject(t, i));
                part("Your angle", t.item.clone().unwrap_or_default());
                part("Raised before", self.to_rule(task));
                part("The agent before you", self.taken_over(task, false));
            }
            TaskRole::Reviewer => {
                let critic = t.item.as_deref() == Some(CRITIC_ANGLE);
                if !critic {
                    part("What the owner asked for", asked);
                }
                part("What every agent of this workflow knew", self.spec.context.clone());
                part("What was built", self.built());
                part("Your angle", if critic { segment(SWARM, "critic").to_string() } else { t.item.clone().unwrap_or_default() });
                part("Known already, do not report it again", self.known(task));
                part(if critic { "The requirements to rule on" } else { "Raised before" }, self.to_rule(task));
                part("The agent before you", self.taken_over(task, false));
            }
            TaskRole::Fixer => {
                part("What the owner asked for", asked);
                part("What every agent of this workflow knew", self.spec.context.clone());
                part("What you repair", self.to_repair(t));
                part("You take this task over", self.taken_over(task, takes_over));
            }
            _ => {
                part("What the owner asked for (your task is one part of it)", asked);
                part("What every agent of this workflow knows", self.spec.context.clone());
                part("Your task", self.task(t, i));
                part("You take this task over", self.taken_over(task, takes_over));
                part("What was proved about the work before yours", self.proved(task));
                part("What was done before you", self.before(t, i));
            }
        }
        let ids = self.ids(task);
        let name = match t.role {
            TaskRole::Checker => "check",
            TaskRole::Reviewer => "review",
            TaskRole::Fixer => "fix",
            _ => "work",
        };
        out.push_str("\n\n");
        out.push_str(&render(segment(SWARM, name), &[("o", self.orchestrator.trim_start_matches('@')), ("ids", &ids)]));
        if t.role == TaskRole::Worker {
            if self.spec.is_listed_from(t) {
                out.push_str("\n- Your report feeds other agents, one per entry of `items` in finish_task. Each gets its entry and your report, so make every entry complete in one line. The same thing twice is one entry. Nothing to list: [].");
            }
            out.push_str("\n- `replan` in finish_task is only for this: you found that the plan of the OTHERS is wrong (an interface that cannot work, work that nobody has). Say what has to change. It stops the workflow before the next phase.");
        }
        Some(out)
    }

    fn requirements(&self) -> String { self.spec.requirements.iter().enumerate().map(|(i, r)| format!("R{}. {}\n", i + 1, r.trim())).collect() }

    fn ids(&self, task: &str) -> String { self.ledger.given(task).iter().map(|i| i.id.as_str()).collect::<Vec<_>>().join(", ") }

    fn task(&self, t: &TaskSpec, phase: usize) -> String {
        let mut out = format!("Goal: {}\n\n{}\n\nDone when: {}", t.goal.trim(), t.task.trim(), t.acceptance.trim());
        if let Some(c) = &t.check {
            out.push_str(&format!("\nAfter you report, Malachite runs `{}` in your working copy: only exit code 0 counts as done. Run it yourself before you report.", c.trim()));
        }
        if self.spec.phases[phase].review.as_ref().is_some_and(|r| r.rounds > 0) {
            out.push_str("\nThen an agent that did none of it tries to prove your work wrong, and you get what it proves.");
        }
        match t.writes.as_deref() {
            Some([]) => out.push_str("\nYou only report: try what you need in your own copy, none of it is merged. Everything worth keeping goes into your report."),
            Some(w) => out.push_str(&format!("\nChange only: {}. Other agents change the rest at the same time. If something else has to change, say so in your report.", ticked(w, w.len()))),
            None => out.push_str("\nOther agents work at the same time: change only what your task names."),
        }
        out
    }

    fn taken_over(&self, task: &str, takes_over: bool) -> String {
        let Some(last) = self.status.task(task).and_then(|t| t.tried.last()) else { return String::new() };
        let copy = if self.spec.task(task).is_some_and(|t| t.role.looks()) {
            "You start anew. Report with finish_task what you see, also when it is little."
        } else if takes_over {
            "What it did is on your branch. Read it first, keep what is right, repair or remove the rest."
        } else {
            "Its work is not in your copy. Do not repeat its approach without knowing why it failed."
        };
        format!("The agent before you {}: {}\n{copy}", last.fault.words(), one_line(&last.why, 1_000))
    }

    /// For a second agent: findings about the work it takes over or replaces.
    fn proved(&self, task: &str) -> String {
        let about: Vec<&LedgerItem> = self.ledger.items.iter().filter(|i| i.about.as_deref() == Some(task) && matches!(i.state, FindingState::Open | FindingState::Claimed)).collect();
        if about.is_empty() {
            return String::new();
        }
        let ids = self.ids(task);
        let answer = if ids.is_empty() { String::new() } else { format!("Answer each of {ids} in `answers` of finish_task.") };
        format!("{}Your work must not have these: whoever looks at it next rules on them. {answer}", about.into_iter().map(finding).collect::<String>())
    }

    /// What the tasks it stands on have reported.
    fn before(&self, t: &TaskSpec, phase: usize) -> String {
        if let (Some(from), Some(_)) = (&t.each_from, &t.item) {
            let who = self.who(from).unwrap_or_else(|| format!("`{from}`"));
            let said = self.status.task(from).map(|r| self.said(r)).unwrap_or_default();
            return format!("Your part was reported by {who}, an agent like you: a claim, not an order. Its whole report:\n{}", clip(&said, PASSED_CHARS));
        }
        let mut rows: Vec<&TaskStatus> = Vec::new();
        for need in graph::needs_of(self.spec, phase, t) {
            // Without a word about it: the phase right before.
            let passes = |i: usize| self.spec.phases[i].pass_results && (t.needs.is_some() || i + 1 == phase);
            match need {
                Need::Phase(i) if !passes(i) => {}
                Need::Phase(i) => rows.extend(self.status.phases[i].tasks.iter().filter(|r| r.role != TaskRole::Checker)),
                Need::Task(n) => rows.extend(self.status.tasks().filter(|r| r.name == n || (r.role == TaskRole::Worker && r.of.as_deref() == Some(&n)))),
            }
        }
        rows.retain(|r| r.state.is_finished());
        if rows.is_empty() {
            return String::new();
        }
        let whole = "In full: read_channel with channel \"spawned\", thread = the agent's name.";
        let name = |r: &TaskStatus| self.who(&r.name).filter(|w| w[1..] != r.name).map_or_else(|| r.name.clone(), |w| format!("{} ({w})", r.name));
        let line = |r: &TaskStatus, max: usize, short: bool| {
            let said = self.said(r);
            let mut said = if short { first_line(&said, max) } else { clip(&said, max) };
            // It reads "wrote X" and would look for a file that is not there.
            if let Some(c) = r.changed.as_ref().filter(|c| !c.unrecorded.is_empty()) {
                said.push_str(&format!(" (You do not have {}: the project ignores it, so it was not committed.)", ticked(&c.unrecorded, 4)));
            }
            match r.state {
                TaskState::Done { .. } => format!("- {}: {said}", name(r)),
                TaskState::Failed { .. } => format!("- {} FAILED: {said}", name(r)),
                _ => format!("- {}: not done{}", name(r), if said.is_empty() { String::new() } else { format!(" ({said})") }),
            }
        };
        if rows.len() <= PASSED_IN_FULL {
            let each = PASSED_CHARS.min(PASSED_ALL_CHARS / rows.len());
            return format!("Claims, not facts: check what you rely on. {whole}\n{}", rows.iter().map(|r| line(r, each, false)).collect::<Vec<_>>().join("\n"));
        }
        rows.sort_by_key(|r| r.is_done());
        let each = PASSED_LINE_CHARS.min(PASSED_ALL_CHARS / rows.len());
        format!("One line each ({}). Claims, not facts: check what you rely on. {whole}\n{}", mlc_protocol::plural(rows.len(), "agent"), rows.iter().map(|r| line(r, each, true)).collect::<Vec<_>>().join("\n"))
    }

    /// The task somebody did, and what it says about it.
    fn subject(&self, t: &TaskSpec, phase: usize) -> String {
        let Some(of) = t.of.as_deref().and_then(|n| self.spec.task(n)) else { return String::new() };
        let who = self.who(&of.name).unwrap_or_else(|| "Another agent".into());
        let mut out = format!("{who} did this task and says it is done.\nGoal: {}\n\n{}\n\nDone when: {}", of.goal.trim(), of.task.trim(), of.acceptance.trim());
        if let Some(said) = (self.report)(&of.name) {
            out.push_str(&format!("\n\nWhat it says (claims):\n{}", clip(&said, SUBJECT_CHARS)));
        }
        if t.round > 1 {
            let most = self.status.task(&of.name).and_then(|r| r.review.as_ref()).map_or(t.round, |r| r.rounds);
            out.push_str(&format!("\n\nThis is look {} of at most {most}: the work was repaired since the last one. A new blocker is only what the repair broke, or an acceptance that is not met.", t.round));
        }
        let others: Vec<String> = self.spec.phases[phase].tasks.iter().filter(|x| x.role == TaskRole::Worker && x.name != of.name).map(|x| x.name.clone()).collect();
        if !others.is_empty() {
            out.push_str(&format!("\n\nOthers do these at the same time, so what is missing of them is no defect here: {}{}.", others.iter().take(30).cloned().collect::<Vec<_>>().join(", "), if others.len() > 30 { ", …" } else { "" }));
        }
        out
    }

    /// What the plan has produced, a line per task.
    fn built(&self) -> String {
        let mut out = format!("Goal: {}", self.spec.goal.trim());
        let rows: Vec<&TaskStatus> = self.status.tasks().filter(|t| t.role == TaskRole::Worker && !self.spec.task(&t.name).is_some_and(TaskSpec::reports_only)).collect();
        let each = PASSED_LINE_CHARS.min(PASSED_ALL_CHARS / rows.len().max(1));
        for t in rows {
            out.push_str(&match &t.state {
                TaskState::Done { .. } => format!("\n- {}: {}", t.name, first_line(&self.said(t), each)),
                _ => format!("\n- {}: NOT done{}", t.name, Some(first_line(&self.said(t), each)).filter(|x| !x.is_empty()).map(|x| format!(" ({x})")).unwrap_or_default()),
            });
        }
        out.push_str("\nThese are claims.");
        out
    }

    /// Findings that are settled, or that others have to rule on.
    fn known(&self, task: &str) -> String {
        let word = |i: &LedgerItem| match i.state {
            FindingState::Fixed => "fixed",
            FindingState::Refuted => "not real",
            FindingState::Claimed => "said to be fixed",
            _ => "open",
        };
        self.ledger.items.iter().filter(|i| !i.is_requirement() && i.state != FindingState::LeftOut && i.with.as_deref() != Some(task)).take(40).map(|i| format!("- {} ({}): {}{}\n", i.id, word(i), clip(&i.title, 160), place(i))).collect()
    }

    /// What this agent has to rule on.
    fn to_rule(&self, task: &str) -> String {
        let given = self.ledger.given(task);
        if given.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if !given.iter().all(|i| i.is_requirement()) {
            out.push_str("Rule on each by your own evidence, not by what its author says:\n");
        }
        for i in given {
            out.push_str(&finding(i));
            out.extend(claim(i).map(|c| format!("{c}\n")));
        }
        out
    }

    fn to_repair(&self, t: &TaskSpec) -> String {
        let mut out = String::from("Agents that attacked the finished result proved this:\n");
        for i in self.ledger.given(&t.name) {
            out.push_str(&finding(i));
            if i.reopened > 0 {
                out.push_str("  It was repaired before, and it is still there: the cause is somewhere else than the last repair looked.\n");
            }
        }
        if let Some(files) = t.writes.as_ref().filter(|f| !f.is_empty()) {
            out.push_str(&format!("Change only {} and their tests: others repair other files right now. If the right fix is elsewhere, answer \"open\" and say what is needed there.", ticked(files, files.len())));
        }
        out
    }

    /// The agent of `task` goes on: fresh agents proved something, and it has to answer each of it.
    pub fn send_back(&self, task: &str) -> String {
        let given = self.ledger.given(task);
        let mut out = format!("Agents that did none of it tried to prove your work on \"{task}\" wrong. This stands:\n");
        for i in &given {
            out.push_str(&finding(i));
            if i.upheld {
                out.push_str("  You said that it is not real, and another agent confirmed it: fix it.\n");
            }
        }
        out.push_str(&format!(
            "Reproduce each one first. If it is real, fix the cause, not the symptom, and add a test that fails without your fix. If it is not real, change nothing and show why. What is only minor: fix it where that is safe and quick.\n\
Then check your whole task against its acceptance again, and call finish_task with one entry in `answers` for each of {}. An agent that has not seen your reasoning judges them.",
            self.ids(task)
        ));
        out
    }

    // ───────────────────────────── to the orchestrator ─────────────────────────────

    /// One line about a task for the orchestrator: who did it, what it changed, how it was proved, what it says.
    fn row(&self, t: &TaskStatus, each: usize) -> String {
        let mut facts: Vec<String> = Vec::new();
        if let Some(w) = self.who(&t.name) {
            facts.push(w);
        }
        if let Some(n) = nth_agent(t.tried.len()) {
            facts.push(n);
        }
        let looks = t.role.looks();
        if let Some(c) = t.changed.as_ref().filter(|_| !looks) {
            facts.push(if c.files == 0 { "changed nothing".into() } else { format!("{} file{}, +{} -{}", c.files, s(c.files as usize), c.added, c.removed) });
            if !c.outside.is_empty() {
                facts.push(format!("also changed {} outside its task", ticked(&c.outside, 4)));
            }
            if !c.unrecorded.is_empty() {
                facts.push(format!("wrote {}, which the project ignores: on no branch, only in its working copy", ticked(&c.unrecorded, 4)));
            }
        }
        if t.is_done() && !looks {
            let spec = self.spec.task(&t.name);
            let checked = t.check.as_ref().is_some_and(|c| c.passed);
            let review = t.review.as_ref().map(|r| r.state);
            match review {
                Some(ReviewState::Passed) => facts.push("held against fresh agents".into()),
                Some(ReviewState::Open) => facts.push("findings STAND".into()),
                Some(ReviewState::Unchecked) => facts.push("nobody could look at it".into()),
                _ => {}
            }
            if checked && let Some(c) = spec.and_then(|s| s.check.as_ref()) {
                facts.push(format!("`{}` passes", one_line(c, 80)));
            } else if review != Some(ReviewState::Passed) && !spec.is_some_and(TaskSpec::reports_only) {
                facts.push("NOT checked".into());
            }
        }
        let facts = if facts.is_empty() { String::new() } else { format!(" ({})", facts.join("; ")) };
        let words = |x: &str| if x.is_empty() { String::new() } else { format!(": {x}") };
        match &t.state {
            TaskState::Done { .. } => format!("\n- {}{facts}{}", t.name, words(&clip(&self.said(t), each))),
            TaskState::Failed { error } => format!("\n- {}{facts} FAILED{}", t.name, words(&clip(error, each.max(300)))),
            TaskState::Cancelled => format!("\n- {}{facts}: stopped", t.name),
            TaskState::Skipped if t.waived => format!("\n- {}{facts}: {}", t.name, t.note.as_deref().unwrap_or("left out")),
            TaskState::Skipped => format!("\n- {}: not started{}", t.name, t.note.as_deref().map(|n| format!(" ({n})")).unwrap_or_default()),
            TaskState::Running => format!("\n- {}{facts}: still runs", t.name),
            TaskState::Waiting => format!("\n- {}: not started", t.name),
        }
    }

    /// The rows of a phase: what failed first, tasks of one list under one line.
    fn rows(&self, tasks: &[&TaskStatus], each: usize) -> String {
        let mut out = String::new();
        let mut lists: Vec<&str> = Vec::new();
        let rank = |t: &TaskStatus| match t.state {
            TaskState::Failed { .. } => 0,
            TaskState::Skipped | TaskState::Cancelled => 1,
            _ => 2,
        };
        let mut sorted: Vec<&TaskStatus> = tasks.iter().copied().filter(|t| t.role != TaskRole::Checker).collect();
        sorted.sort_by_key(|t| rank(t));
        for t in sorted {
            if let Some(of) = t.of.as_deref()
                && !lists.contains(&of)
            {
                lists.push(of);
                let all: Vec<&&TaskStatus> = tasks.iter().filter(|x| x.role == TaskRole::Worker && x.of.as_deref() == Some(of)).collect();
                if all.len() > 3 {
                    out.push_str(&format!("\n- {of}: {} of {} done", all.iter().filter(|x| x.is_done()).count(), all.len()));
                }
            }
            out.push_str(&self.row(t, each));
        }
        out
    }

    fn so_far(&self, now: Millis) -> String {
        let (done, all) = self.status.progress();
        let sp = &self.status.spend;
        let cost = if sp.micro_usd > 0 { format!(", {}{}", format_usd(sp.micro_usd), if sp.estimated { " (est.)" } else { "" }) } else { String::new() };
        format!("{done} of {all} tasks done, {}, {}{cost}", mlc_protocol::plural(sp.agents as usize, "agent"), took(now.saturating_sub(self.status.created_ms)))
    }

    /// Why the orchestrator is needed, one short clause each.
    fn wanted(&self, q: &Questions) -> Vec<String> {
        let decide = q.tasks.len();
        let mut why: Vec<String> = Vec::new();
        if decide > 0 {
            why.push(format!("{decide} task{} need{} a decision", s(decide), if decide == 1 { "s" } else { "" }));
        }
        if !q.replan.is_empty() {
            why.push(format!("{} agent{} found that the plan has to change", q.replan.len(), s(q.replan.len())));
        }
        if let Some(i) = q.plan {
            why.push(format!("phase {} \"{}\" has no tasks yet", i + 1, self.spec.phases[i].name));
        }
        why
    }

    /// The orchestrator ended its turn and [`View::ask`] is not answered. `last`: after this one the owner is asked.
    pub fn remind(&self, q: &Questions, last: bool) -> String {
        let st = self.status;
        let mut out = format!("Your workflow \"{}\" ({}) still waits for your answer: {}. What happened is in the message before.\nAnswer now with steer_workflow:", st.name, st.id, self.wanted(q).join("; "));
        if !q.tasks.is_empty() {
            out.push_str(&format!("\n- `decide`: `retry`, `accept` or `skip` for each of {}.", ticked(&q.tasks, 12)));
        }
        if let Some(i) = q.plan {
            out.push_str(&format!("\n- `phases`: everything that should still run, phase \"{}\" with its tasks ([] when nothing more should).", self.spec.phases[i].name));
        }
        if q.tasks.is_empty() && q.plan.is_none() {
            out.push_str("\n- `phases` when the plan has to change; a call with nothing in it when it can stay as it is.");
        }
        out.push_str("\nIf only the owner can decide, ask the owner and say what you would do.");
        if last {
            out.push_str(" This is the last reminder: after it the owner is asked.");
        }
        out
    }

    /// The message that asks the orchestrator: what it has to decide or to write, what was done since `since` (when it was
    /// told last), what is still planned, and how to answer.
    pub fn ask(&self, q: &Questions, since: Millis, now: Millis) -> String {
        let st = self.status;
        let decide = q.tasks.len();
        let why = self.wanted(q);
        let goes_on = st.tasks().any(|t| t.state == TaskState::Running);
        let mut head = format!("Your workflow \"{}\" ({}) needs you: {}.{}\nGoal: {}\n{}.", st.name, st.id, why.join("; "), if goes_on { " The other agents go on." } else { " Nothing runs until you answer." }, st.goal, self.so_far(now));

        if decide > 0 {
            head.push_str("\n\nTo decide:");
        }
        // Many that fail alike have one cause.
        for p in &st.phases {
            if let Some((who, why)) = faults::shared_failure(p) {
                head.push_str(&format!("\n{} tasks failed the same way ({}): {}\nLook for the ONE cause first (your branch, the check, a command, the environment), fix it, commit, then retry them.", who.len(), who.iter().take(12).cloned().collect::<Vec<_>>().join(", "), one_line(&why, 300)));
            }
        }
        for t in q.tasks.iter().filter_map(|n| st.task(n)) {
            let Some(a) = &t.ask else { continue };
            let who = self.who(&t.name).map(|w| format!(" ({w}{})", nth_agent(t.tried.len()).map(|n| format!(", {n}")).unwrap_or_default())).unwrap_or_default();
            let whole = if a.fault == faults::TaskFault::GaveUp { (self.report)(&t.name) } else { None };
            head.push_str(&format!("\n- {}{who} {}: {}", t.name, a.fault.words(), clip(whole.as_deref().unwrap_or(&a.why), 1_200)));
            if let Some(c) = t.check.as_ref().filter(|c| !c.passed && !c.tail.trim().is_empty()) {
                head.push_str(&format!("\n  Its check printed: {}", one_line(&c.tail, 600)));
            }
            for i in self.ledger.unsettled(&t.name) {
                head.push_str(&format!("\n  {}{}", finding(i).trim(), claim(i).map(|c| format!("\n{c} Nobody has looked since.")).unwrap_or_default()));
            }
            let needed: Vec<&str> = self.spec.tasks().filter(|x| x.needs.iter().flatten().any(|n| *n == t.name || Some(n.as_str()) == t.of.as_deref())).map(|x| x.name.as_str()).collect();
            if !needed.is_empty() {
                head.push_str(&format!("\n  Needed by: {}.", needed.iter().take(12).copied().collect::<Vec<_>>().join(", ")));
            }
        }
        for t in q.replan.iter().filter_map(|n| st.task(n)) {
            head.push_str(&format!("\n\nThe plan has to change, says {}: {}", self.who(&t.name).unwrap_or_else(|| t.name.clone()), clip(t.replan.as_deref().unwrap_or_default(), 1_200)));
        }

        let mut tail = String::new();
        let next: Vec<String> = self
            .spec
            .phases
            .iter()
            .enumerate()
            .filter(|(i, p)| p.tasks.is_empty() || st.phases.get(*i).is_some_and(|p| p.state == PhaseState::Waiting))
            .map(|(i, p)| format!("\n- Phase {} \"{}\": {} ({})", i + 1, p.name, one_line(&p.goal, 200), if p.tasks.is_empty() { "no tasks yet".to_string() } else { p.tasks.iter().take(8).map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ") + if p.tasks.len() > 8 { ", …" } else { "" } }))
            .collect();
        if !next.is_empty() {
            tail.push_str(&format!("\n\nStill planned:{}", next.join("")));
        }
        tail.push_str("\n\nWhat is done is merged into your branch. Judge it before you go on: open the files that matter, run the checks, hold it against the requirements. Whole reports: read_channel with channel \"spawned\", thread = the agent's name.\nThen answer with steer_workflow:");
        if decide > 0 {
            tail.push_str("\n- `decide`: for each task `retry` (find the cause first, then say in `note` what was wrong or missing; the same words fail the same way), `accept` or `skip`.");
        }
        match q.plan {
            Some(i) => tail.push_str(&format!("\n- `phases`: everything that should still run, in order. Phase \"{}\" needs its tasks now: write them from what you learned.", self.spec.phases[i].name)),
            None => tail.push_str("\n- `phases`, only when the plan has to change: everything that should still run, in order. Without it the plan goes on as it stands."),
        }
        tail.push_str("\n- `context`: what you decided, for every agent that starts later.");

        let news: Vec<&TaskStatus> = st.tasks().filter(|t| t.state.is_finished() && t.ask.is_none() && t.role != TaskRole::Checker && t.finished_ms.is_some_and(|f| f > since)).collect();
        let done = |each: usize| if news.is_empty() { String::new() } else { format!("\n\nDone since you last heard:{}", self.rows(&news, each)) };
        fit(|each| format!("{head}{}{tail}", done(each)))
    }

    /// The closing report, from a workflow whose tasks have all ended (its state is already the final one).
    pub fn closing(&self, c: &Closing) -> String {
        let more: String = c.more.iter().map(|m| format!("\n{}", m.trim())).collect();
        fit(|each| format!("{}{}{more}{}", self.closing_head(c), self.closing_body(each), self.closing_end(c)))
    }

    fn closing_head(&self, c: &Closing) -> String {
        let st = self.status;
        let count = self.so_far(st.finished_ms.unwrap_or(st.created_ms));
        let stands = self.ledger.blockers(None);
        let mut out = format!("Workflow \"{}\" ({}) ", st.name, st.id);
        out.push_str(&match st.state {
            WorkflowState::Cancelled => format!("was cancelled {}: {count}.", c.stopped.unwrap_or("by the owner")),
            WorkflowState::Failed => match st.phases.iter().position(|p| p.state == PhaseState::Failed) {
                Some(i) => format!("failed in phase {} \"{}\": {count}.", i + 1, st.phases[i].name),
                None => format!("failed: {count}."),
            },
            _ if !stands.is_empty() => format!("is done, but {} proven defect{} still OPEN: {count}.", stands.len(), if stands.len() == 1 { " is" } else { "s are" }),
            _ => format!("is done: {count}."),
        });
        let findings: Vec<&LedgerItem> = self.ledger.items.iter().filter(|i| !i.is_requirement()).collect();
        if !findings.is_empty() {
            let n = |f: FindingState| findings.iter().filter(|i| i.state == f).count();
            let left_out = match n(FindingState::LeftOut) {
                0 => String::new(),
                n => format!(", {n} in work that is not in the result"),
            };
            out.push_str(&format!("\nAgents that did none of the work proved {} defect{}: {} fixed, {} not real, {} open{left_out}.", findings.len(), s(findings.len()), n(FindingState::Fixed), n(FindingState::Refuted), n(FindingState::Open)));
        }
        if !stands.is_empty() {
            out.push_str("\nOPEN (confirm each one, then fix it, start a workflow for it, or tell the owner):");
            for i in stands.iter().take(20) {
                let about = i.about.as_deref().map(|t| format!("  Task: {t}.\n")).unwrap_or_default();
                out.push_str(&format!("\n{}", format!("{}{about}", finding(i)).trim_end()));
            }
        }
        let claimed: Vec<&str> = findings.iter().filter(|i| i.state == FindingState::Claimed).map(|i| i.id.as_str()).collect();
        if !claimed.is_empty() {
            out.push_str(&format!("\nSaid to be fixed, but nobody looked again: {}.", claimed.join(", ")));
        }
        if !st.requirements.is_empty() {
            let n = |r: RequirementState| st.requirements.iter().filter(|x| x.state == r).count();
            out.push_str(&format!("\nThe owner's requirements: {} of {} shown to be met.", n(RequirementState::Met), st.requirements.len()));
            for (i, r) in st.requirements.iter().enumerate().filter(|(_, r)| r.state != RequirementState::Met) {
                let text = clip(&r.text, 160);
                out.push_str(&match r.state {
                    RequirementState::Open => format!("\n- R{} NOT met: \"{text}\". {}", i + 1, self.ledger.item(&format!("R{}", i + 1)).map(|x| one_line(&x.evidence, 400)).unwrap_or_default()),
                    RequirementState::Dropped => format!("\n- R{} does not apply, says the agent that looked: \"{text}\"", i + 1),
                    _ => format!("\n- R{} was checked by nobody: \"{text}\"", i + 1),
                });
            }
        }
        out
    }

    fn closing_body(&self, each: usize) -> String {
        let st = self.status;
        let mut out = String::new();
        for (i, p) in st.phases.iter().enumerate() {
            let state = match p.state {
                PhaseState::Done => "done",
                PhaseState::Failed if st.state == WorkflowState::Cancelled => "stopped",
                PhaseState::Failed => "failed",
                PhaseState::Waiting | PhaseState::Running => "not started",
            };
            out.push_str(&format!("\nPhase {} \"{}\": {state}", i + 1, p.name));
            if p.state != PhaseState::Waiting {
                out.push_str(&self.rows(&p.tasks.iter().collect::<Vec<_>>(), each));
            }
        }
        for n in &st.notes {
            out.push_str(&format!("\nNote: {}", one_line(n, 400)));
        }
        out
    }

    fn closing_end(&self, c: &Closing) -> String {
        let st = self.status;
        let mut out = String::new();
        if !c.unmerged.is_empty() {
            let (shown, more) = (c.unmerged.iter().take(20).cloned().collect::<Vec<_>>().join(", "), if c.unmerged.len() > 20 { ", …" } else { "" });
            out.push_str(&format!("\nNot merged into your branch: {shown}{more}. What they did, finished or not, is on these branches; the owner can merge them."));
        }
        out.push_str("\nWhole reports: read_channel with channel \"spawned\", thread = the agent's name.");
        if st.state == WorkflowState::Cancelled && c.by_owner {
            out.push_str("\nThe owner stopped it. Do not go on with it, neither with other agents nor by yourself: say in a few words what is there, and wait for the owner.");
            return out;
        }
        if !c.pragma {
            out.push_str("\nPragma is off now, so you cannot start another workflow: finish what is missing yourself, or tell the owner.");
        }
        let looked = st.tasks().any(|t| t.role == TaskRole::Reviewer && t.is_done());
        match st.state {
            WorkflowState::Done => {
                out.push_str("\nNow judge it yourself: go through the owner's requirements one by one and run the checks. Then tell the owner, for each one, what is done and how it was checked, what is open, and what nobody checked.");
                if !looked && st.tasks().any(|t| t.changed.as_ref().is_some_and(|c| c.files > 0)) {
                    out.push_str(" No fresh agent has looked at the whole result: do not call it finished before you have used it.");
                }
            }
            _ => out.push_str("\nDecide what to do next: finish it yourself, start a new workflow for what is missing with changed briefs, or tell the owner what stands and what does not."),
        }
        out
    }
}

/// What the engine knows besides the status when a workflow ends.
#[derive(Clone, Debug, Default)]
pub struct Closing<'a> {
    /// Who stopped a cancelled one: "by the owner", "by you (cancel_workflow)".
    pub stopped: Option<&'a str>,
    pub by_owner: bool,
    /// Branches with work that was not merged: "agent/api-x1y2 (@api)".
    pub unmerged: &'a [String],
    /// More sentences for the end of the report (a merge that still waits, work after a report).
    pub more: &'a [String],
    /// The orchestrator is still on Pragma.
    pub pragma: bool,
}

/// The longest text that fits: summaries shrink first; the rooms have them in full.
fn fit(make: impl Fn(usize) -> String) -> String {
    let mut text = String::new();
    for each in REPORT_SUMMARY_CHARS {
        text = make(each);
        if text.chars().count() <= REPORT_CHARS {
            return text;
        }
    }
    // Lines go from the middle: the start says how it stands, the end what to do.
    let all: Vec<&str> = text.lines().collect();
    let tail: Vec<&str> = all.iter().rev().take(14).rev().copied().collect();
    let room = REPORT_CHARS.saturating_sub(tail.iter().map(|l| l.chars().count() + 1).sum::<usize>() + 60);
    let mut out = String::new();
    let mut n = 0;
    for l in &all[..all.len() - tail.len()] {
        let len = l.chars().count() + 1;
        if n + len > room {
            break;
        }
        n += len;
        out.push_str(l);
        out.push('\n');
    }
    clip(&format!("{out}… (shortened: workflow_status has every task)\n{}", tail.join("\n")), REPORT_CHARS)
}

fn place(i: &LedgerItem) -> String { if i.place.is_empty() { String::new() } else { format!(" [{}]", clip(&i.place, 160)) } }

/// A finding or a requirement with its evidence, as one entry of a list.
fn finding(i: &LedgerItem) -> String {
    if i.is_requirement() {
        let missing = if i.evidence.is_empty() { String::new() } else { format!("\n  Shown not to be met: {}", one_line(&i.evidence, EVIDENCE_CHARS)) };
        return format!("- {}: {}{missing}\n", i.id, i.title.trim());
    }
    let severity = if i.severity == Severity::Blocker { "blocker" } else { "minor" };
    let evidence = if i.evidence.is_empty() { String::new() } else { format!("\n  Evidence: {}", clip(&i.evidence, EVIDENCE_CHARS).replace('\n', "\n  ")) };
    format!("- {} [{severity}]{}: {}{evidence}\n", i.id, if i.place.is_empty() { String::new() } else { format!(" {}", clip(&i.place, 200)) }, i.title.trim())
}

/// What its author, or who repaired it, says about a finding.
fn claim(i: &LedgerItem) -> Option<String> {
    let c = i.claim.as_ref()?;
    let says = match c.status {
        Verdict::Fixed => "fixed",
        Verdict::Refuted => "not real",
        Verdict::Open => "real, and not fixed",
    };
    Some(format!("  Its author says: {says}. {}", one_line(&c.evidence, EVIDENCE_CHARS)))
}

/// "`a`, `b` and 3 more".
pub fn ticked(paths: &[String], most: usize) -> String {
    let shown = paths.iter().take(most).map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
    match paths.len().saturating_sub(most) {
        0 => shown,
        n => format!("{shown} and {n} more"),
    }
}

#[cfg(test)]
mod tests;
