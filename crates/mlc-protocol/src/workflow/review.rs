//! Findings, what an agent reports, and the rounds of a review (docs/specs/pragma-engine.md §7).
//!
//! The rule: nobody's "done" counts until an agent that did not do the work has tried to prove it wrong and showed what
//! it saw. Nobody is asked "pass or fail?". An agent that looks reports [`Finding`]s with evidence, and the verdict
//! follows from them: no open blocker, it holds. Who did the work *claims* (fixed, or not real), and the next fresh
//! agent *rules*, so neither side can settle a finding alone. The [`Ledger`] keeps them all.
//!
//! Two places, one machine:
//!
//! * [`step`]: a phase with a review. A task whose agent has reported gets fresh agents, one per angle; what they prove
//!   goes back to its agent; then others look again. Only then is its work merged.
//! * [`close`]: the whole result, after the last phase. What is proved goes to repairers, grouped so that no two of them
//!   touch the same file; then new agents look again, until nothing is left or the rounds are used up.

use super::graph::{self, add_tasks, follow, names};
use super::{
    MAX_ANGLES, MAX_ITEM_CHARS, MAX_STATUS_TEXT, MAX_TASKS, PhaseSpec, TaskRole, TaskSpec, TaskState, TaskStep, WorkflowSpec, WorkflowState, WorkflowStatus, clip, free_name, normalize, one_line, slug_of,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// How a task is attacked when its phase names no angle.
pub const TASK_ANGLE: &str = "Use it for real: build it, run its acceptance and its tests yourself, then try what its author does not mention (empty, huge, malformed, repeated, interrupted, two at once).";
/// How the whole result is attacked when the workflow names no angle.
pub const RESULT_ANGLES: &[&str] = &[
    "Use the result the way the owner will: build it, run it, do each thing it promises from start to end, and look at what really comes out.",
    "Break it: malformed, empty, huge and hostile input, the same thing twice and two at once, a stop in the middle and a start after it, and what worked before this change.",
];
/// The angle of the agent that rules on the owner's requirements, one by one.
pub const CRITIC_ANGLE: &str = "The owner's words, one requirement at a time.";

/// The start of the note (`WorkflowStatus::notes`) of a workflow whose reviews the owner has turned off in Settings.
pub const REVIEWS_OFF: &str = "The owner turned off the reviews by fresh agents";

/// Effort of the agents that look at one task, that look at the whole result, and that repair (again: a finding that came
/// back after a repair).
pub const CHECK_EFFORT: &str = "xhigh";
pub const REVIEW_EFFORT: &str = "max";
pub const FIX_EFFORT: &str = "high";
pub const FIX_AGAIN_EFFORT: &str = "max";

/// Findings in one report, and in one workflow.
pub const MAX_FINDINGS: usize = 20;
pub const MAX_LEDGER: usize = 200;
/// Repairers of one round.
pub const MAX_FIXERS: usize = 8;
/// Evidence is what was seen, not that something was seen.
pub const MIN_EVIDENCE_CHARS: usize = 20;
/// Evidence kept of a finding.
const MAX_EVIDENCE_CHARS: usize = 1_200;
/// A finding that came back this often gets no more agents: it is reported.
const STUCK: u8 = 2;
/// A summary that starts with this says that the task cannot be done.
pub const FAILED_MARK: &str = "FAILED:";

// ───────────────────────────────── what an agent reports ─────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The task, its acceptance or a requirement is not met, something that worked is broken, or data is at risk.
    #[default]
    Blocker,
    /// Everything else that is worth a line.
    #[serde(other)]
    Minor,
}

impl Severity {
    /// The words models use for it.
    pub fn read(s: &str) -> Option<Severity> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "blocker" | "blocking" | "critical" | "high" | "major" | "severe" => Severity::Blocker,
            "minor" | "low" | "medium" | "nit" | "trivial" | "info" => Severity::Minor,
            _ => return None,
        })
    }
}

/// A defect an agent showed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// One sentence.
    pub title: String,
    /// `path:line`, or the command.
    #[serde(rename = "where", default)]
    pub place: String,
    /// The command and what it printed, or the lines and the input that breaks them.
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub severity: Severity,
}

/// What an agent says about a finding or a requirement it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// It is gone (a requirement: it is met).
    Fixed,
    /// It is not real.
    Refuted,
    /// It is real and still there (a requirement: it is not met).
    Open,
}

impl Verdict {
    pub fn read(s: &str) -> Option<Verdict> {
        Some(match s.trim().to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "fixed" | "met" | "done" | "resolved" | "gone" => Verdict::Fixed,
            "refuted" | "not_real" | "invalid" | "false" | "wrong" => Verdict::Refuted,
            "open" | "unmet" | "not_met" | "not_fixed" | "still_open" | "real" => Verdict::Open,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// `F3`, `R2`.
    pub id: String,
    pub status: Verdict,
    #[serde(default)]
    pub evidence: String,
}

/// What a workflow's agent gives `finish_task`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReport {
    pub summary: String,
    /// `None`: the field was missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings: Option<Vec<Finding>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answer>,
    /// The list another task starts its agents from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<String>>,
    /// The plan of the others has to change, and how.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replan: Option<String>,
}

impl TaskReport {
    /// A report that is only words (an agent that was started before the fields existed).
    pub fn of_summary(summary: &str) -> Self { Self { summary: summary.trim().to_string(), ..Self::default() } }

