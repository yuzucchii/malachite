//! The agents of a workflow that work now, watched (docs/specs/pragma-engine.md §6, §13): their states, how long they are
//! quiet, how they are helped on, what went wrong with them, and turning them off when their task is over.
//!
//! * [`watch`] looks at every task whose agent works.
//! * [`reported`]: an agent called `finish_task` (from the spawn watcher).
//! * [`fault`]: an agent did not get its task done, and what comes next.
//! * [`tell`]: say something to the agent of a task. The words are in the record before they are in its room, in the same
//!   write as what they follow from: mlcd may go away at any moment, and says the same once more ([`post`]).
//! * [`stand`]: an agent that is not in a turn gives its place back when more work than may: the limit was lowered.
//! * [`release`]: agents whose task has ended, or that were replaced, take no room any more.
//!
//! Clocks run only while mlcd looks: a Mac that slept for hours makes nobody silent ([`Quiet`]).

use super::run::{BRIEF, BURST, CANCELLED, Mem, SAFETY, SETTLE, Step, Wait, closing};
use super::{Live, Record, Run, land, room};
use crate::core::{Core, vcs_err};
use crate::routing::at_name;
use crate::spawn::last_finish;
use mlc_agent::swarm;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::{MentionRole, MentionedAgent};
use mlc_protocol::pragma::PragmaSettings;
use mlc_protocol::workflow::clip;
use mlc_protocol::workflow::faults::{self, NextStep, TaskFault, TaskTry};
use mlc_protocol::workflow::review::ReviewState;
use mlc_protocol::workflow::{MAX_STATUS_TEXT, steer};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Times an agent that does not get further is told to go on or to report.
const MAX_NUDGES: u8 = 2;
/// Times one that gets further is told to go on.
const MAX_GOES: u8 = 40;
/// Times an agent is brought back after an error of its own.
const MAX_RETRIES: u8 = 1;
/// Equal calls without an edit between them that make a loop.
const LOOP: usize = 6;
/// Other calls there may be between those: more, and it is trying things.
const LOOP_OTHERS: usize = 2;
/// How often the calls of a busy agent are looked at, while no more than [`FEW`] work; more of them, and less often.
const LOOK_AT_CALLS: Duration = Duration::from_secs(2);
const FEW: usize = 8;
/// Messages of its room in which an agent's calls are read.
const CALLS_IN: u32 = 200;
/// The most of a clock that passes between two looks: the rest of the time mlcd or the Mac was not awake.
const AWAKE_MS: Millis = 60_000;

/// What the engine did to help one agent on (in its [`Run`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Helped {
    /// Times it was told to go on after it got further.
    goes: u8,
    /// Its turn was cut once for one of these: the second time is a fault.
    silent: bool,
    looped: bool,
    /// Its turn is being cut, and this is what it is told once that has ended.
    cut: Option<String>,
    /// The engine's last message to it did not reach it yet.
    untold: bool,
    /// What that says, until it has reached it: it is posted when its room does not have it.
    words: Option<String>,
    /// The message that says it is chosen (`Run::after`). Of words that wait for a place it is when there is one
    /// ([`Record::give_place`]).
    chosen: bool,
    /// It goes on after the owner had stopped it, by a message of his: what it reports now is its task.
    resumed: bool,
    /// What it had not committed when the owner stopped it is on its branch.
    saved: bool,
    /// Messages it posted in rooms.
    posts: u8,
    /// Reports of it that `finish_task` refused since the last one it took, and why the last one was.
    refused: u8,
    refusal: String,
}

impl Helped {
    /// It is to be told this.
    pub(super) fn owe(&mut self, words: String) {
        (self.untold, self.words, self.chosen) = (true, Some(words), true);
        (self.cut, self.resumed) = (None, false);
    }

    /// The same, when there is a place for it.
    pub(super) fn owe_later(&mut self, words: String) {
        self.owe(words);
        self.chosen = false;
    }

    /// There is one: true when a message has to be chosen for what it is told.
    pub(super) fn choose(&mut self) -> bool { self.untold && !std::mem::replace(&mut self.chosen, true) }

    /// It was not told the engine's last word yet.
    pub(super) fn is_owed(&self) -> bool { self.untold }

    /// `finish_task` took its report.
    pub(super) fn accepted(&mut self) { (self.refused, self.refusal) = (0, String::new()); }

    /// `finish_task` refused its report. True: that is a loop.
    pub(super) fn refuse(&mut self, why: &str) -> bool {
        (self.refused, self.refusal) = (self.refused.saturating_add(1), clip(why, 600));
        usize::from(self.refused) >= LOOP
    }
}

/// What this process knows of the agents besides the record.
#[derive(Default)]
pub(super) struct Memo {
    quiet: HashMap<AgentId, Quiet>,
    /// When the calls of an agent were looked at.
    calls: HashMap<AgentId, Instant>,
    /// Since when an agent stands with an error.
    crashed: HashMap<AgentId, Instant>,
    /// When the next of the agents that all go on again (after a restart, a pause) may begin.
    pub next: Option<Instant>,
    /// Agents that could not be turned off: why, and when that is tried again.
    pub stays: HashMap<AgentId, (String, Instant)>,
    /// It has looked once.
    begun: bool,
}

/// How long nothing was heard of a busy agent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Quiet {
    looked: Millis,
    ms: Millis,
}

impl Quiet {
    /// Look at it now; `heard`: when it last gave a sign of life.
    fn look(&mut self, now: Millis, heard: Option<Millis>) -> Millis {
        let first = self.looked == 0;
        if first || heard.is_some_and(|h| h >= self.looked) {
            self.ms = 0;
        } else {
            self.ms += now.saturating_sub(self.looked).min(AWAKE_MS);
        }
        self.looked = now;
        self.ms
    }
}

/// A running task's worker, as it is now.
enum Seen {
    Working,
    /// Not decided yet: look again after this.
    Soon(Duration),
    Waits(Wait),
    /// It finished with this summary.
    Reported(String),
    Fault(TaskFault, String),
}

/// Why an agent is not online.
pub(super) enum Off {
    Room(String),
    Failed(String),
}

