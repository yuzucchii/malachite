//! A report judged (docs/specs/pragma-engine.md §3, §13): what the branch changed, and the task's `check`, run by mlcd in
//! the worker's copy. What holds goes to the review of its phase or to be merged; what does not goes back to the same
//! agent with the output when there is a place for it, [`MAX_FIXES`] times, and then it is a fault.
//!
//! * A check runs in a tokio task of its own, [`AT_ONCE`] at a time in a workflow, and leaves its result for the next look.
//!   It ends when its task leaves [`TaskStep::Check`], when the workflow is paused or over, and when mlcd stops.
//! * Nothing of a running check is stored: after a restart (or a pause) it is run again.
//! * The policy is asked again for the command as it is now. One that may not run is not run, and a note says so.

use super::run::{BRIEF, Mem, SAFETY, Step};
use super::{Live, Record, Run, changes, hands, land};
use crate::core::{Core, vcs_err};
use crate::env::DaemonEnv;
use crate::routing::at_name;
use mlc_agent::{AgentCtx, AgentEnv, ExecRequest, swarm};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::pragma::PragmaSettings;
use mlc_protocol::workflow::faults::{MAX_FIXES, TaskFault};
use mlc_protocol::workflow::review::Verdict;
use mlc_protocol::workflow::{clip, graph, review};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

/// Checks of one workflow at once.
const AT_ONCE: usize = 3;
/// The end of a check's output that its agent reads, in characters.
const TAIL: usize = 2_800;
/// The most file names kept in a status.
const NAMES: usize = 10;

/// The checks that run now, by task.
#[derive(Default)]
pub(super) struct Memo {
    jobs: HashMap<String, Job>,
}

struct Job {
    agent: AgentId,
    out: Arc<Mutex<Option<Ran>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Job {
    fn drop(&mut self) { self.task.abort(); }
}

enum Ran {
    Exit { code: i32, tail: String, ms: Millis },
    /// It could not be run at all.
    Not(String),
}

/// The tasks in [`TaskStep::Check`].
pub(super) async fn step(core: &Arc<Core>, live: &Live, mem: &mut Mem, _owner: &AgentInfo) -> Step {
    // One that still combines is first put in order by `land`.
    let due: Vec<(String, Option<Run>)> = live.read(|r| {
        let all = r.status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Check).map(|t| (t.name.clone(), r.runs.get(&t.name).cloned()));
        all.filter(|(_, x)| !x.as_ref().is_some_and(|x| x.combining.is_some())).collect()
    });
    mem.judge.jobs.retain(|t, j| due.iter().any(|(n, x)| n == t && x.as_ref().is_some_and(|x| x.agent == j.agent)));
    let mut soon = Step::Idle;
    // Nobody can be told anything now.
    if due.is_empty() || crate::quiesce::is_quiesced(core) {
        return soon;
    }
    for (task, run) in due {
        let Some(run) = run else {
            hands::fault(core, live, &task, None, TaskFault::Other, "its agent is not known");
            return Step::Changed;
        };
        if let Some(job) = mem.judge.jobs.get(&task) {
            let out = job.out.lock().take();
            if out.is_none() && !job.task.is_finished() {
                continue;
            }
            mem.judge.jobs.remove(&task);
            // Without a result it was cut (a pause): it runs again.
            if let Some(out) = out {
                decide(core, live, &task, &run, out);
                return Step::Changed;
            }
        }
        if mem.judge.jobs.len() >= AT_ONCE && live.read(|r| r.task_spec(&task).is_some_and(|t| t.check.is_some())) {
            continue;
        }
        match begin(core, live, &task, &run).await {
            Begun::Later(d) => soon = Step::Soon(if let Step::Soon(x) = soon { x.min(d) } else { d }),
            Begun::Decided => return Step::Changed,
            Begun::Runs(job) => {
                mem.judge.jobs.insert(task, job);
            }
        }
    }
    soon
}

enum Begun {
    Later(Duration),
    Decided,
    Runs(Job),
}