    /// The task cannot be done, and why.
    pub fn gave_up(&self) -> Option<String> {
        let s = self.summary.trim();
        let mark = s.get(..FAILED_MARK.len()).filter(|h| h.eq_ignore_ascii_case(FAILED_MARK))?;
        let why = s[mark.len()..].trim();
        Some(if why.is_empty() { "it said the task cannot be done, without a reason".into() } else { why.to_string() })
    }
}

/// What `finish_task` asks of one agent besides the summary. It stays the same for the agent's whole life: a Claude Code
/// session reads its tools once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskForm {
    pub role: TaskRole,
    /// Another task starts one agent per item this one reports.
    pub items: bool,
}

impl TaskForm {
    pub fn of(spec: &WorkflowSpec, task: &TaskSpec) -> Self { Self { role: task.role, items: spec.is_listed_from(task) } }

    /// Is the report complete? `given`: what this agent has to answer ([`Ledger::given`]). The error is for the agent,
    /// in the same turn: it can still look.
    pub fn check(&self, given: &[&LedgerItem], r: &TaskReport) -> Result<(), String> { self.check_again(given, &[], r) }

    /// [`TaskForm::check`] of an agent that has reported before and was sent back (its check failed): it may answer
    /// `answered` ([`Ledger::answered_by`]) once more, and need not.
    pub fn check_again(&self, given: &[&LedgerItem], answered: &[&LedgerItem], r: &TaskReport) -> Result<(), String> {
        if r.summary.trim().is_empty() {
            return Err("`summary` is empty: say in the first line how it went, then what you did and what you saw.".into());
        }
        if r.gave_up().is_some() {
            return Ok(());
        }
        if self.role.looks() {
            let Some(findings) = &r.findings else {
                return Err("`findings` is missing: give every defect you showed as {title, where, evidence, severity}, or [] when you looked and found none.".into());
            };
            if findings.len() > MAX_FINDINGS {
                return Err(format!("{} findings: report the {MAX_FINDINGS} that matter most, and name the rest in `summary`.", findings.len()));
            }
            for (i, f) in findings.iter().enumerate() {
                if f.title.trim().is_empty() {
                    return Err(format!("finding {}: `title` is empty. One sentence: what is wrong.", i + 1));
                }
                if f.evidence.trim().chars().count() < MIN_EVIDENCE_CHARS {
                    return Err(format!(
                        "finding {} (\"{}\"): show how you know: the command and what it printed, or the lines and the input that breaks them. A doubt you cannot show belongs in `summary`, not in `findings`.",
                        i + 1,
                        clip(&one_line(&f.title), 60)
                    ));
                }
            }
        }
        let ids = || given.iter().map(|g| g.id.as_str()).collect::<Vec<_>>().join(", ");
        for a in &r.answers {
            let Some(item) = given.iter().chain(answered).find(|g| g.id.eq_ignore_ascii_case(a.id.trim())) else {
                return Err(if given.is_empty() {
                    format!("`answers` names {}, but you were given nothing to answer: leave the field out.", clip(&a.id, 20))
                } else {
                    format!("`answers` names {}, which is not one of yours ({}).", clip(&a.id, 20), ids())
                });
            };
            if a.evidence.trim().chars().count() < MIN_EVIDENCE_CHARS {
                return Err(format!("{}: say how you know: what you ran and what it printed, or the lines that show it.", item.id));
            }
            if !self.role.looks() && item.upheld && a.status == Verdict::Refuted {
                return Err(format!("{}: you refuted it before, and an agent that had not seen your reasoning confirmed it. Fix it, or answer \"open\" and say what stops you.", item.id));
            }
        }
        let missing: Vec<&str> = given.iter().filter(|g| !r.answers.iter().any(|a| a.id.trim().eq_ignore_ascii_case(&g.id))).map(|g| g.id.as_str()).collect();
        if !missing.is_empty() {
            return Err(format!("you were given {} and did not answer {}: add {{id, status, evidence}} for each to `answers`.", ids(), missing.join(", ")));
        }
        if self.items {
            match &r.items {
                None => return Err("`items` is missing: other agents start from your list, one per entry. Give one complete line per entry, or [] when there is nothing.".into()),
                Some(l) if l.len() > MAX_TASKS => return Err(format!("`items` has {} entries, at most {MAX_TASKS}: every one starts an agent. Put what belongs together into one entry.", l.len())),
                Some(l) if l.iter().any(|i| i.trim().is_empty() || i.chars().count() > MAX_ITEM_CHARS) => {
                    return Err(format!("an entry of `items` is empty or longer than {MAX_ITEM_CHARS} characters: one complete line per entry, the details in `summary`."));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }
}

// ───────────────────────────────── the ledger ─────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingState {
    Open,
    /// Its author says it is fixed or not real; nobody has looked since.
    Claimed,
    /// A fresh agent saw that it is gone (a requirement: that it is met).
    Fixed,
    /// A fresh agent saw that it is not real.
    Refuted,
    /// It is about work that is not in the result: its task was skipped, stopped or given up.
    LeftOut,
    #[default]
    #[serde(other)]
    Other,
}

/// A finding (`F1`, …) or a requirement of the owner (`R1`, …: open until somebody shows that it is met).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub place: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub state: FindingState,
    /// The task whose work it is about; `None`: the whole result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// The angle that raised it: the next look from the same angle rules on it.
    #[serde(default)]
    pub by: String,
    /// What its author or a repairer said about it since the last ruling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Answer>,
    /// The task whose agent said that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimant: Option<String>,
    /// The agent (its task's name) that has to answer it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
    /// Its author refuted it once, and a fresh agent confirmed it: it cannot be refuted again.
    #[serde(default)]
    pub upheld: bool,
    /// Times it was still there after a repair.
    #[serde(default)]
    pub reopened: u8,
    /// A fresh agent has looked at it since it was raised (a requirement: at all).
    #[serde(default)]
    pub ruled: bool,
}

impl LedgerItem {
    pub fn is_requirement(&self) -> bool { self.id.starts_with('R') }