/// Look at the agent of every task that works.
pub(super) async fn watch(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Step {
    begin(core, live, mem).await;
    let (mut soon, mut changed) = (Step::Idle, false);
    // The owner had stopped these, and now one of them works again.
    let stopped: Vec<(String, AgentId)> = live.read(|r| r.status.tasks().filter(|t| waits_for_owner(t)).filter_map(|t| Some((t.name.clone(), r.runs.get(&t.name)?.agent))).collect());
    for (task, agent) in stopped {
        if core.agent_info(agent).is_ok_and(|i| core.effective_state(&i).lifecycle() == Lifecycle::Busy) {
            tracing::info!("workflow {}: the agent of {task} goes on after the owner stopped it", live.id);
            live.change(core, |r| resume(r, &task));
            changed = true;
        }
    }
    let runs: Vec<(String, Option<Run>)> = live.read(|r| r.status.tasks().filter(|t| r.works(t)).map(|t| (t.name.clone(), r.runs.get(&t.name).cloned())).collect());
    for (task, run) in runs {
        let seen = match &run {
            // Its merge is over: `land` sends it to its check, with a report or without one. Or it was not told of it:
            // `land` sees to that, and what it reported before is no answer to it.
            Some(x) if x.combining.as_ref().is_some_and(|c| x.after.is_none() || !land::is_open(core, owner.category, &c.merge)) => Seen::Working,
            Some(run) => worker(core, live, mem, owner, &task, run).await,
            None => Seen::Fault(TaskFault::Other, "its agent is not known".into()),
        };
        // What was seen while the agents were being stopped is not about their work.
        if closing(core) {
            return Step::Soon(SAFETY);
        }
        let taken = match seen {
            Seen::Working => continue,
            Seen::Soon(d) => {
                soon = sooner(soon, d);
                continue;
            }
            Seen::Waits(w) => {
                mem.waits.push(w);
                continue;
            }
            Seen::Reported(summary) => run.as_ref().is_some_and(|x| take(core, live, &task, x.agent, &summary)),
            Seen::Fault(f, why) => fault(core, live, &task, run.as_ref().map(|x| x.agent), f, &why),
        };
        changed |= taken;
        if !taken {
            // Nothing came of it: looking again at once would find the same for ever.
            tracing::warn!("workflow {}: what the agent of {task} came to was not taken", live.id);
            mem.restart.remove(&task);
            soon = sooner(soon, SETTLE);
        }
    }
    if changed { Step::Changed } else { soon }
}

fn sooner(soon: Step, d: Duration) -> Step { Step::Soon(if let Step::Soon(x) = soon { x.min(d) } else { d }) }

/// It failed because the owner stopped its agent or turned it off: a message of his to that agent, or `retry`, goes on.
fn waits_for_owner(t: &TaskStatus) -> bool { t.ask.as_ref().is_some_and(|a| a.fault == TaskFault::Stopped) }

/// Its agent works again: the task runs.
pub(super) fn resume(r: &mut Record, task: &str) {
    let Some(t) = r.task_mut(task).filter(|t| waits_for_owner(t)) else { return };
    (t.ask, t.state, t.step, t.finished_ms) = (None, TaskState::Running, TaskStep::Work, None);
    if let Some(x) = r.runs.get_mut(task) {
        (x.helped.resumed, x.helped.saved, x.released) = (true, false, false);
    }
}

// ───────────────────────────────── reports ─────────────────────────────────

/// The agent of a task called `finish_task` (seen by the spawn watcher). `input`: the message its turn answers, `waited`:
/// its orchestrator waits for this answer in `ask_child` and gets it. `true`: nobody else is told.
pub(super) fn reported(core: &Core, live: &Live, child: &AgentInfo, task: &str, summary: &str, input: Option<MessageId>, waited: bool) -> bool {
    enum Of {
        Task,
        /// Known already, or of an agent that is being stopped.
        Known,
        Other,
    }
    let of = live.change(core, |r| {
        if r.past.iter().any(|(_, x)| x.agent == child.id && !x.released) {
            return Of::Known;
        }
        if !r.runs.get(task).is_some_and(|x| x.agent == child.id) {
            return Of::Other;
        }
        resume(r, task);
        let (Some(x), Some(t)) = (r.runs.get(task), r.task(task)) else { return Of::Other };
        let same = x.report.as_ref().is_some_and(|f| is_same(&f.summary, summary));
        match &t.state {
            // (One that waits for a place and was not told yet what to do answers somebody else: `take`.)
            TaskState::Running if t.queued || r.works(t) => Of::Task,
            // The same finish, already read from the room.
            _ if same && !waited => Of::Known,
            // It was being stopped when it finished.
            TaskState::Cancelled | TaskState::Failed { .. } | TaskState::Skipped if !x.released => Of::Known,
            _ => Of::Other,
        }
    });
    match of {
        Of::Known => return true,
        Of::Other => return false,
        Of::Task => {}
    }
    let Some(run) = live.read(|r| r.runs.get(task).cloned()) else { return false };
    // Said before the engine's last word to it: that is still to be answered.
    if run.after.is_some() && last_finish(core, child, run.after).is_none() {
        return true;
    }
    let asked_by = input.filter(|i| *i != run.message && Some(*i) != run.after).and_then(|i| core.store.get_message(i).ok().flatten()).map(|m| m.author);
    match asked_by {
        Some(Author::Agent(_)) => {
            // An answer to its orchestrator; its task is still open.
            next_after(core, live, task, child, swarm::CONTINUE);
            false
        }
        Some(Author::Human) if !input.is_some_and(|i| goes_on_by(core, child, &run, i)) => {
            next_after(core, live, task, child, swarm::NOT_YOUR_TASK);
            true
        }
        _ if waited => false,
        _ => {
            take(core, live, task, child.id, summary);
            true
        }
    }
}

/// `message`, of the owner, has it go on with its task after he had stopped it: what it reports then is its task.
pub(super) fn goes_on_by(core: &Core, info: &AgentInfo, run: &Run, message: MessageId) -> bool { run.helped.resumed || was_corrected(core, info, message) }

/// The owner stopped it in the middle of its task, and `message` says how to go on.
fn was_corrected(core: &Core, info: &AgentInfo, message: MessageId) -> bool {
    let all = core.history(info.room, None, 100).unwrap_or_default();
    let before = all.iter().take_while(|m| m.id != message).filter(|m| m.author == Author::Agent(info.id)).last();
    before.is_some_and(|m| m.status == MessageStatus::Cancelled)
}

/// It answered somebody else in a turn of its own: that finish is not the one of its task, and it goes on with that.
fn next_after(core: &Core, live: &Live, task: &str, info: &AgentInfo, words: &str) {
    // One that waits for a place is told when there is one: this, or what it was to be told already.
    let waits = live.change(core, |r| {
        let waits = r.task(task).is_some_and(|t| t.queued);
        if let Some(x) = r.runs.get_mut(task).filter(|x| waits && !x.helped.is_owed()) {
            x.helped.owe_later(words.into());
        }
        waits
    });
    if waits {
        return;
    }
    // What it was not told yet says more.
    if owed(core, live, task) {
        post(core, live, task);
        return;
    }
    // Its next message waits in its mailbox already.
    if core.agent_rt(info.id).is_some_and(|rt| rt.handle.queued()) {
        let last = core.history(info.room, None, 50).ok().and_then(|h| h.iter().rev().find(|m| m.author == Author::Agent(info.id)).map(|m| m.id));
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.after = last.or(x.after);
            }
        });
        return;
    }
    tell(core, live, task, words);
}

