//! The words of a workflow (docs/specs/pragma.md §4.3): the task message, the nudges and the report. Built from the
//! record alone, so a restart writes the same message again.

use super::{Record, SUMMARY_CHARS};
use crate::routing::at_name;
use mlc_protocol::*;

/// A summary in the next phase's task messages.
const PASSED_CHARS: usize = 2_000;
/// All summaries in one task message.
const PASSED_ALL_CHARS: usize = 16_000;
/// A summary in the report.
const REPORT_SUMMARY_CHARS: usize = 1_500;
/// The whole report: 24,000 characters with the line about the orchestrator's working copy that may be added.
const REPORT_CHARS: usize = 23_800;
/// A worker that cannot do its task starts its summary with this.
const FAILED_MARK: &str = "FAILED:";

/// A worker ended its turn without a report.
pub(super) const NUDGE: &str = "You ended your turn without finish_task. Go on with your task, or call finish_task (start with \"FAILED:\" if it cannot be done).";
/// A worker is back after its turn was cut (an error, a restart, the online limit).
pub(super) const GO_ON: &str = "You are back after an interruption. Go on with your task where you stopped, do not repeat finished steps, and call finish_task when it is done (start with \"FAILED:\" if it cannot be done).";

pub(super) fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn one_line(s: &str, max: usize) -> String { clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), max) }

/// What a worker's finish summary makes of its task.
pub(super) fn outcome(summary: &str) -> TaskState {
    let s = summary.trim();
    let failed = s.get(..FAILED_MARK.len()).is_some_and(|h| h.eq_ignore_ascii_case(FAILED_MARK));
    if failed {
        let why = clip(&s[FAILED_MARK.len()..], SUMMARY_CHARS);
        return TaskState::Failed { error: if why.is_empty() { "it said the task cannot be done, without a reason".into() } else { why } };
    }
    TaskState::Done { summary: clip(s, SUMMARY_CHARS) }
}

/// What the phase before `phase` produced, a line per task; empty when it is not passed on.
fn passed(r: &Record, phase: usize) -> String {
    let Some(before) = phase.checked_sub(1) else { return String::new() };
    let (Some(spec), Some(st)) = (r.spec.phases.get(before), r.status.phases.get(before)) else { return String::new() };
    if !spec.pass_results {
        return String::new();
    }
    let each = PASSED_CHARS.min(PASSED_ALL_CHARS / st.tasks.len().max(1));
    let mut out = String::from("\n\nWhat the phase before produced:");
    for t in &st.tasks {
        match &t.state {
            TaskState::Done { summary } => out.push_str(&format!("\n- {}: {}", t.name, clip(summary, each))),
            TaskState::Failed { error } => out.push_str(&format!("\n- {} FAILED: {}", t.name, clip(error, each))),
            _ => out.push_str(&format!("\n- {}: not done", t.name)),
        }
        // It reads "wrote X" and would look for a file that is not there.
        if let Some(x) = r.runs.get(&t.name).filter(|x| !x.unrecorded.is_empty()) {
            out.push_str(&format!(" (You do not have {}: the project ignores it, so it was not committed.)", names(&x.unrecorded, 4)));
        }
    }
    out
}

/// "`a`, `b` and 3 more".
fn names(paths: &[String], max: usize) -> String {
    let shown: Vec<String> = paths.iter().take(max).map(|p| format!("`{p}`")).collect();
    match paths.len().saturating_sub(max) {
        0 => shown.join(", "),
        n => format!("{} and {n} more", shown.join(", ")),
    }
}

/// A worker wrote files that no commit records.
pub(super) fn unrecorded_note(worker: &str, paths: &[String], max: usize) -> String {
    let who = at_name(worker);
    format!("{who} wrote {}, which the project's ignore files leave out: that is on no branch, only in {who}'s working copy. If it is needed, ask {who} (ask_child) to write it to a path that is not ignored.", names(paths, max))
}

/// The task message of a worker.
pub(super) fn task(r: &Record, orchestrator: &str, name: &str) -> Option<String> {
    let phase = r.spec.phases.iter().position(|p| p.tasks.iter().any(|t| t.name == name))?;
    let t = r.task_spec(name)?;
    let me = at_name(orchestrator);
    Some(format!(
        "Task from {me} (workflow \"{}\", phase {}/{} \"{}\", task \"{name}\").\nGoal: {}\n\n{}\n\nDone when: {}{}\n\n\
You work on your own branch, made from {me}'s last commit with everything the earlier phases produced. Other agents of this phase work at the same time: edit only the files your task names. You cannot start agents or workflows.\n\
When you are done, call finish_task: which files you changed, how you verified it, what is left or uncertain. If it cannot be done, call finish_task with a summary that starts with \"FAILED:\" and says why.",
        r.spec.name,
        phase + 1,
        r.spec.phases.len(),
        r.spec.phases[phase].name,
        t.goal.trim(),
        t.task.trim(),
        t.acceptance.trim(),
        passed(r, phase),
    ))
}