    /// It stands in the way: a proven defect, or a requirement that was shown not to be met.
    pub fn blocks(&self) -> bool { self.state == FindingState::Open && self.severity == Severity::Blocker && (self.ruled || !self.is_requirement()) }

    fn is_answered_by(&self, task: &str) -> bool { self.with.is_none() && self.claimant.as_deref() == Some(task) && matches!(self.state, FindingState::Open | FindingState::Claimed) }

    /// A proven defect that somebody says is gone, or not real, and nobody has looked again.
    fn is_only_claimed(&self) -> bool { self.state == FindingState::Claimed && self.severity == Severity::Blocker && !self.is_requirement() }
}

/// Every finding of a workflow and every requirement of the owner.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub items: Vec<LedgerItem>,
    /// Findings that were not kept because it was full.
    #[serde(default)]
    pub dropped: u32,
}

impl Ledger {
    pub fn new(requirements: &[String]) -> Self {
        let items = requirements.iter().enumerate().map(|(i, r)| LedgerItem { id: format!("R{}", i + 1), title: r.trim().to_string(), state: FindingState::Open, ..Default::default() }).collect();
        Self { items, dropped: 0 }
    }

    pub fn item(&self, id: &str) -> Option<&LedgerItem> { self.items.iter().find(|i| i.id == id) }

    /// What the agent of `task` has to answer now.
    pub fn given(&self, task: &str) -> Vec<&LedgerItem> { self.items.iter().filter(|i| i.with.as_deref() == Some(task)).collect() }

    /// What the agent of `task` has answered, and nobody has ruled on or was given since.
    pub fn answered_by(&self, task: &str) -> Vec<&LedgerItem> { self.items.iter().filter(|i| i.is_answered_by(task)).collect() }

    fn give(&mut self, ids: &[String], to: &str) {
        for i in self.items.iter_mut().filter(|i| ids.contains(&i.id)) {
            i.with = Some(to.to_string());
        }
    }

    /// The agent of `task` will not answer any more (it failed or was replaced by none).
    pub fn release(&mut self, task: &str) {
        for i in self.items.iter_mut().filter(|i| i.with.as_deref() == Some(task)) {
            i.with = None;
        }
    }

    /// Another agent takes the place of the one that `task` had. What that one said about findings is not what the author of
    /// the new work says, and who repairs in its place has the same to repair.
    pub fn replaced(&mut self, task: &TaskSpec) {
        let fixes = task.role == TaskRole::Fixer;
        let its = |i: &LedgerItem| i.claimant.as_deref() == Some(&task.name) || (!fixes && i.about.as_deref() == Some(&task.name));
        for i in self.items.iter_mut().filter(|i| i.claim.is_some() && matches!(i.state, FindingState::Open | FindingState::Claimed) && its(i)) {
            i.state = FindingState::Open;
            (i.claim, i.claimant) = (None, None);
            if fixes {
                i.with = Some(task.name.clone());
            }
        }
    }

    /// What was proved about work that will not be in the result is no defect of the result: nobody rules on it or repairs
    /// it any more. (A task that somebody still decides about is not over.)
    pub fn leave_out(&mut self, status: &WorkflowStatus) {
        let gone = |i: &LedgerItem| i.about.as_deref().and_then(|t| status.task(t)).is_some_and(|t| t.is_settled() && !t.is_done());
        for i in self.items.iter_mut().filter(|i| matches!(i.state, FindingState::Open | FindingState::Claimed) && gone(i)) {
            i.state = FindingState::LeftOut;
            (i.claim, i.claimant, i.with) = (None, None, None);
        }
    }

    /// Proven defects that stand: of one task's work, or all of them (requirements shown not to be met included).
    pub fn blockers(&self, about: Option<&str>) -> Vec<&LedgerItem> { self.items.iter().filter(|i| i.blocks() && about.is_none_or(|a| i.about.as_deref() == Some(a))).collect() }