/// `posted` is what a room has of the summary `filed` (cut when it was long).
fn is_same(filed: &str, posted: &str) -> bool {
    let start = |s: &str| s.trim().chars().take(400).collect::<String>();
    start(filed) == start(posted)
}

/// Its agent reported: what it filed goes into the record, and its work to the judge. False: nobody waits for that report
/// (the watcher and the loop may both have seen the same finish).
fn take(core: &Core, live: &Live, task: &str, agent: AgentId, summary: &str) -> bool {
    let taken = live.change(core, |r| {
        let spec = r.task_spec(task).cloned()?;
        r.task(task).filter(|t| r.may_report(t))?;
        let x = r.runs.get_mut(task).filter(|x| x.agent == agent)?;
        let report = x.filed.take().filter(|f| is_same(&f.summary, summary)).unwrap_or_else(|| TaskReport::of_summary(summary));
        x.report = Some(report.clone());
        (x.nudges, x.stood_ms) = (0, None);
        x.helped.cut = None;
        if let Some(why) = report.gave_up() {
            return Some(Some(why));
        }
        r.ledger.report(&spec, &report);
        r.ledger.show(&mut r.status);
        let looks = spec.role.looks();
        let t = r.task_mut(task)?;
        (t.note, t.queued) = (None, false);
        if let Some(plan) = report.replan.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            t.replan = Some(clip(plan, 1_200));
        }
        if looks {
            r.end_task(task, TaskState::Done { summary: clip(&report.summary, MAX_STATUS_TEXT) });
        } else {
            t.step = TaskStep::Check;
        }
        Some(None)
    });
    let Some(gave_up) = taken else { return false };
    tracing::info!("workflow {}: the agent of {task} reported{}", live.id, if gave_up.is_some() { " that it cannot be done" } else { "" });
    if let Some(why) = gave_up {
        fault(core, live, task, Some(agent), TaskFault::GaveUp, &why);
    }
    true
}

// ───────────────────────────────── faults ─────────────────────────────────

/// The effort levels of the models workers run on (`fault` cannot wait for a list).
static LEVELS: Mutex<Vec<(ProviderId, String, Vec<String>)>> = Mutex::new(Vec::new());

/// After a restart nobody works yet: whoever had not reported waits for a place.
pub(super) fn after_restart(core: &Core, live: &Live) {
    let runs: Vec<(String, AgentId, Option<MessageId>)> = live.read(|r| r.status.tasks().filter(|t| r.works(t)).filter_map(|t| r.runs.get(&t.name).map(|x| (t.name.clone(), x.agent, x.after))).collect());
    let open: Vec<String> = runs.into_iter().filter(|(_, a, after)| core.agent_info(*a).is_ok_and(|i| finished(core, &i, *after).is_none())).map(|(t, ..)| t).collect();
    if !open.is_empty() {
        live.change(core, |r| r.stand(&open));
    }
}

/// The first look of this process.
async fn begin(core: &Arc<Core>, live: &Live, mem: &mut Mem) {
    if std::mem::replace(&mut mem.hands.begun, true) {
        return;
    }
    let (provider, model) = live.read(|r| (r.provider.clone(), r.model.clone()));
    if LEVELS.lock().iter().any(|(p, m, _)| *p == provider && *m == model) {
        return;
    }
    if let Some(m) = crate::tuning::model_info(core, &provider, &model).await {
        LEVELS.lock().push((provider, model, m.caps.reasoning.efforts));
    }
}

/// `agent` did not get `task` done (`None`: it has none): what comes next (`faults::next_step`) is carried out in the record.
/// False: the task has ended already, or another agent has it.
pub(super) fn fault(core: &Core, live: &Live, task: &str, agent: Option<AgentId>, fault: TaskFault, why: &str) -> bool {
    let why = if why.trim().is_empty() { fault.words().to_string() } else { why.trim().to_string() };
    let max_agents = PragmaSettings::read(|k| core.store.get_setting(k).ok().flatten()).max_agents;
    let next = live.change(core, |r| {
        let now = now_ms();
        let row = r.task(task).filter(|t| !t.state.is_finished() && r.has(task, agent))?.clone();
        let phase = r.status.phases.iter().find(|p| p.tasks.iter().any(|t| t.name == task))?;
        let alike = row.role == TaskRole::Worker && {
            // As it will be when this one has failed.
            let mut then = phase.clone();
            for t in then.tasks.iter_mut().filter(|t| t.name == task) {
                t.ask = Some(faults::TaskAsk { fault, why: clip(&why, MAX_STATUS_TEXT), owner: false, since_ms: now });
            }
            faults::shared_failure(&then).is_some_and(|(all, _)| all.iter().any(|n| n == task))
        };
        let used: usize = r.status.tasks().map(|t| t.tried.len()).sum();
        let spare = if r.status.spend.agents >= u32::from(max_agents) { 0 } else { faults::spare_agents(r.spec.task_count()).saturating_sub(used) };
        let next = faults::next_step(fault, row.role, r.spec.on_failure, row.tried.len() + 1, spare, alike);
        match next {
            NextStep::Fresh { keep, stronger } => {
                let run = r.runs.remove(task);
                match run.as_ref().filter(|_| keep) {
                    Some(x) => r.from.insert(task.to_string(), x.branch.clone()),
                    None => r.from.remove(task),
                };
                let known = LEVELS.lock().iter().find(|(p, m, _)| *p == r.provider && *m == r.model).map(|x| x.2.clone());
                let effort = if stronger { faults::stronger(&known.unwrap_or_default(), row.effort.as_deref()) } else { row.effort.clone() };
                let agent = run.as_ref().map(|x| x.agent).or(row.agent);
                r.past.extend(run.map(|x| (task.to_string(), x)));
                if let Some(t) = r.spec.task(task) {
                    r.ledger.replaced(t);
                }
                let t = r.task_mut(task)?;
                t.tried.extend(agent.map(|a| TaskTry::new(a, fault, &why, row.effort.clone(), now)));
                (t.state, t.step, t.agent, t.started_ms, t.effort) = (TaskState::Waiting, TaskStep::Work, None, None, effort);
                (t.check, t.changed, t.queued) = (None, None, false);
                // What held against others was the work of the one before it. (A repair goes on in the look it was in.)
                if !keep || t.review.as_ref().is_some_and(|v| v.state != ReviewState::Fixing) {
                    t.review = None;
                }
                t.note = faults::nth_agent(t.tried.len());
                r.ledger.show(&mut r.status);
            }
            NextStep::Ask => steer::ask(&mut r.status, task, fault, &why, fault == TaskFault::Stopped, now),
            NextStep::GiveUp => {
                r.end_task(task, failed(clip(&why, MAX_STATUS_TEXT)));
                // What it said about findings is worth nothing: they stand as before it.
                if row.role != TaskRole::Worker
                    && let Some(t) = r.spec.task(task)
                {
                    r.ledger.replaced(t);
                    r.ledger.release(task);
                }
                if let Some(t) = r.task_mut(task) {
                    (t.step, t.note) = (TaskStep::Work, None);
                }
                // What was proved about it is no defect of the result now.
                r.ledger.show(&mut r.status);
            }
            NextStep::TakeIt => {
                let t = r.task_mut(task)?;
                (t.step, t.queued, t.note) = (TaskStep::Merge, false, Some("merged although findings stand".into()));
            }
        }
        Some(next)
    });
    let Some(next) = next else { return false };
    tracing::info!("workflow {}: task {task}: {fault:?}, so {next:?}", live.id);
    live.wake.notify_one();
    true
}