/// Commit what is left, look at what the branch changed, and start the check.
async fn begin(core: &Arc<Core>, live: &Live, task: &str, run: &Run) -> Begun {
    let Some(spec) = live.read(|r| r.task_spec(task).cloned()) else { return Begun::Later(SAFETY) };
    let info = core.agent_info(run.agent).ok();
    if let Some(info) = &info {
        let rt = core.agent_rt(info.id).filter(|rt| !rt.handle.at_rest());
        // Its turn ends just after its report. When the owner asked it for something since, that does not hold up what it
        // reported (finish_task has committed it); only a check needs the copy as it was.
        let others = |i: MessageId| i != run.message && Some(i) != run.after;
        match rt {
            None => commit_rest(core, live, info, task).await,
            Some(rt) if spec.check.is_none() && rt.handle.current_input().is_some_and(others) => {}
            Some(_) => return Begun::Later(if core.effective_state(info).lifecycle() == Lifecycle::Busy { SAFETY } else { BRIEF }),
        }
    }
    let changed = changed(core, live, run, &spec, info.as_ref()).await;
    let fresh = changed.as_ref().is_some_and(|c| c.files == 0);
    let unrecorded = changed.as_ref().map(|c| c.unrecorded.clone()).unwrap_or_default();
    live.change(core, |r| {
        if !r.has(task, Some(run.agent)) {
            return;
        }
        if let Some(x) = r.runs.get_mut(task) {
            x.unrecorded = unrecorded;
        }
        if let Some(t) = r.task_mut(task) {
            t.changed = changed;
        }
    });
    // A fixer that refuted all it was given, or had to leave it open, has nothing to change.
    let says_fixed = |r: &Record| r.ledger.answered_by(task).iter().any(|i| i.claim.as_ref().is_some_and(|a| a.status == Verdict::Fixed));
    let nothing_to_do = spec.role == TaskRole::Fixer && !live.read(says_fixed);
    if fresh && spec.writes.as_ref().is_some_and(|w| !w.is_empty()) && !nothing_to_do {
        send_back(core, live, task, run, TaskFault::NoChange, "reported done, but its branch has no change", None, |_| swarm::NO_CHANGE.to_string());
        return Begun::Decided;
    }
    let (Some(command), Some(info)) = (spec.check.clone().filter(|c| !c.trim().is_empty()), info) else {
        holds(core, live, task, run, None);
        return Begun::Decided;
    };
    let (env, ctx) = (DaemonEnv::new(core.clone()), AgentCtx::from_info(&info));
    let refused = match env.check_command(&ctx, &command).await {
        PolicyDecision::Allow => None,
        PolicyDecision::Ask { reason, .. } => Some(format!("it needs the owner's permission ({reason})")),
        PolicyDecision::Deny { reason } => Some(reason),
    };
    if let Some(why) = refused {
        not_run(core, live, task, run, &command, &why);
        return Begun::Decided;
    }
    live.change(core, |r| {
        let its = r.has(task, Some(run.agent));
        if let Some(t) = r.task_mut(task).filter(|_| its) {
            t.note = Some("its check runs".into());
        }
    });
    let out = Arc::new(Mutex::new(None));
    let (slot, core2, id, name) = (out.clone(), core.clone(), live.id.clone(), task.to_string());
    let mut events = core.signals.subscribe();
    let job = tokio::spawn(async move {
        let started = Instant::now();
        let req = ExecRequest { command, cwd: ctx.workdir.clone(), timeout: core2.cfg.swarm.check };
        let work = env.exec(&ctx, req);
        tokio::pin!(work);
        let ran = loop {
            tokio::select! {
                ran = &mut work => break ran,
                e = events.recv() => match e {
                    Ok(Event::WorkflowChanged(w)) if w.id == id && !still(&w, &name) => return,
                    Err(RecvError::Closed) => return,
                    _ => {}
                },
            }
        };
        let ms = started.elapsed().as_millis() as Millis;
        *slot.lock() = Some(match ran {
            Ok(o) => {
                let mut tail = end_of(&format!("{}\n{}", o.stdout.trim_end(), o.stderr.trim_end()), TAIL);
                if o.timed_out {
                    tail.push_str(&format!("\n(It did not end within {} minutes and was stopped.)", core2.cfg.swarm.check.as_secs().div_ceil(60)));
                }
                Ran::Exit { code: if o.timed_out && o.exit_code == 0 { -1 } else { o.exit_code }, tail, ms }
            }
            Err(e) => Ran::Not(format!("{e:#}")),
        });
        if let Some(l) = super::live(&core2, &id) {
            l.wake.notify_one();
        }
    });
    Begun::Runs(Job { agent: run.agent, out, task: job })
}

/// The check of `task` is still wanted.
fn still(w: &WorkflowStatus, task: &str) -> bool { w.paused.is_none() && !w.state.is_finished() && w.task(task).is_some_and(|t| t.state == TaskState::Running && t.step == TaskStep::Check) }

/// The last characters of an output, from the start of a line.
fn end_of(text: &str, most: usize) -> String {
    let text = text.trim();
    let n = text.chars().count();
    if n <= most {
        return text.to_string();
    }
    let end: String = text.chars().skip(n - most).collect();
    format!("…\n{}", end.split_once('\n').map_or(end.as_str(), |(_, rest)| rest))
}

/// It reported and forgot to commit: its work is what is in its copy.
async fn commit_rest(core: &Arc<Core>, live: &Live, info: &AgentInfo, task: &str) {
    if !info.workdir.is_dir() {
        return;
    }
    let done = async {
        let ctx = AgentCtx::from_info(info);
        let ws = core.workspace_for(&ctx).await?;
        ws.commit(Author::Agent(info.id), &format!("{task}: what was left to commit")).await.map_err(vcs_err)
    };
    match done.await {
        Ok(Some(changeset)) => core.publish(Event::Committed { category: info.category, changeset }),
        Ok(None) => {}
        Err(e) => tracing::warn!("workflow {}: what {} had not committed could not be committed: {}", live.id, info.spec.name, e.message),
    }
}