    /// Proven defects of `task`'s work that nobody has seen to be gone: they stand, or its author says that they are settled
    /// and nobody has looked since.
    pub fn unsettled<'a>(&'a self, task: &'a str) -> impl Iterator<Item = &'a LedgerItem> { self.items.iter().filter(move |i| (i.blocks() || i.is_only_claimed()) && i.about.as_deref() == Some(task)) }

    /// Those of them that its author calls settled.
    fn only_claimed(&self, task: &str) -> Vec<String> { self.unsettled(task).filter(|i| i.is_only_claimed()).map(|i| i.id.clone()).collect() }

    /// Findings the next look has to rule on.
    fn unruled(&self, about: Option<&str>) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| !i.is_requirement() && matches!(i.state, FindingState::Open | FindingState::Claimed) && about.is_none_or(|a| i.about.as_deref() == Some(a)))
            .map(|i| i.id.clone())
            .collect()
    }

    /// Take in what the agent of `from` reported: claims of one that worked, rulings and new findings of one that looked.
    /// (The report was accepted by [`TaskForm::check`].)
    pub fn report(&mut self, from: &TaskSpec, r: &TaskReport) {
        let looks = from.role.looks();
        for a in &r.answers {
            let id = a.id.trim().to_ascii_uppercase();
            let Some(i) = self.items.iter_mut().find(|i| i.id == id && (i.with.as_deref() == Some(&from.name) || (!looks && i.is_answered_by(&from.name)))) else { continue };
            let evidence = clip(&a.evidence, MAX_EVIDENCE_CHARS);
            if !looks {
                i.state = if a.status == Verdict::Open { FindingState::Open } else { FindingState::Claimed };
                i.claim = Some(Answer { id, status: a.status, evidence });
                i.claimant = Some(from.name.clone());
                continue;
            }
            i.ruled = true;
            i.claimant = None;
            let claim = i.claim.take();
            match a.status {
                Verdict::Fixed => i.state = FindingState::Fixed,
                Verdict::Refuted => i.state = FindingState::Refuted,
                Verdict::Open => {
                    i.state = FindingState::Open;
                    i.reopened = i.reopened.saturating_add(u8::from(claim.is_some()));
                    i.upheld |= claim.is_some_and(|c| c.status == Verdict::Refuted);
                }
            }
            if i.is_requirement() || a.status == Verdict::Open {
                i.evidence = evidence;
            }
        }
        self.release(&from.name);
        if !looks {
            return;
        }
        let about = from.of.clone().filter(|_| from.role == TaskRole::Checker);
        let before = self.items.len();
        for f in r.findings.iter().flatten() {
            let key = |title: &str, place: &str| (normalize(title), files_in(place).into_iter().next());
            // Two tasks that fail alike ("the tests fail") have a defect each. Who looks at the whole result finds one that was
            // proved about a task again when it names the same file.
            let (_, file) = key(&f.title, &f.place);
            let mine = |i: &LedgerItem| !i.is_requirement() && i.state != FindingState::LeftOut && (i.about == about || (about.is_none() && file.is_some()));
            let same = self.items[..before].iter_mut().find(|i| mine(i) && key(&i.title, &i.place) == key(&f.title, &f.place));
            if let Some(i) = same {
                // Known and open: nothing new. Settled or claimed: it is still there.
                if i.state != FindingState::Open {
                    i.reopened = i.reopened.saturating_add(1);
                    i.upheld |= i.claim.take().is_some_and(|c| c.status == Verdict::Refuted) || i.state == FindingState::Refuted;
                    i.claimant = None;
                    i.state = FindingState::Open;
                    i.evidence = clip(&f.evidence, MAX_EVIDENCE_CHARS);
                }
                continue;
            }
            let found = self.items.iter().filter(|i| !i.is_requirement()).count();
            if found >= MAX_LEDGER {
                self.dropped = self.dropped.saturating_add(1);
                continue;
            }
            self.items.push(LedgerItem {
                id: format!("F{}", found + 1),
                title: clip(&one_line(&f.title), MAX_STATUS_TEXT),
                place: clip(&one_line(&f.place), MAX_STATUS_TEXT),
                evidence: clip(&f.evidence, MAX_EVIDENCE_CHARS),
                severity: f.severity,
                state: FindingState::Open,
                about: about.clone(),
                by: from.item.clone().unwrap_or_default(),
                ..Default::default()
            });
        }
    }

    /// Deal findings to the agents of the next look: each to the one with the angle that raised it, the others in turn.
    fn deal(&mut self, ids: &[String], lookers: &[TaskSpec]) {
        if lookers.is_empty() {
            return;
        }
        let mut turn = 0;
        for i in self.items.iter_mut().filter(|i| ids.contains(&i.id)) {
            let to = lookers.iter().find(|l| l.item.as_deref() == Some(i.by.as_str())).unwrap_or_else(|| {
                turn += 1;
                &lookers[(turn - 1) % lookers.len()]
            });
            i.with = Some(to.name.clone());
        }
    }

    /// Bring the findings in line with the tasks ([`Ledger::leave_out`]), and put what clients see into the status.
    pub fn show(&mut self, status: &mut WorkflowStatus) {
        self.leave_out(status);
        let line = |s: &str| clip(&one_line(s), 160);
        status.findings = self
            .items
            .iter()
            .filter(|i| !i.is_requirement())
            .map(|i| FindingLine { id: i.id.clone(), title: line(&i.title), place: line(&i.place), severity: i.severity, state: i.state, task: i.about.clone() })
            .collect();
        status.requirements = self
            .items
            .iter()
            .filter(|i| i.is_requirement())
            .map(|i| RequirementLine {
                text: clip(&one_line(&i.title), MAX_STATUS_TEXT),
                state: match i.state {
                    FindingState::Fixed => RequirementState::Met,
                    FindingState::Refuted => RequirementState::Dropped,
                    _ if i.ruled => RequirementState::Open,
                    _ => RequirementState::Unchecked,
                },
            })
            .collect();
        for t in status.phases.iter_mut().flat_map(|p| &mut p.tasks) {
            if let Some(r) = &mut t.review {
                r.open = self.unsettled(&t.name).filter(|i| i.blocks() || r.state == ReviewState::Open).count().min(u16::MAX.into()) as u16;
            }
        }
    }

    /// What stands, in groups that share no file: one repairer each, at most `most`. Smaller things in the same files go
    /// along; what came back again and again is left to the report.
    fn groups(&self, most: usize) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        let small = self.items.iter().filter(|i| i.state == FindingState::Open && !i.is_requirement() && !i.blocks());
        for (i, starts) in self.blockers(None).into_iter().filter(|i| i.reopened < STUCK).map(|i| (i, true)).chain(small.map(|i| (i, false))) {
            let files: BTreeSet<String> = if i.is_requirement() { BTreeSet::new() } else { files_in(&i.place).into_iter().collect() };
            // Findings without a file go together; a requirement is a piece of work of its own.
            let shares = |g: &Group| if files.is_empty() { !i.is_requirement() && g.files.is_empty() && !g.ids[0].starts_with('R') } else { !g.files.is_disjoint(&files) };
            let (with, mut rest): (Vec<Group>, Vec<Group>) = groups.into_iter().partition(shares);
            if starts || !with.is_empty() {
                let mut one = Group { ids: Vec::new(), files, again: false };
                for g in with {
                    one.join(g);
                }
                one.ids.push(i.id.clone());
                one.again |= i.reopened > 0;
                rest.push(one);
            }
            groups = rest;
        }
        while groups.len() > most.max(1) {
            groups.sort_by_key(|g| std::cmp::Reverse(g.ids.len()));
            let (a, b) = (groups.pop().expect("more than one"), groups.pop().expect("more than one"));
            let mut one = b;
            one.join(a);
            groups.push(one);
        }
        for g in &mut groups {
            g.ids.sort_by_key(|id| (id.starts_with('R'), id[1..].parse::<u32>().unwrap_or(u32::MAX)));
        }
        groups.sort_by(|a, b| a.ids.cmp(&b.ids));
        groups
    }
}