pub(super) fn failed(error: impl Into<String>) -> TaskState { TaskState::Failed { error: error.into() } }

// ───────────────────────────────── words ─────────────────────────────────

/// Say something to the agent of `task`, in its room, and start its turn on it. Only a finish after this message counts
/// from now on. False when it does not reach it now: it is handed over when it is back.
pub(super) fn tell(core: &Core, live: &Live, task: &str, words: &str) -> bool { tell_after(core, live, task, words, |_| {}) }

/// [`tell`], with what is written down for it in the same write.
fn tell_after(core: &Core, live: &Live, task: &str, words: &str, f: impl FnOnce(&mut Run)) -> bool {
    live.change(core, |r| {
        if let Some(x) = r.runs.get_mut(task) {
            f(x);
            x.owe(words);
        }
    });
    post(core, live, task)
}

/// There is something the agent of `task` was not told yet, and it is known what.
fn owed(core: &Core, live: &Live, task: &str) -> bool {
    let Some((id, words)) = live.read(|r| r.runs.get(task).filter(|x| x.helped.untold).and_then(|x| Some((x.after?, x.helped.words.is_some())))) else { return false };
    words || matches!(core.store.get_message(id), Ok(Some(_)))
}

/// The engine's last message to the agent of `task`, as the record has it, goes into its room when it is not there yet
/// (mlcd may have gone away before that), and is handed over. False: it does not reach it now.
pub(super) fn post(core: &Core, live: &Live, task: &str) -> bool {
    let owed = live.read(|r| r.runs.get(task).filter(|x| x.helped.untold).and_then(|x| Some((x.agent, x.after?, x.helped.words.clone()))));
    let Some((agent, id, words)) = owed else { return false };
    let Ok(info) = core.agent_info(agent) else { return false };
    let msg = match core.store.get_message(id) {
        Ok(Some(m)) => m,
        Ok(None) => {
            let Some(words) = words else { return false };
            let m = Message { id, ..crate::agents::text_message(info.category, info.room, Author::System, &words) };
            core.publish(Event::MessageCreated(m.clone()));
            m
        }
        Err(e) => {
            tracing::warn!("workflow {}: the room of the agent of {task} could not be read: {e}", live.id);
            return false;
        }
    };
    let given = core.deliver(&info, &msg, &msg.text(), MentionRole::Routed, Vec::new(), Vec::new()) || core.dispatched.has(msg.id, info.id);
    if given {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task).filter(|x| x.after == Some(id)) {
                (x.helped.untold, x.helped.words) = (false, None);
            }
        });
    }
    given
}

/// An agent of a workflow posts `text` in a room. False: it is shown there and wakes nobody. The error is for the agent.
pub(super) fn may_post(core: &Core, live: &Live, task: &str, agent: AgentId, text: &str) -> anyhow::Result<bool> {
    let posts = live.change(core, |r| {
        let runs = r.task(task).is_some_and(|t| t.state == TaskState::Running);
        let x = r.runs.get_mut(task).filter(|x| runs && x.agent == agent)?;
        // Its report comes this way too, and is no post.
        if crate::spawn::is_finish(text) {
            return Some(0);
        }
        x.helped.posts = x.helped.posts.saturating_add(1);
        Some(x.helped.posts)
    });
    match posts {
        Some(n) if n > swarm::MAX_POSTS => anyhow::bail!(swarm::POSTS_OVER),
        Some(_) => Ok(false),
        None => Ok(true),
    }
}

/// Hand a worker its task: the message is posted once (its id is recorded) and delivered. `again`: it did not take a
/// turn on it. False when it could not be handed over now.
pub(super) fn hand(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, again: bool) -> bool {
    let (run, words) = live.read(|r| (r.runs.get(task).cloned(), r.words(&owner.spec.name, |v| v.brief(task, r.runs.get(task).is_some_and(|x| x.takes_over)))));
    let (Some(run), Some(words)) = (run, words) else { return false };
    let Ok(info) = core.agent_info(run.agent) else { return false };
    let mut msg = crate::agents::text_message(info.category, info.room, Author::Agent(owner.id), &words);
    msg.id = run.message;
    if !matches!(core.store.get_message(msg.id), Ok(Some(_))) {
        core.publish(Event::MessageCreated(msg.clone()));
    }
    if again {
        core.dispatched.release(msg.id, info.id);
    }
    let named = vec![MentionedAgent { id: info.id, name: info.spec.name.clone() }];
    let given = core.deliver(&info, &msg, &words, MentionRole::Delegated { by: owner.id }, named, Vec::new()) || core.dispatched.has(msg.id, info.id);
    if given && !run.delivered {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.delivered = true;
            }
        });
    }
    given
}

/// Say something to an agent in its room, as the system, and start its turn on it. The message.
pub(super) fn say(core: &Core, info: &AgentInfo, words: &str) -> MessageId {
    let msg = crate::agents::text_message(info.category, info.room, Author::System, words);
    core.publish(Event::MessageCreated(msg.clone()));
    core.deliver(info, &msg, words, MentionRole::Routed, Vec::new(), Vec::new());
    msg.id
}

/// A worker that is back goes on: with what it was owed, its task if it never began, else a word to go on.
fn go_on(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, agent: AgentId) {
    let Ok(info) = core.agent_info(agent) else { return };
    if core.agent_rt(agent).is_some_and(|rt| rt.handle.has_pending_input()) {
        return;
    }
    if owed(core, live, task) {
        post(core, live, task);
    } else if said(core, &info).is_some() {
        tell(core, live, task, swarm::GO_ON);
    } else {
        hand(core, live, owner, task, true);
    }
}

// ───────────────────────────────── places ─────────────────────────────────