/// The reminder of a merge that waits for the orchestrator. `files`: what still needs a decision.
pub(super) fn merge_reminder(r: &Record, worker: &str, merge: &str, files: &[String]) -> String {
    let what = if files.is_empty() { "every file is decided, it only has to be finished".to_string() } else { format!("a decision is missing for {}", files.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")) };
    format!(
        "Merging {}'s work into your branch waits for you (merge `{merge}`): {what}. Your workflow \"{}\" goes on when it is finished. See the versions with merge_conflicts, decide each file with resolve_conflict, then call finish_merge. If only the owner can decide a file, ask with ask_about_conflict.",
        at_name(worker),
        r.spec.name
    )
}

/// "14m 20s".
fn took(ms: Millis) -> String {
    let s = ms / 1000;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

/// The closing report, from a record whose tasks have all ended (its state is already the final one).
pub(super) fn report(r: &Record) -> String {
    // Summaries shrink first; the rooms have them in full.
    for each in [REPORT_SUMMARY_CHARS, 700, 300, 120] {
        let text = report_with(r, each);
        if text.chars().count() <= REPORT_CHARS {
            return text;
        }
    }
    clip(&report_with(r, 60), REPORT_CHARS)
}

fn report_with(r: &Record, each: usize) -> String {
    let st = &r.status;
    let all = st.phases.iter().map(|p| p.tasks.len()).sum::<usize>();
    let done = st.phases.iter().flat_map(|p| &p.tasks).filter(|t| matches!(t.state, TaskState::Done { .. })).count();
    let count = format!("{done} of {all} tasks in {} phases done, {}", st.phases.len(), took(st.finished_ms.unwrap_or_else(now_ms).saturating_sub(st.created_ms)));
    let head = match st.state {
        WorkflowState::Cancelled => format!("was cancelled {}: {count}.", r.cancelled_why.as_deref().unwrap_or("by the owner")),
        WorkflowState::Failed => match st.phases.iter().position(|p| p.state == PhaseState::Failed) {
            Some(i) => format!("failed in phase {} \"{}\": {count}.", i + 1, st.phases[i].name),
            None => format!("failed: {count}."),
        },
        _ => format!("is done: {count}."),
    };
    let mut out = format!("Workflow \"{}\" ({}) {head}", st.name, st.id);
    for (i, p) in st.phases.iter().enumerate() {
        let state = match p.state {
            PhaseState::Done => "done",
            PhaseState::Failed if st.state == WorkflowState::Cancelled => "stopped",
            PhaseState::Failed => "failed",
            PhaseState::Waiting | PhaseState::Running => "not started",
        };
        out.push_str(&format!("\nPhase {} \"{}\": {state}", i + 1, p.name));
        if p.state == PhaseState::Waiting {
            continue;
        }
        for t in &p.tasks {
            let who = r.runs.get(&t.name).map(|x| format!(" ({})", at_name(&x.name))).unwrap_or_default();
            out.push_str(&match &t.state {
                TaskState::Done { summary } => format!("\n- {}{who}: {}", t.name, clip(summary, each)),
                TaskState::Failed { error } => format!("\n- {}{who} FAILED: {}", t.name, clip(error, each)),
                TaskState::Cancelled => format!("\n- {}{who}: cancelled", t.name),
                TaskState::Skipped | TaskState::Waiting | TaskState::Running => format!("\n- {}: not started", t.name),
            });
        }
    }
    let left: Vec<String> = r.runs.values().filter(|x| !x.merged).map(|x| format!("{} ({})", x.branch, at_name(&x.name))).collect();
    if !left.is_empty() {
        out.push_str(&format!("\nNot merged into your branch: {}. What they did, finished or not, is on these branches; the owner can merge them.", left.join(", ")));
    }
    for m in &r.left_merges {
        let who = r.runs.get(&m.task).map_or_else(|| format!("task {}", m.task), |x| at_name(&x.name));
        out.push_str(&format!("\nMerging {who} into your branch (merge `{}`) still waits, and no new workflow can start before that is settled: decide it (merge_conflicts, then finish_merge), or the owner abandons it.", m.id));
    }
    for x in r.late.iter().filter_map(|t| r.runs.get(t)) {
        out.push_str(&format!("\n{} was asked for more besides its task: what it does after its report is only on its own branch, {}.", at_name(&x.name), x.branch));
    }
    for n in &st.notes {
        out.push_str(&format!("\nNote: {}", one_line(n, 400)));
    }
    // A person stopped it: that is not a problem to solve, and starting it again is the last thing they want.
    if st.state == WorkflowState::Cancelled && r.cancelled_why.as_deref() == Some(super::BY_THE_OWNER) {
        out.push_str("\nThe owner stopped it. Do not go on with it, neither with other agents nor by yourself: say in a few words what is there, and wait for the owner.");
        return out;
    }
    out.push_str(match (st.state, left.is_empty() && r.late.is_empty()) {
        (WorkflowState::Done, true) => "\nEverything is on your branch. Check it, then tell the owner what each phase produced.",
        (WorkflowState::Done, false) => "\nThe rest is on your branch. Check it, decide what to do about what is missing, then tell the owner what each phase produced.",
        _ => "\nDecide what to do next: finish it yourself, start a new workflow for what is missing, or tell the owner.",
    });
    out
}