/// What one repairer gets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Group {
    ids: Vec<String>,
    files: BTreeSet<String>,
    /// One of them came back after a repair.
    again: bool,
}

impl Group {
    fn join(&mut self, other: Group) {
        self.ids.extend(other.ids);
        self.files.extend(other.files);
        self.again |= other.again;
    }
}

/// The files a place names: `src/api.rs:88`, "src/a.rs and `src/b.rs`".
fn files_in(place: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in place.split(|c: char| c.is_whitespace() || ",;()[]{}\"'`<>".contains(c)) {
        if word.contains("://") {
            continue;
        }
        // The line behind it: `:88`, `:88-90`, `:88:5`, `#L88`.
        let path = word.split_once("#L").map_or(word, |(p, _)| p);
        let path = match path.find(':') {
            Some(i) if path[i + 1..].chars().all(|c| c.is_ascii_digit() || c == '-' || c == ':') => &path[..i],
            _ => path,
        };
        let path = path.trim_end_matches(['.', ':']);
        let named = path.rsplit('/').next().and_then(|f| f.rsplit_once('.')).is_some_and(|(stem, ext)| !stem.is_empty() && (1..=8).contains(&ext.len()) && ext.chars().any(|c| c.is_ascii_alphabetic()) && ext.chars().all(|c| c.is_ascii_alphanumeric()));
        let deep = path.contains('/') && !path.starts_with('-') && path.len() > 2;
        if (named || deep) && !path.starts_with('/') {
            let p = graph::folded(path);
            if !p.is_empty() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

// ───────────────────────────────── what clients see ─────────────────────────────────

/// One finding without its evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingLine {
    pub id: String,
    pub title: String,
    #[serde(rename = "where", default)]
    pub place: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub state: FindingState,
    /// The task whose work it is about; `None`: the whole result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementState {
    /// A fresh agent used it and saw it work.
    Met,
    /// A fresh agent showed what is missing.
    Open,
    /// A fresh agent showed that it does not apply.
    Dropped,
    /// Nobody has looked yet.
    #[default]
    #[serde(other)]
    Unchecked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementLine {
    pub text: String,
    #[serde(default)]
    pub state: RequirementState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    /// Fresh agents look at it.
    Looking,
    /// Its agent repairs what they proved.
    Fixing,
    /// Nothing they could prove is left.
    Passed,
    /// Findings stand after the last look.
    Open,
    /// Nobody could look at it.
    Unchecked,
    #[default]
    #[serde(other)]
    Other,
}

/// How the review of one task stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReview {
    /// The look that runs, or comes next, from 1.
    pub look: u8,
    /// Most looks.
    pub rounds: u8,
    /// Blockers that stand now.
    #[serde(default)]
    pub open: u16,
    #[serde(default)]
    pub state: ReviewState,
}

// ───────────────────────────────── the rounds ─────────────────────────────────

/// What bounds a review besides the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The owner's most looks (`agents.pragma.review_rounds`); 0: no reviews.
    pub rounds: u8,
    /// Agents the workflow may still start (`agents.pragma.max_agents`). Counted down here.
    pub agents: usize,
}

/// What the engine has to do after a [`step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The agent of `task` goes on: it has to answer `ids` ([`Ledger::given`] holds them).
    SendBack { task: String, ids: Vec<String> },
    /// Blockers stand after the last look ([`super::faults::TaskFault::Refuted`]).
    Stands { task: String, ids: Vec<String> },
}