/// More work than may at once (the limit was lowered). Whoever is not in a turn gives its place back then.
fn above(core: &Core, live: &Live) -> bool {
    let most = crate::pragma::max_parallel(core);
    live.read(|r| r.working() > r.at_once(most))
}

/// The agent of `task` waits for a place from now on. Whoever gives them out has it go on.
fn stand(core: &Core, live: &Live, task: &str) -> Seen {
    tracing::info!("workflow {}: more agents work than may, so the one of {task} waits", live.id);
    live.change(core, |r| r.stand(&[task.to_string()]));
    Seen::Working
}

// ───────────────────────────────── what its room says ─────────────────────────────────

/// A call an agent made, without its answer.
struct Call {
    name: String,
    input: String,
}

impl Call {
    fn changes_files(&self) -> bool {
        const EDITS: &[&str] = &["write_file", "edit_file", "multi_edit", "apply_patch", "delete_file", "resolve_conflict", "Write", "Edit", "MultiEdit", "NotebookEdit"];
        EDITS.contains(&self.name.as_str())
    }
}

/// The calls of these messages by this agent, oldest first. Waiting for something that runs is no call here.
fn calls(all: &[Message], agent: AgentId) -> Vec<Call> {
    const WAITS: &[&str] = &["BashOutput", "TaskOutput", "KillShell", "Monitor", "delegate"];
    let parts = all.iter().filter(|m| m.author == Author::Agent(agent)).flat_map(|m| &m.parts);
    parts
        .filter_map(|p| match p {
            Part::ToolCall { name, input, .. } => Some(Call { name: name.rsplit("__").next().unwrap_or(name).to_string(), input: input.to_string() }),
            _ => None,
        })
        .filter(|c| !WAITS.contains(&c.name.as_str()))
        .collect()
}

/// The last call was made again and again with hardly another one between, and nothing was edited: the call, how often.
fn looping(calls: &[Call]) -> Option<(String, usize)> {
    let tail = &calls[calls.iter().rposition(Call::changes_files).map_or(0, |i| i + 1)..];
    let last = tail.last()?;
    let same = |c: &Call| c.name == last.name && c.input == last.input;
    let at: Vec<usize> = tail.iter().enumerate().filter(|(_, c)| same(c)).map(|(i, _)| i).collect();
    let from = *at.get(at.len().checked_sub(LOOP)?)?;
    let others: HashSet<(&str, &str)> = tail[from..].iter().filter(|c| !same(c)).map(|c| (c.name.as_str(), c.input.as_str())).collect();
    (others.len() <= LOOP_OTHERS).then(|| (format!("{} {}", last.name, clip(&last.input, 160)), at.len()))
}

/// Its room from before and since the engine's last message to it.
fn room_since(core: &Core, info: &AgentInfo, since: MessageId) -> (Vec<Message>, Vec<Message>) {
    let mut before = core.history(info.room, None, CALLS_IN).unwrap_or_default();
    let after = match before.iter().position(|m| m.id == since) {
        Some(i) => before.split_off(i + 1),
        // Not posted yet: all of it was before.
        None if !crate::spawn::was_posted(core, since) => Vec::new(),
        None => std::mem::take(&mut before),
    };
    (before, after)
}

/// In the turn that just ended it got further: its branch moved, or it made a call it had not made before.
async fn got_further(core: &Arc<Core>, live: &Live, info: &AgentInfo, task: &str, run: &Run) -> bool {
    let head = land::heads(core, info.category, vec![run.branch.clone()]).await.remove(&run.branch);
    let moved = head.is_some() && run.head.as_ref().or(run.base.as_ref().filter(|_| !run.takes_over)).is_some_and(|h| Some(h) != head.as_ref());
    if head.is_some() && head != run.head {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.head = head;
            }
        });
    }
    let (before, after) = room_since(core, info, run.after.unwrap_or(run.message));
    let known: HashSet<(String, String)> = calls(&before, info.id).into_iter().map(|c| (c.name, c.input)).collect();
    // (A report that was refused is no step further, in whatever words.)
    moved || calls(&after, info.id).into_iter().any(|c| c.name != "finish_task" && !known.contains(&(c.name, c.input)))
}

pub(super) async fn online(core: &Arc<Core>, agent: AgentId) -> Result<(), Off> {
    match core.agent_on(&AgentRef::Id { id: agent }, None).await {
        Ok(AgentSwitch { outcome: SwitchOutcome::Refused { reason }, .. }) => Err(Off::Room(reason)),
        Ok(_) => Ok(()),
        Err(e) => Err(Off::Failed(e.message)),
    }
}

/// The agent's last words in its room.
fn said(core: &Core, info: &AgentInfo) -> Option<String> {
    let msgs = core.history(info.room, None, 100).ok()?;
    msgs.iter().rev().find(|m| m.author == Author::Agent(info.id)).map(|m| m.text())
}

/// How its task ended, as its room has it after the message `after`: its finish message, or the `finish_task` that succeeded when that message
/// could not be posted any more (mlcd went away between the two).
fn finished(core: &Core, info: &AgentInfo, after: Option<MessageId>) -> Option<String> {
    last_finish(core, info, after).or_else(|| {
        if after.is_some_and(|a| !crate::spawn::was_posted(core, a)) {
            return None;
        }
        let mut msgs = core.history(info.room, None, 20).ok()?;
        if let Some(i) = msgs.iter().position(|m| Some(m.id) == after) {
            msgs.drain(..=i);
        }
        crate::resume::finished_in(msgs.iter().rev().find(|m| m.author == Author::Agent(info.id))?)
    })
}

/// The last thing in its room is its own message, stopped by a person.
fn was_stopped(core: &Core, info: &AgentInfo) -> bool {
    core.history(info.room, None, 1).is_ok_and(|m| m.last().is_some_and(|m| m.author == Author::Agent(info.id) && m.status == MessageStatus::Cancelled))
}

/// A question, plan or permission of this agent waits for the owner.
pub(super) fn has_cards(core: &Core, info: &AgentInfo) -> bool {
    crate::plans::list(core, None, Some(info.id), true).is_ok_and(|l| !l.is_empty())
        || core.store.list_pending_permissions(Some(info.category)).is_ok_and(|l| l.iter().any(|p| p.agent == info.id))
}

fn held(h: &UsageHold, who: &str, agent: AgentId) -> Seen {
    let wait = |kind: WaitKind, text: String, account: bool| Seen::Waits(Wait { kind, text, agent: Some(agent), merge: None, account });
    let note = h.note.as_deref().map(|n| n.trim_end_matches('.').to_string());
    if h.auto_resumes() {
        return match note {
            // Its own cap, or a provider that broke off: the others are not concerned.
            Some(why) => wait(WaitKind::Limit, format!("{who} pauses and goes on by itself: {why}."), false),
            None => wait(WaitKind::Limit, format!("{who} waits for the limit of {} to reset, and goes on by itself.", h.provider), true),
        };
    }
    wait(WaitKind::Owner, format!("{who} waits for you to resume it: {}.", note.unwrap_or_else(|| "its limit is reached".into())), false)
}

