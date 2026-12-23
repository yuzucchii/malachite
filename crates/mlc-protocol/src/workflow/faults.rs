//! What went wrong with an agent of a workflow, and what comes next (docs/specs/pragma-engine.md §6).
//!
//! The rule: what is mechanical is tried again by the engine, what passes by itself is waited for, and what needs a brain
//! is asked. A task fails for good only when somebody with judgement says so (or the plan said `continue` / `stop_all`).

use super::{MAX_STATUS_TEXT, OnFailure, PhaseStatus, TaskRole, TaskState, clip, normalize};
use crate::Millis;
use crate::ids::AgentId;
use serde::{Deserialize, Serialize};

/// Why an agent did not get its task done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskFault {
    /// Its turn ended with an error that is not the provider's.
    Crashed,
    /// It was busy without a sign of life.
    Silent,
    /// It made the same call again and again.
    Looping,
    /// It ended its turns without `finish_task`.
    NoReport,
    /// It said done, but nothing was committed though its task writes files.
    NoChange,
    /// It said done, but the task's check fails.
    CheckFailed,
    /// It said that the task cannot be done.
    GaveUp,
    /// Fresh agents proved it wrong, and that still stands after the last look.
    Refuted,
    /// The owner stopped it or turned it off.
    Stopped,
    /// No agent could be started for it.
    NotStarted,
    /// Its work could not be merged.
    NotMerged,
    #[default]
    #[serde(other)]
    Other,
}

impl TaskFault {
    /// What happened, as the rest of a sentence about the agent.
    pub fn words(self) -> &'static str {
        match self {
            TaskFault::Crashed => "stopped with an error",
            TaskFault::Silent => "was silent for too long",
            TaskFault::Looping => "kept repeating itself",
            TaskFault::NoReport => "stopped without a report",
            TaskFault::NoChange => "reported done without a change",
            TaskFault::CheckFailed => "reported done, but its check fails",
            TaskFault::GaveUp => "says that it cannot be done",
            TaskFault::Refuted => "was proved wrong by other agents",
            TaskFault::Stopped => "was stopped by the owner",
            TaskFault::NotStarted => "could not be started",
            TaskFault::NotMerged => "could not be merged",
            TaskFault::Other => "did not get it done",
        }
    }
}

/// An agent that was tried and replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTry {
    pub agent: AgentId,
    pub fault: TaskFault,
    /// One sentence for people and for the next agent.
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub ended_ms: Millis,
}

impl TaskTry {
    pub fn new(agent: AgentId, fault: TaskFault, why: &str, effort: Option<String>, now: Millis) -> Self {
        Self { agent, fault, why: clip(why, MAX_STATUS_TEXT), effort, ended_ms: now }
    }
}

/// Somebody has to decide what becomes of a failed task: again, take it as it is, or go on without it
/// ([`super::steer::Act`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAsk {
    pub fault: TaskFault,
    pub why: String,
    /// The owner is asked. `false`: the orchestrator is on it (the owner may still decide).
    #[serde(default)]
    pub owner: bool,
    pub since_ms: Millis,
}

/// Agents one task gets before somebody is asked: the first, and one more that is told what went wrong.
pub const AUTO_AGENTS: usize = 2;
/// Times an agent is sent back with the output of a failed check, or because nothing was committed.
pub const MAX_FIXES: u8 = 2;
/// That many tasks of a phase that fail alike have one cause ([`shared_failure`]).
pub const SAME_FAILURE: usize = 3;

/// Second agents a workflow of `tasks` tasks may have in all, so that one wrong check does not double a swarm.
pub fn spare_agents(tasks: usize) -> usize { (tasks / 3).max(3) }

/// What becomes of a task whose agent failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStep {
    /// A fresh agent takes over. `keep`: it goes on from what the last one committed, else from the orchestrator's
    /// branch. `stronger`: one effort level higher ([`stronger`]).
    Fresh { keep: bool, stronger: bool },
    /// Somebody decides ([`TaskAsk`]).
    Ask,
    /// It has failed for good.
    GiveUp,
    /// It is merged although findings stand: they stay open for the last review and the report.
    TakeIt,
}

/// The way on. `agents`: how many this task has had. `spare`: second agents the workflow may still start. `alike`: its
/// phase fails for one shared reason, so a second agent would only find it again.
pub fn next_step(fault: TaskFault, role: TaskRole, on_failure: OnFailure, agents: usize, spare: usize, alike: bool) -> NextStep {
    let another = agents < AUTO_AGENTS && spare > 0 && !alike;
    match fault {
        TaskFault::Crashed | TaskFault::Silent | TaskFault::Looping | TaskFault::NoReport if another => return NextStep::Fresh { keep: !role.looks(), stronger: false },
        TaskFault::NoChange | TaskFault::CheckFailed if another => return NextStep::Fresh { keep: false, stronger: true },
        TaskFault::Refuted if on_failure == OnFailure::Continue => return NextStep::TakeIt,
        _ => {}
    }
    // What the engine added is not the orchestrator's to decide: the report says what was not looked at or repaired.
    if role != TaskRole::Worker {
        return NextStep::GiveUp;
    }
    match (fault, on_failure) {
        // The owner's own click never ends a swarm: that task waits for the owner.
        (TaskFault::Stopped, _) | (_, OnFailure::Ask) => NextStep::Ask,
        _ => NextStep::GiveUp,
    }
}