/// Where the work of `task` goes when what it reported holds so far: to the review of its phase, or to be merged.
pub fn after_check(spec: &WorkflowSpec, status: &WorkflowStatus, task: &str, rounds: u8) -> TaskStep {
    let wanted = spec.phase_of(task).and_then(|i| spec.phases[i].review.as_ref()).is_some_and(|r| r.rounds.min(rounds) > 0) && spec.task(task).is_some_and(|t| t.role == TaskRole::Worker);
    let over = status.task(task).and_then(|t| t.review.as_ref()).is_some_and(|r| matches!(r.state, ReviewState::Passed | ReviewState::Open | ReviewState::Unchecked));
    if wanted && !over { TaskStep::Review } else { TaskStep::Merge }
}

/// One step of every task in [`TaskStep::Review`]: start its look, or, once all who look have ended, decide. Call it
/// after every change; without one it does nothing.
pub fn step(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits) -> Vec<Effect> {
    let due: Vec<String> = status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Review).map(|t| t.name.clone()).collect();
    let mut out = Vec::new();
    for name in due {
        out.extend(step_one(spec, status, ledger, limits, &name));
    }
    ledger.show(status);
    out
}

fn step_one(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits, name: &str) -> Option<Effect> {
    let phase = spec.phase_of(name)?;
    let review = spec.phases[phase].review.clone().unwrap_or_default();
    let rounds = review.rounds.min(limits.rounds).max(1);
    // Looks are counted over the life of the task: after a new agent the next one has the next number.
    let before = spec.phases[phase].tasks.iter().filter(|t| t.role == TaskRole::Checker && t.of.as_deref() == Some(name)).map(|t| t.round).max().unwrap_or(0);
    let row = status.task_mut(name)?;
    let rv = row.review.get_or_insert(TaskReview { look: before + 1, rounds: before + rounds, open: 0, state: ReviewState::Looking });
    let (look, rounds) = (rv.look, rv.rounds);
    let of_look: Vec<String> = spec.phases[phase].tasks.iter().filter(|t| t.role == TaskRole::Checker && t.of.as_deref() == Some(name) && t.round == look).map(|t| t.name.clone()).collect();
    if of_look.is_empty() {
        let repaired = rv.state == ReviewState::Fixing;
        return start_look(spec, status, ledger, limits, name, repaired);
    }
    let ended: Vec<bool> = of_look.iter().filter_map(|n| status.task(n)).filter(|t| t.is_settled()).map(|t| t.is_done()).collect();
    if ended.len() < of_look.len() {
        return None;
    }
    // What was proved, and nobody has seen since: who had to rule on it failed. It stays as it was.
    let mut unseen: Vec<String> = ledger.items.iter().filter(|i| i.blocks() && i.with.as_ref().is_some_and(|w| of_look.contains(w))).map(|i| i.id.clone()).collect();
    unseen.extend(ledger.only_claimed(name));
    for n in &of_look {
        ledger.release(n);
    }
    let stands: Vec<&LedgerItem> = ledger.blockers(Some(name)).into_iter().filter(|i| !unseen.contains(&i.id)).collect();
    let hopeful = stands.iter().any(|i| i.reopened < STUCK);
    let stands: Vec<String> = stands.into_iter().map(|i| i.id.clone()).collect();
    if stands.is_empty() && unseen.is_empty() {
        let row = status.task_mut(name)?;
        row.review.as_mut()?.state = if ended.contains(&true) { ReviewState::Passed } else { ReviewState::Unchecked };
        row.step = TaskStep::Merge;
        row.note = None;
        if ended.contains(&true) && ended.contains(&false) {
            note(status, format!("Not every look at a task was finished, because an agent that looked failed ({name} was the first)."));
        }
        return None;
    }
    let rv = status.task_mut(name)?.review.as_mut()?;
    // Its author's word does not settle it, and nobody else has any: others look at the same once more.
    if look < rounds && stands.is_empty() {
        rv.look += 1;
        return start_look(spec, status, ledger, limits, name, true);
    }
    if look < rounds && hopeful {
        rv.look += 1;
        rv.state = ReviewState::Fixing;
        let ids: Vec<String> = ledger.items.iter().filter(|i| i.about.as_deref() == Some(name) && i.state == FindingState::Open && !unseen.contains(&i.id)).map(|i| i.id.clone()).collect();
        ledger.give(&ids, name);
        let row = status.task_mut(name)?;
        row.step = TaskStep::Work;
        row.note = Some(format!("repairs what other agents proved ({})", ids.join(", ")));
        return Some(Effect::SendBack { task: name.to_string(), ids });
    }
    rv.state = ReviewState::Open;
    Some(Effect::Stands { task: name.to_string(), ids: stands.into_iter().chain(unseen).collect() })
}