/// Look at the worker of a running task, and help it on when it stopped.
async fn worker(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, task: &str, run: &Run) -> Seen {
    let who = at_name(&run.name);
    let wait = |kind: WaitKind, text: String| Seen::Waits(Wait { kind, text, agent: Some(run.agent), merge: None, account: false });
    let read = || match core.agent_info(run.agent) {
        Ok(i) => Ok(i),
        Err(e) if e.code == ErrorCode::NotFound => Err(Seen::Fault(TaskFault::Stopped, "was removed before it finished".into())),
        Err(_) => Err(Seen::Soon(SETTLE)),
    };
    let info = match read() {
        Ok(i) => i,
        Err(s) => return s,
    };
    mem.rooms.insert(info.room, info.id);
    if let Some(f) = &info.meta.fired {
        return Seen::Fault(TaskFault::Stopped, format!("was let go: {}", f.reason));
    }
    let back = mem.restart.contains(task);
    if back && let Some(s) = finished(core, &info, run.after) {
        return Seen::Reported(s);
    }
    let state = core.effective_state(&info);
    let quiet = crate::quiesce::is_quiesced(core);
    let on_hold = |h: &UsageHold| if above(core, live) { stand(core, live, task) } else { held(h, &who, info.id) };
    let restarting = || wait(WaitKind::Room, format!("{who} goes on after the restart for an update."));
    let set = |f: &dyn Fn(&mut Run)| {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                f(x);
            }
        })
    };
    if state.lifecycle() != Lifecycle::Busy {
        mem.hands.quiet.remove(&info.id);
    }
    if state.lifecycle() != Lifecycle::Error {
        mem.hands.crashed.remove(&info.id);
    }
    match state.lifecycle() {
        Lifecycle::Busy => {
            mem.restart.remove(task);
            mem.idle.remove(&info.id);
            if matches!(state, AgentState::AwaitingPermission { .. }) {
                mem.hands.quiet.remove(&info.id);
                return wait(WaitKind::Owner, format!("{who} needs your permission to go on."));
            }
            busy(core, live, mem, &info, task, run, &state, quiet)
        }
        Lifecycle::OnlineIdle => {
            let Some(rt) = core.agent_rt(info.id) else { return Seen::Soon(SETTLE) };
            // About to begin a turn, or ending one: its state says which when it is time.
            if !rt.handle.at_rest() {
                return Seen::Soon(SETTLE);
            }
            if let Some(h) = &info.meta.hold {
                return on_hold(h);
            }
            if has_cards(core, &info) {
                return wait(WaitKind::Owner, format!("{who} waits for your answer."));
            }
            // The engine cut its turn, and here is why.
            if let Some(words) = run.helped.cut.as_ref().filter(|_| !quiet) {
                mem.restart.remove(task);
                mem.idle.remove(&info.id);
                if above(core, live) {
                    live.change(core, |r| if let Some(x) = r.runs.get_mut(task) { x.owe(words) });
                    return stand(core, live, task);
                }
                tell(core, live, task, words);
                return Seen::Soon(SETTLE);
            }
            let left = mem.settling(info.id, rt.handle.turn());
            if run.delivered && !left.is_zero() {
                return Seen::Soon(left);
            }
            if let Some(s) = finished(core, &info, run.after) {
                return Seen::Reported(s);
            }
            if quiet {
                return restarting();
            }
            let stopped = !back && run.delivered && !owed(core, live, task) && was_stopped(core, &info);
            if !stopped && above(core, live) {
                return stand(core, live, task);
            }
            // mlcd cut its turn (or dropped its task from the mailbox), not a person, and nobody told it to continue.
            if back {
                mem.restart.remove(task);
                mem.idle.remove(&info.id);
                go_on(core, live, owner, task, info.id);
                return Seen::Soon(SETTLE);
            }
            if !run.delivered {
                hand(core, live, owner, task, false);
                return Seen::Soon(SETTLE);
            }
            if owed(core, live, task) {
                mem.idle.remove(&info.id);
                post(core, live, task);
                return Seen::Soon(SETTLE);
            }
            if stopped {
                return Seen::Fault(TaskFault::Stopped, "was stopped by the owner before it finished".into());
            }
            let last = said(core, &info);
            let words = || last.as_deref().map(|w| clip(w, 200)).filter(|w| !w.is_empty()).unwrap_or_else(|| "(none)".into());
            mem.idle.remove(&info.id);
            if last.is_some() && got_further(core, live, &info, task, run).await {
                if run.helped.goes >= MAX_GOES {
                    return Seen::Fault(TaskFault::NoReport, format!("no report in {MAX_GOES} turns; its last words: {}", words()));
                }
                tell_after(core, live, task, swarm::CONTINUE, |x| (x.helped.goes, x.nudges) = (x.helped.goes + 1, 0));
                return Seen::Soon(SETTLE);
            }
            if run.nudges >= MAX_NUDGES {
                return Seen::Fault(TaskFault::NoReport, format!("no report, also after {MAX_NUDGES} reminders; its last words: {}", words()));
            }
            if last.is_some() {
                tell_after(core, live, task, swarm::NUDGE, |x| x.nudges += 1);
            } else {
                set(&|x| x.nudges += 1);
                hand(core, live, owner, task, true);
            }
            Seen::Soon(SETTLE)
        }
        Lifecycle::Error => {
            let error = match &state {
                AgentState::Failed { error } => clip(error, 600),
                _ => "it stopped with an error".into(),
            };
            if let Some(h) = &info.meta.hold {
                return on_hold(h);
            }
            if quiet {
                return restarting();
            }
            if !back {
                if room::trouble(core, live, mem, task, &error) {
                    return room::waits(live, Some(info.id)).map_or(Seen::Soon(SETTLE), Seen::Waits);
                }
                if run.retries >= MAX_RETRIES {
                    return Seen::Fault(TaskFault::Crashed, error);
                }
                let since = *mem.hands.crashed.entry(info.id).or_insert_with(Instant::now);
                let left = core.cfg.swarm.crashed.saturating_sub(since.elapsed());
                if !left.is_zero() {
                    return Seen::Soon(left);
                }
                if above(core, live) {
                    return stand(core, live, task);
                }
                set(&|x| x.retries += 1);
            }
            mem.idle.remove(&info.id);
            match online(core, info.id).await {
                Ok(()) => {
                    mem.restart.remove(task);
                    mem.hands.crashed.remove(&info.id);
                    go_on(core, live, owner, task, info.id);
                    Seen::Working
                }
                Err(Off::Room(why)) => {
                    if !back {
                        set(&|x| x.retries = x.retries.saturating_sub(1));
                    }
                    wait(WaitKind::Room, format!("{who} waits for room to go on: {why}"))
                }
                Err(Off::Failed(why)) => Seen::Fault(TaskFault::Crashed, format!("{error} (it could not be brought back: {why})")),
            }
        }
        Lifecycle::Offline => {
            // Changing an agent's model stops and starts it under this lock: once it is ours, offline means offline.
            drop(core.lifecycle.lock().await);
            let info = match read() {
                Ok(i) => i,
                Err(s) => return s,
            };
            let state = core.effective_state(&info);
            if state.lifecycle() != Lifecycle::Offline || closing(core) || info.meta.fired.is_some() {
                return Seen::Soon(BURST);
            }
            if let AgentState::Finished { summary } = &state
                && !summary.trim().is_empty()
                && run.after.is_none()
            {
                return Seen::Reported(summary.clone());
            }
            if let Some(s) = finished(core, &info, run.after) {
                return Seen::Reported(s);
            }
            // Turned off by hand is the owner's decision, also while it waited for a limit, a place or the end of a restart.
            // What mlcd turned off or did not bring back is not.
            if !core.activity.was_evicted(info.id) {
                mem.restart.remove(task);
                return Seen::Fault(TaskFault::Stopped, "was turned off before it finished".into());
            }
            if let Some(h) = &info.meta.hold {
                return on_hold(h);
            }
            if has_cards(core, &info) {
                return wait(WaitKind::Owner, format!("{who} waits for your answer."));
            }
            if quiet {
                return restarting();
            }
            if above(core, live) {
                return stand(core, live, task);
            }
            match online(core, info.id).await {
                Ok(()) => {
                    mem.restart.remove(task);
                    mem.idle.remove(&info.id);
                    go_on(core, live, owner, task, info.id);
                    Seen::Working
                }
                Err(Off::Room(why)) => wait(WaitKind::Room, format!("{who} waits for room to go on: {why}")),
                Err(Off::Failed(why)) => Seen::Fault(TaskFault::Crashed, format!("could not be brought back online: {why}")),
            }
        }
    }
}