/// What its branch changed since it left the orchestrator's (`None`: that cannot be read now).
async fn changed(core: &Arc<Core>, live: &Live, run: &Run, spec: &TaskSpec, info: Option<&AgentInfo>) -> Option<TaskChange> {
    let category = live.read(|r| r.status.category);
    // Where the two branches part, also for one that goes on from another agent's work or combined it with newer work.
    let base = land::fork(core, live, &run.branch).await.or(run.base)?;
    let head = land::heads(core, category, vec![run.branch.clone()]).await.remove(&run.branch)?;
    let all = match changes::between(core, category, base, head).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("workflow {}: what {} changed could not be read: {}", live.id, run.branch, e.message);
            return None;
        }
    };
    let outside = match &spec.writes {
        Some(w) if !w.is_empty() => all.files.iter().filter(|f| !graph::owns(w, f)).take(NAMES).cloned().collect(),
        _ => Vec::new(),
    };
    let mut unrecorded = match info {
        Some(i) => land::unrecorded(core, i).await,
        None => Vec::new(),
    };
    unrecorded.truncate(NAMES);
    Some(TaskChange { files: all.files.len() as u32, added: all.added, removed: all.removed, outside, unrecorded })
}

/// The check has ended.
fn decide(core: &Core, live: &Live, task: &str, run: &Run, ran: Ran) {
    let command = live.read(|r| r.task_spec(task).and_then(|t| t.check.clone())).unwrap_or_default();
    match ran {
        Ran::Not(why) => not_run(core, live, task, run, &command, &why),
        Ran::Exit { code: 0, ms, .. } => holds(core, live, task, run, Some(TaskCheck { passed: true, tail: String::new(), ms })),
        Ran::Exit { code, tail, ms } => {
            let short = end_of(&tail, 600);
            let why = format!("`{}` fails (exit code {code}): {}", clip(&command, 100), clip(short.trim_start_matches('…').trim(), 160));
            let check = TaskCheck { passed: false, tail: short, ms };
            send_back(core, live, task, run, TaskFault::CheckFailed, &why, Some(check), |round| swarm::check_failed(&command, code, &tail, round, MAX_FIXES));
        }
    }
}

/// Its command was not run: the work goes on unchecked, and people read why.
fn not_run(core: &Core, live: &Live, task: &str, run: &Run, command: &str, why: &str) {
    tracing::warn!("workflow {}: the check of {task} was not run", live.id);
    let note = format!("The check of {task} (`{}`) was not run: {}.", clip(command, 100), clip(why.trim_end_matches('.'), 200));
    live.change(core, |r| {
        if r.has(task, Some(run.agent)) && !r.status.notes.contains(&note) {
            r.status.notes.push(note);
        }
    });
    holds(core, live, task, run, None);
}

/// What it reported holds so far.
fn holds(core: &Core, live: &Live, task: &str, run: &Run, check: Option<TaskCheck>) {
    let rounds = PragmaSettings::read(|k| core.store.get_setting(k).ok().flatten()).review_rounds;
    live.change(core, |r| {
        if !r.has(task, Some(run.agent)) {
            return;
        }
        let next = review::after_check(&r.spec, &r.status, task, rounds);
        if let Some(t) = r.task_mut(task) {
            (t.check, t.step, t.note) = (check, next, None);
        }
    });
}

/// It does not hold: its agent repairs it when there is a place for it, or it is a fault. `words`: what it is told in this
/// round.
#[allow(clippy::too_many_arguments)]
fn send_back(core: &Core, live: &Live, task: &str, run: &Run, fault: TaskFault, why: &str, check: Option<TaskCheck>, words: impl FnOnce(u8) -> String) {
    let there = core.agent_info(run.agent).is_ok_and(|i| i.meta.fired.is_none());
    let round = live.change(core, |r| {
        let there = there && r.has(task, Some(run.agent));
        if let Some(t) = r.task_mut(task).filter(|_| there) {
            t.check = check;
        }
        let x = r.runs.get_mut(task).filter(|x| there && x.fixes < MAX_FIXES)?;
        x.fixes += 1;
        let round = x.fixes;
        if let Some(t) = r.task_mut(task) {
            t.step = TaskStep::Work;
        }
        r.send_back(task, words(round), &format!("repairs its work ({round} of {MAX_FIXES})"));
        Some(round)
    });
    match round {
        Some(round) => tracing::info!("workflow {}: the work of {task} goes back to {} ({fault:?}, {round} of {MAX_FIXES})", live.id, at_name(&run.name)),
        None => {
            hands::fault(core, live, task, Some(run.agent), fault, why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_an_output_begins_with_a_whole_line() {
        assert_eq!(end_of("a\nb\n", 10), "a\nb");
        let long: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let end = end_of(&long, 20);
        assert_eq!(end, "…\nline 98\nline 99");
        assert_eq!(end_of(&"é".repeat(30), 10), format!("…\n{}", "é".repeat(10)));
    }
}