/// Fresh agents look at the work of `name`, as [`TaskReview::look`] says. `again`: only the angles that found something, the
/// others had nothing to say.
fn start_look(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits, name: &str, again: bool) -> Option<Effect> {
    let phase = spec.phase_of(name)?;
    let review = spec.phases[phase].review.clone().unwrap_or_default();
    let asked = ledger.unruled(Some(name));
    let proved: Vec<String> = ledger.unsettled(name).map(|i| i.id.clone()).collect();
    let row = status.task_mut(name)?;
    let rv = row.review.as_mut()?;
    let (look, rounds) = (rv.look, rv.rounds);
    let mut angles: Vec<String> = if review.angles.is_empty() { vec![TASK_ANGLE.to_string()] } else { review.angles.clone() };
    if again {
        let by: BTreeSet<&str> = ledger.items.iter().filter(|i| asked.contains(&i.id)).map(|i| i.by.as_str()).collect();
        let found: Vec<String> = angles.iter().filter(|a| by.contains(a.as_str())).cloned().collect();
        angles = if found.is_empty() { angles[..1].to_vec() } else { found };
    }
    if limits.agents < angles.len() {
        row.note = None;
        let full = "the workflow has as many agents as it may have";
        // What was proved is not merged on its author's word.
        if !proved.is_empty() {
            rv.state = ReviewState::Open;
            note(status, format!("Not every repair was looked at by fresh agents: {full} ({name} was the first)."));
            return Some(Effect::Stands { task: name.to_string(), ids: proved });
        }
        rv.state = ReviewState::Unchecked;
        row.step = TaskStep::Merge;
        note(status, format!("Not every task was looked at by fresh agents: {full} ({name} was the first)."));
        return None;
    }
    limits.agents -= angles.len();
    rv.state = ReviewState::Looking;
    row.note = Some(if rounds > 1 { format!("fresh agents look at it ({look} of at most {rounds})") } else { "fresh agents look at it".into() });
    let mut taken = names(spec);
    let made: Vec<TaskSpec> = angles.into_iter().map(|a| check_of(name, a, look, review.effort.clone(), &mut taken)).collect();
    ledger.deal(&asked, &made);
    add_tasks(spec, status, phase, Some(name), made);
    None
}

/// A fresh agent that looks at the work of `task`.
fn check_of(task: &str, angle: String, look: u8, effort: Option<String>, taken: &mut std::collections::HashSet<String>) -> TaskSpec {
    TaskSpec {
        name: free_name("check", Some(task), taken),
        goal: format!("Whether the work of `{task}` holds is shown, or where it does not."),
        task: angle.clone(),
        acceptance: "Every defect that is reported has evidence, and every finding that was given is ruled on.".into(),
        effort: Some(effort.unwrap_or_else(|| CHECK_EFFORT.into())),
        writes: Some(Vec::new()),
        role: TaskRole::Checker,
        of: Some(task.to_string()),
        item: Some(angle),
        round: look,
        ..Default::default()
    }
}

/// Said once.
fn note(status: &mut WorkflowStatus, text: String) {
    if !status.notes.iter().any(|n| n.split('(').next() == text.split('(').next()) {
        status.notes.push(text);
    }
}

/// Every phase has ended: does the whole result need a (further) review, or the repairs after one? True: a phase was
/// added, go on. False: finish. Call it when [`graph::verdict`] is not `None`.
pub fn close(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits) -> bool {
    let rounds = spec.review.clone().unwrap_or_default().rounds.min(limits.rounds);
    let (role, round) = spec.phases.last().and_then(|p| p.tasks.first()).map_or((TaskRole::Worker, 0), |t| (t.role, t.round));
    let some_done = status.phases.last().is_some_and(|p| p.tasks.iter().any(|t| t.is_done()));
    // Who failed answers nothing any more.
    for t in status.phases.last().iter().flat_map(|p| &p.tasks) {
        ledger.release(&t.name);
    }
    ledger.leave_out(status);
    // Repaired, says who repaired it, and who had to look at that failed.
    let unseen = round < rounds && ledger.items.iter().any(LedgerItem::is_only_claimed);
    let more = match role {
        TaskRole::Reviewer if !some_done => {
            let more = unseen && add_review(spec, status, ledger, limits, round + 1);
            if !more {
                note(status, "Nobody could look at the whole result: the agents of the last review failed.".into());
            }
            more
        }
        TaskRole::Reviewer if round < rounds && ledger.blockers(None).iter().any(|i| i.reopened < STUCK) => add_repairs(spec, status, ledger, limits, round),
        TaskRole::Reviewer => unseen && add_review(spec, status, ledger, limits, round + 1),
        TaskRole::Fixer => some_done && add_review(spec, status, ledger, limits, round + 1),
        _ => {
            let changed = status.tasks().any(|t| t.is_done() && t.changed.as_ref().is_some_and(|c| c.files > 0));
            rounds > 0 && changed && graph::verdict(spec, status) == Some(WorkflowState::Done) && add_review(spec, status, ledger, limits, 1)
        }
    };
    ledger.show(status);
    more
}