/// An agent in a turn: is it alive, and does it get anywhere? The first time its turn is cut and it is told what was seen.
#[allow(clippy::too_many_arguments)]
fn busy(core: &Core, live: &Live, mem: &mut Mem, info: &AgentInfo, task: &str, run: &Run, state: &AgentState, quiesced: bool) -> Seen {
    let now = now_ms();
    // A build that waits for its turn is a sign of life, and nobody is judged while mlcd waits for an update.
    if quiesced || crate::build_slots::waits(core, info.id) {
        mem.heard.insert(info.id, now);
    }
    let silent = mem.hands.quiet.entry(info.id).or_default().look(now, mem.heard.get(&info.id).copied());
    let times = &core.cfg.swarm;
    let most = if matches!(state, AgentState::RunningTool { name } if name.ends_with("delegate")) { times.silent_delegate } else { times.silent };
    let cut = |words: String, f: &dyn Fn(&mut Helped)| {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.helped.cut = Some(words);
                f(&mut x.helped);
            }
        });
        if let Some(rt) = core.agent_rt(info.id) {
            rt.handle.cancel();
        }
        Seen::Soon(BRIEF)
    };
    if Duration::from_millis(silent) >= most {
        if run.helped.silent || run.helped.cut.is_some() {
            return Seen::Fault(TaskFault::Silent, format!("no sign of life for {} minutes, twice", most.as_secs().div_ceil(60)));
        }
        tracing::warn!("workflow {}: the agent of {task} is silent; its turn is cut", live.id);
        mem.hands.quiet.remove(&info.id);
        return cut(swarm::GO_ON.into(), &|h| h.silent = true);
    }
    // Its turn is ending.
    if run.helped.cut.is_some() {
        return Seen::Soon(SETTLE);
    }
    // Its reports are refused again and again, whatever words it gives them.
    if usize::from(run.helped.refused) >= LOOP {
        if run.helped.looped {
            return Seen::Fault(TaskFault::Looping, format!("its report was refused {} times, and it did not put it right: {}", run.helped.refused, run.helped.refusal));
        }
        tracing::warn!("workflow {}: the reports of the agent of {task} are refused again and again; its turn is cut", live.id);
        return cut(swarm::refused(&run.helped.refusal, run.helped.refused.into()), &|h| {
            h.looped = true;
            h.accepted();
        });
    }
    let mut next = most.saturating_sub(Duration::from_millis(silent)).clamp(BRIEF, SAFETY);
    // Reading what each of forty agents has done costs more than what it finds: less often then.
    let every = LOOK_AT_CALLS * mem.hands.quiet.len().div_ceil(FEW).max(1) as u32;
    let wait = mem.hands.calls.get(&info.id).map(|at| every.saturating_sub(at.elapsed())).unwrap_or_default();
    if !wait.is_zero() {
        next = next.min(wait);
    } else {
        mem.hands.calls.insert(info.id, Instant::now());
        if let Some((call, times)) = looping(&calls(&room_since(core, info, run.after.unwrap_or(run.message)).1, info.id)) {
            if run.helped.looped {
                return Seen::Fault(TaskFault::Looping, format!("made the same call {times} times and changed nothing: {call}"));
            }
            tracing::warn!("workflow {}: the agent of {task} repeats itself; its turn is cut", live.id);
            return cut(swarm::looped(&call, times), &|h| h.looped = true);
        }
    }
    // Nothing wakes the workflow for an agent that says nothing.
    Seen::Soon(next)
}