/// The tasks of a phase that failed alike, and the reason they share: at least [`SAME_FAILURE`] of them while nothing of
/// the phase is done. Then no more of its tasks are started: one question about the common cause comes first.
pub fn shared_failure(phase: &PhaseStatus) -> Option<(Vec<String>, String)> {
    if phase.tasks.iter().any(|t| t.is_done()) {
        return None;
    }
    let key = |why: &str| normalize(&why.chars().filter(|c| !c.is_ascii_digit()).collect::<String>()).chars().take(80).collect::<String>();
    let mut groups: Vec<(TaskFault, String, Vec<String>, String)> = Vec::new();
    for t in phase.tasks.iter().filter(|t| t.role == TaskRole::Worker) {
        let last = match (&t.ask, &t.state, t.tried.last()) {
            (Some(a), _, _) => Some((a.fault, a.why.as_str())),
            (None, TaskState::Failed { error }, _) => Some((TaskFault::Other, error.as_str())),
            (None, _, Some(t)) => Some((t.fault, t.why.as_str())),
            _ => None,
        };
        let Some((fault, why)) = last else { continue };
        let k = key(why);
        match groups.iter_mut().find(|g| g.0 == fault && g.1 == k) {
            Some(g) => g.2.push(t.name.clone()),
            None => groups.push((fault, k, vec![t.name.clone()], why.to_string())),
        }
    }
    groups.into_iter().filter(|g| g.2.len() >= SAME_FAILURE).max_by_key(|g| g.2.len()).map(|g| (g.2, g.3))
}

/// The next effort level of a model above `now`; the strongest one stays.
pub fn stronger(levels: &[String], now: Option<&str>) -> Option<String> {
    const ORDER: &[&str] = &["none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];
    let rank = |e: &str| ORDER.iter().position(|o| o.eq_ignore_ascii_case(e.trim()));
    let at = rank(now.unwrap_or(super::DEFAULT_EFFORT)).unwrap_or(0);
    let up = levels.iter().filter_map(|l| Some((rank(l)?, l))).filter(|(r, _)| *r > at).min_by_key(|(r, _)| *r);
    up.map(|(_, l)| l.clone()).or_else(|| now.map(str::to_string))
}

/// Whose trouble an agent's error is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trouble {
    /// A key, a sign-in or an empty account: every agent has it, and only the owner can end it.
    Setup,
    /// The provider or the connection: it passes. No try of a task is used up.
    Provider,
    /// The agent's own.
    Work,
}

/// Read an error text. A wrong `Work` costs one try, a wrong `Provider` makes the workflow wait where people see it.
pub fn trouble_of(error: &str) -> Trouble {
    let e = error.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| e.contains(w));
    // "http 503", "status code 502", "API Error: 529": a number of the 500s behind one of these words.
    let server = ["http ", "status ", "status: ", "error ", "error: ", "code ", "code: "].iter().any(|w| {
        e.match_indices(w).any(|(i, w)| {
            let n: String = e[i + w.len()..].chars().take_while(char::is_ascii_digit).collect();
            n.len() == 3 && n.starts_with('5')
        })
    });
    if any(&[
        "unauthorized", "http 401", "http 402", "http 403", "invalid api key", "invalid x-api-key", "no usable api key", "insufficient", "credit balance", "billing", "payment required",
        "/login", "not signed in", "not logged in", "oauth token", "authentication_error",
    ]) {
        Trouble::Setup
    } else if server
        || any(&[
            "rate limit", "rate_limit", "http 429", "too many requests", "overloaded", "at capacity", "transport", "connection", "connect error", "timed out", "timeout", "dns error", "network",
            "temporarily unavailable", "service unavailable", "bad gateway", "ended the turn unexpectedly", "stream ended", "broken pipe", "reset by peer",
        ])
    {
        Trouble::Provider
    } else {
        Trouble::Work
    }
}

/// How long to wait before one agent tries a provider that does not answer again: 30 s, 1, 2, 5, 10, then 15 minutes.
pub fn probe_after_ms(tries: u32) -> Millis {
    const WAITS: &[Millis] = &[30_000, 60_000, 120_000, 300_000, 600_000, 900_000];
    WAITS[(tries as usize).min(WAITS.len() - 1)]
}

/// "2nd agent": what a task shows while it has another one.
pub fn nth_agent(tried: usize) -> Option<String> {
    let n = tried + 1;
    match n {
        0 | 1 => None,
        2 => Some("2nd agent".into()),
        3 => Some("3rd agent".into()),
        n => Some(format!("{n}th agent")),
    }
}