fn add_review(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits, round: u8) -> bool {
    let review = spec.review.clone().unwrap_or_default();
    let mut angles: Vec<String> = if review.angles.is_empty() { RESULT_ANGLES.iter().map(|a| a.to_string()).collect() } else { review.angles.iter().take(MAX_ANGLES).cloned().collect() };
    let unmet: Vec<String> = ledger.items.iter().filter(|i| i.is_requirement() && matches!(i.state, FindingState::Open | FindingState::Claimed)).map(|i| i.id.clone()).collect();
    if limits.agents < angles.len() + usize::from(!unmet.is_empty()) {
        note(status, format!("The whole result was not looked at by fresh agents {}: the workflow has as many agents as it may have.", if round > 1 { "after the last repairs" } else { "at the end" }));
        return false;
    }
    if !unmet.is_empty() {
        angles.push(CRITIC_ANGLE.to_string());
    }
    limits.agents -= angles.len();
    let mut taken = names(spec);
    let name = free_name("review", None, &mut taken);
    let made: Vec<TaskSpec> = angles
        .into_iter()
        .map(|angle| {
            let critic = angle == CRITIC_ANGLE;
            let slug = if critic { "as-asked".to_string() } else { slug_of(&angle, 24) };
            TaskSpec {
                name: free_name(if slug.is_empty() { "look" } else { &slug }, None, &mut taken),
                goal: if critic { "Every requirement of the owner is shown to be met, or shown to be open.".into() } else { "Where the whole result is wrong is shown, seen from one angle.".into() },
                task: angle.clone(),
                acceptance: "Every defect that is reported has evidence, and everything that was given is ruled on.".into(),
                effort: Some(review.effort.clone().unwrap_or_else(|| REVIEW_EFFORT.into())),
                writes: Some(Vec::new()),
                role: TaskRole::Reviewer,
                item: Some(angle),
                round,
                ..Default::default()
            }
        })
        .collect();
    let findings = ledger.unruled(None);
    let others: Vec<TaskSpec> = made.iter().filter(|t| t.item.as_deref() != Some(CRITIC_ANGLE)).cloned().collect();
    ledger.deal(&findings, if others.is_empty() { &made } else { &others });
    if let Some(critic) = made.iter().find(|t| t.item.as_deref() == Some(CRITIC_ANGLE)) {
        ledger.give(&unmet, &critic.name);
    }
    spec.phases.push(PhaseSpec { name, goal: "Agents that did none of the work have tried to prove the whole result wrong.".into(), tasks: made, ..Default::default() });
    follow(spec, status);
    true
}

fn add_repairs(spec: &mut WorkflowSpec, status: &mut WorkflowStatus, ledger: &mut Ledger, limits: &mut Limits, round: u8) -> bool {
    let groups = ledger.groups(MAX_FIXERS.min(limits.agents));
    if groups.is_empty() {
        return false;
    }
    if limits.agents < groups.len() {
        note(status, "What the last review proved was not repaired: the workflow has as many agents as it may have.".into());
        return false;
    }
    limits.agents -= groups.len();
    let mut taken = names(spec);
    let name = free_name("repair", None, &mut taken);
    let mut made = Vec::with_capacity(groups.len());
    for g in groups {
        let files: Vec<String> = g.files.into_iter().collect();
        let slug = files.first().map(|f| super::item_slug(f, false)).filter(|s| !s.is_empty()).unwrap_or_else(|| g.ids[0].to_lowercase());
        let task = TaskSpec {
            name: free_name("fix", Some(&slug), &mut taken),
            goal: format!("{} {} gone, and a check that failed before shows it.", g.ids.join(", "), if g.ids.len() == 1 { "is" } else { "are" }),
            task: "Reproduce each finding first, then fix its cause.".into(),
            acceptance: "Every finding that was given is answered with evidence.".into(),
            effort: Some(if g.again { FIX_AGAIN_EFFORT } else { FIX_EFFORT }.into()),
            writes: Some(files).filter(|f| !f.is_empty()),
            role: TaskRole::Fixer,
            round,
            ..Default::default()
        };
        ledger.give(&g.ids, &task.name);
        made.push(task);
    }
    spec.phases.push(PhaseSpec { name, goal: "What the review proved is repaired.".into(), tasks: made, ..Default::default() });
    follow(spec, status);
    true
}