/// Turn off the workers whose task has ended, so they take no room. One that finished and got more to do keeps on
/// until that is done; a cancelled or failed one is stopped, and what it had written is saved on its branch. Answers
/// when to look again at one that is still on: [`BRIEF`] when it is between two turns.
pub(super) async fn release(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Option<Duration> {
    // One that the owner stopped stays as it is: he may write to it, and it goes on. What it wrote is saved once it rests.
    let stopped: Vec<(String, AgentId)> = live.read(|r| {
        let all = r.status.tasks().filter(|t| waits_for_owner(t) && !r.status.state.is_finished() && !r.cancelling);
        all.filter_map(|t| Some((t.name.clone(), r.runs.get(&t.name).filter(|x| !x.helped.saved && !x.released)?.agent))).collect()
    });
    for (task, agent) in stopped {
        let Ok(info) = core.agent_info(agent) else { continue };
        if core.agent_rt(agent).is_some_and(|rt| !rt.handle.at_rest()) || closing(core) {
            continue;
        }
        save_unfinished(core, live, &info, true).await;
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(&task) {
                x.helped.saved = true;
            }
        });
    }
    let due: Vec<(AgentId, bool)> = live.read(|r| {
        let over = r.cancelling || r.status.state.is_finished();
        let ended = r.runs.iter().filter_map(|(n, x)| r.task(n).filter(|t| t.state.is_finished() && (over || !waits_for_owner(t))).map(|t| (x, t.is_done())));
        ended.chain(r.past.iter().map(|(_, x)| (x, false))).filter(|(x, _)| !x.released).map(|(x, done)| (x.agent, done)).collect()
    });
    if due.is_empty() {
        return None;
    }
    // All of them hear it first: turning them off one by one waits for each to stop.
    let stopped: Vec<AgentId> = due.iter().filter(|d| !d.1).map(|d| d.0).collect();
    for rt in stopped.iter().filter_map(|id| core.agent_rt(*id)) {
        rt.handle.cancel();
    }
    // One that waits for a permission ends its turn on the cancel. Denied before that, an external agent (`claude`)
    // would ask its model what to do about the denial.
    let end = Instant::now() + CANCELLED;
    let asks = |id: &AgentId| core.agent_rt(*id).is_some_and(|rt| matches!(rt.handle.info().state, AgentState::AwaitingPermission { .. }));
    while stopped.iter().any(asks) && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut again: Option<Duration> = None;
    let mut later = |d: Duration| again = Some(again.map_or(d, |a| a.min(d)));
    for (id, done) in due {
        if let Some(left) = mem.hands.stays.get(&id).map(|(_, at)| at.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero()) {
            later(left);
            continue;
        }
        match core.agent_info(id) {
            Err(e) if e.code == ErrorCode::NotFound => {}
            Err(_) => {
                later(SAFETY);
                continue;
            }
            Ok(info) => {
                let life = core.effective_state(&info).lifecycle();
                let between = core.agent_rt(id).is_some_and(|rt| !rt.handle.at_rest());
                if closing(core) || (done && life == Lifecycle::Busy) {
                    later(SAFETY);
                    continue;
                }
                if done && between {
                    later(BRIEF);
                    continue;
                }
                if life != Lifecycle::Offline {
                    core.deny_pending_of(info.category, &[id], "the workflow stopped this agent");
                    if let Err(e) = core.agent_off(&AgentRef::Id { id }, true).await {
                        tracing::warn!("workflow {}: turn off {}: {}", live.id, info.spec.name, e.message);
                        mem.hands.stays.insert(id, (e.message, Instant::now() + SAFETY));
                        later(SAFETY);
                        continue;
                    }
                    mem.hands.stays.remove(&id);
                    // While mlcd stops nobody is written down as off: the next one brings it back, and turns it off.
                    if closing(core) {
                        return Some(SAFETY);
                    }
                }
                if !done {
                    save_unfinished(core, live, &info, false).await;
                }
            }
        }
        live.change(core, |r| {
            let past = r.past.iter_mut().map(|(_, x)| x);
            for x in r.runs.values_mut().chain(past).filter(|x| x.agent == id) {
                x.released = true;
            }
        });
    }
    again
}

/// A stopped worker commits nothing any more: what its working copy holds goes on its own branch, which is where the
/// report sends the reader. It is not merged. `rests`: it is still online, between two turns.
async fn save_unfinished(core: &Arc<Core>, live: &Live, info: &AgentInfo, rests: bool) {
    // Nobody brings it back meanwhile.
    let _guard = core.lifecycle.lock().await;
    if (!rests && core.agent_rt(info.id).is_some()) || !info.workdir.is_dir() {
        return;
    }
    let saved = async {
        let ws = core.cat_rt(info.category)?.repo.workspace(&info.branch, &info.workdir).await.map_err(vcs_err)?;
        let saved = ws.commit(Author::Agent(info.id), &format!("Unfinished work of {} (stopped)", info.spec.name)).await.map_err(vcs_err);
        if let Err(e) = ws.close().await {
            tracing::debug!("close workspace of {:?}: {e}", info.id);
        }
        saved
    };
    match saved.await {
        Ok(Some(changeset)) => core.publish(Event::Committed { category: info.category, changeset }),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("workflow {}: the unfinished work of {} could not be committed: {}", live.id, info.spec.name, e.message);
            let note = format!("The unfinished work of {} could not be saved on its branch ({}). Its files are still in its working copy, {}.", at_name(&info.spec.name), e.message.trim_end_matches('.'), info.workdir.display());
            live.change(core, |r| r.status.notes.push(note));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_that_slept_makes_nobody_silent() {
        let (mut q, min) = (Quiet::default(), 60_000);
        assert_eq!(q.look(1_000_000, None), 0);
        // Looked at every 30 s, nothing heard.
        assert_eq!(q.look(1_030_000, Some(990_000)), 30_000);
        // Eight hours asleep count as one minute.
        assert_eq!(q.look(1_030_000 + 8 * 60 * min, Some(990_000)), 90_000);
        // A clock that was set back counts nothing.
        assert_eq!(q.look(2_000_000, None), 90_000);
        // A sign of life since the last look.
        assert_eq!(q.look(2_030_000, Some(2_010_000)), 0);
        assert_eq!(q.look(2_050_000, Some(2_010_000)), 20_000);
    }

    fn call(name: &str, input: &str) -> Call { Call { name: name.into(), input: input.into() } }

    #[test]
    fn six_equal_calls_without_an_edit_are_a_loop() {
        let test = || call("run_command", "cargo test");
        let mut all: Vec<Call> = (0..5).map(|_| test()).collect();
        assert!(looping(&all).is_none());
        all.push(test());
        assert_eq!(looping(&all).unwrap().1, 6);
        // An edit begins the count again.
        all.push(call("edit_file", "a.rs"));
        all.push(test());
        assert!(looping(&all).is_none());
        // Two calls in turn are a loop too, but not a command between six different ones: those may change files.
        let turns: Vec<Call> = (0..12).map(|i| if i % 2 == 0 { call("read_file", "a.rs") } else { test() }).collect();
        assert!(looping(&turns).is_some());
        let tries: Vec<Call> = (0..12).map(|i| if i % 2 == 0 { call("run_command", &format!("sed -i '' s/{i}/x/ a.rs")) } else { test() }).collect();
        assert!(looping(&tries).is_none());
    }

    #[test]
    fn a_report_is_recognised_by_its_start() {
        assert!(is_same("Wrote a.\nMore.", " Wrote a.\nMore."));
        assert!(is_same(&"a".repeat(20_000), &"a".repeat(16_000)));
        assert!(!is_same("Wrote a.", "Wrote b."));
    }
}
