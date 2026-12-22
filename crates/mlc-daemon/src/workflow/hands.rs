//! The agents of a workflow that work now, watched (docs/specs/pragma-engine.md §6, §13): their states, how long they are
//! quiet, how they are helped on, what went wrong with them, and turning them off when their task is over.
//!
//! * [`watch`] looks at every task whose agent works.
//! * [`reported`]: an agent called `finish_task` (from the spawn watcher).
//! * [`fault`]: an agent did not get its task done; [`tell`]: say something to the agent of a task.
//! * [`release`]: agents whose task has ended take no room any more.

use super::run::{BRIEF, BURST, CANCELLED, Mem, SAFETY, SETTLE, Step, Wait, closing};
use super::{Live, Run, text};
use crate::core::{Core, vcs_err};
use crate::routing::at_name;
use crate::spawn::last_finish;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::{MentionRole, MentionedAgent};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Times a worker is told to go on.
const MAX_NUDGES: u8 = 2;
/// Times a worker is brought back after an error.
const MAX_RETRIES: u8 = 1;
/// A busy worker that says and does nothing for this long has failed.
const SILENT_MS: Millis = 60 * 60_000;
/// The longest wait for a person or for room.
const WAIT_MS: Millis = 24 * 60 * 60_000;

/// A running task's worker, as it is now.
enum Seen {
    Working,
    /// Not decided yet: look again after this.
    Soon(Duration),
    Waits(Wait),
    Ended(TaskState),
}

/// Why an agent is not online.
pub(super) enum Off {
    Room(String),
    Failed(String),
}

/// Look at the agent of every task that works.
pub(super) async fn watch(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Step {
    let (mut soon, mut ended) = (Step::Idle, false);
    let runs: Vec<(String, Option<Run>)> = live.read(|r| r.status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Work).map(|t| (t.name.clone(), r.runs.get(&t.name).cloned())).collect());
    for (task, run) in runs {
        let seen = match &run {
            Some(run) => worker(core, live, mem, owner, &task, run).await,
            None => Seen::Ended(failed("its worker is not known")),
        };
        // What was seen while the agents were being stopped is not about their work.
        if closing(core) {
            return Step::Soon(SAFETY);
        }
        match waited(core, live, &task, seen) {
            Seen::Working => {}
            Seen::Soon(d) => soon = Step::Soon(if let Step::Soon(x) = soon { x.min(d) } else { d }),
            Seen::Waits(w) => mem.waits.push(w),
            Seen::Ended(state) => {
                tracing::info!("workflow {}: task {task} ended: {}", live.id, if matches!(state, TaskState::Done { .. }) { "done" } else { "failed" });
                live.change(core, |r| r.end_task(&task, state));
                ended = true;
            }
        }
    }
    if ended { Step::Changed } else { soon }
}

/// The agent of a task called `finish_task` (seen by the spawn watcher). `true`: that was for its workflow and is recorded.
pub(super) fn reported(core: &Core, live: &Live, child: &AgentInfo, task: &str, summary: &str) -> bool {
    let state = text::outcome(summary);
    live.change(core, |r| {
        let Some(released) = r.runs.get(task).filter(|x| x.agent == child.id).map(|x| x.released) else { return false };
        match r.task(task).map(|t| t.state.clone()) {
            Some(TaskState::Running) => r.end_task(task, state),
            // The same finish, already read from the room.
            Some(t) if t == state => true,
            // It was being stopped when it finished.
            Some(TaskState::Cancelled | TaskState::Failed { .. }) => !released,
            _ => false,
        }
    })
}

/// The agent of `task` did not get it done: what comes next (`faults::next_step`) is carried out in the record.
#[allow(dead_code)]
pub(super) fn fault(core: &Core, live: &Live, task: &str, fault: TaskFault, why: &str) {
    live.change(core, |r| r.end_task(task, failed(if why.trim().is_empty() { fault.words().to_string() } else { why.trim().to_string() })));
}

/// Say something to the agent of `task`, in its room, and start its turn on it. Only a finish after this message counts
/// from now on. False when its agent cannot be told now.
pub(super) fn tell(core: &Core, live: &Live, task: &str, words: &str) -> bool {
    let Some(info) = live.read(|r| r.runs.get(task).map(|x| x.agent)).and_then(|a| core.agent_info(a).ok()) else { return false };
    let msg = crate::agents::text_message(info.category, info.room, Author::System, words);
    live.change(core, |r| {
        if let Some(x) = r.runs.get_mut(task) {
            x.after = Some(msg.id);
        }
    });
    core.publish(Event::MessageCreated(msg.clone()));
    core.deliver(&info, &msg, words, MentionRole::Routed, Vec::new(), Vec::new())
}

pub(super) fn failed(error: impl Into<String>) -> TaskState { TaskState::Failed { error: error.into() } }

/// Remember since when a worker waits for a person or for room; after 24 hours its task has failed.
fn waited(core: &Core, live: &Live, task: &str, seen: Seen) -> Seen {
    let what = match &seen {
        Seen::Waits(w) if w.kind == WaitKind::Owner => Some("waited 24 hours for the owner"),
        Seen::Waits(w) if w.kind == WaitKind::Room => Some("waited 24 hours for room to go on"),
        _ => None,
    };
    // Asked for every worker at every look: most wait for nothing and have nothing to write.
    if what.is_none() && live.read(|r| r.runs.get(task).is_none_or(|x| x.waits_since.is_none())) {
        return seen;
    }
    let since = live.change(core, |r| {
        let run = r.runs.get_mut(task)?;
        run.waits_since = what.map(|_| run.waits_since.unwrap_or_else(now_ms));
        run.waits_since
    });
    match (what, since) {
        (Some(what), Some(since)) if now_ms().saturating_sub(since) > WAIT_MS => Seen::Ended(failed(what)),
        _ => seen,
    }
}

/// Hand a worker its task: the message is posted once (its id is recorded) and delivered. `again`: it did not take a
/// turn on it. False when it could not be handed over now.
pub(super) fn hand(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, again: bool) -> bool {
    let (run, words) = live.read(|r| (r.runs.get(task).cloned(), text::task(r, &owner.spec.name, task)));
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

/// Say something to an agent in its room, as the system, and start its turn on it.
pub(super) fn say(core: &Core, info: &AgentInfo, words: &str) -> bool {
    let msg = crate::agents::text_message(info.category, info.room, Author::System, words);
    core.publish(Event::MessageCreated(msg.clone()));
    core.deliver(info, &msg, words, MentionRole::Routed, Vec::new(), Vec::new())
}

/// A worker that is back online goes on: with what it was owed, its task if it never began, else a word to go on.
fn go_on(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, agent: AgentId) {
    let Ok(info) = core.agent_info(agent) else { return };
    if core.agent_rt(agent).is_some_and(|rt| rt.handle.has_pending_input()) {
        return;
    }
    if said(core, &info).is_some() {
        tell(core, live, task, text::GO_ON);
    } else {
        hand(core, live, owner, task, true);
    }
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
        Err(e) if e.code == ErrorCode::NotFound => Err(Seen::Ended(failed("was removed before it finished"))),
        Err(_) => Err(Seen::Soon(SETTLE)),
    };
    let info = match read() {
        Ok(i) => i,
        Err(s) => return s,
    };
    mem.rooms.insert(info.room, info.id);
    if let Some(f) = &info.meta.fired {
        return Seen::Ended(failed(format!("was let go: {}", f.reason)));
    }
    let back = mem.restart.contains(task);
    if back && let Some(s) = finished(core, &info, run.after) {
        return Seen::Ended(text::outcome(&s));
    }
    let state = core.effective_state(&info);
    let quiet = crate::quiesce::is_quiesced(core);
    let restarting = || wait(WaitKind::Room, format!("{who} goes on after the restart for an update."));
    match state.lifecycle() {
        Lifecycle::Busy => {
            mem.restart.remove(task);
            mem.idle.remove(&info.id);
            if matches!(state, AgentState::AwaitingPermission { .. }) {
                mem.heard.insert(info.id, now_ms());
                return wait(WaitKind::Owner, format!("{who} needs your permission to go on."));
            }
            let heard = *mem.heard.entry(info.id).or_insert_with(now_ms);
            if now_ms().saturating_sub(heard) > SILENT_MS {
                return Seen::Ended(failed("was silent for 60 minutes"));
            }
            Seen::Working
        }
        Lifecycle::OnlineIdle => {
            let Some(rt) = core.agent_rt(info.id) else { return Seen::Soon(SETTLE) };
            // About to begin a turn, or ending one: its state says which when it is time.
            if !rt.handle.at_rest() {
                return Seen::Soon(SETTLE);
            }
            if let Some(h) = &info.meta.hold {
                return held(h, &who, info.id);
            }
            if has_cards(core, &info) {
                return wait(WaitKind::Owner, format!("{who} waits for your answer."));
            }
            let left = mem.settling(info.id, rt.handle.turn());
            if run.delivered && !left.is_zero() {
                return Seen::Soon(left);
            }
            if let Some(s) = finished(core, &info, run.after) {
                return Seen::Ended(text::outcome(&s));
            }
            if quiet {
                return restarting();
            }
            mem.restart.remove(task);
            if !run.delivered {
                hand(core, live, owner, task, false);
                return Seen::Soon(SETTLE);
            }
            // mlcd cut its turn (or dropped its task from the mailbox), not a person, and nobody told it to continue.
            if back {
                mem.idle.remove(&info.id);
                go_on(core, live, owner, task, info.id);
                return Seen::Soon(SETTLE);
            }
            if was_stopped(core, &info) {
                return Seen::Ended(failed("was stopped by the owner before it finished"));
            }
            let last = said(core, &info);
            if run.nudges >= MAX_NUDGES {
                let words = last.map(|w| text::clip(&w, 600)).filter(|w| !w.is_empty()).unwrap_or_else(|| "(none)".into());
                return Seen::Ended(failed(format!("stopped twice without reporting; its last words: {words}")));
            }
            live.change(core, |r| {
                if let Some(x) = r.runs.get_mut(task) {
                    x.nudges += 1;
                }
            });
            mem.idle.remove(&info.id);
            if last.is_some() {
                tell(core, live, task, text::NUDGE);
            } else {
                hand(core, live, owner, task, true);
            }
            Seen::Soon(SETTLE)
        }
        Lifecycle::Error => {
            let error = match &state {
                AgentState::Failed { error } => text::clip(error, 600),
                _ => "it stopped with an error".into(),
            };
            if let Some(h) = &info.meta.hold {
                return held(h, &who, info.id);
            }
            if run.retries >= MAX_RETRIES {
                return Seen::Ended(failed(error));
            }
            if quiet {
                return restarting();
            }
            let tries = |by: i16| {
                live.change(core, |r| {
                    if let Some(x) = r.runs.get_mut(task) {
                        x.retries = x.retries.saturating_add_signed(by as i8);
                    }
                })
            };
            tries(1);
            mem.restart.remove(task);
            mem.idle.remove(&info.id);
            match online(core, info.id).await {
                Ok(()) => {
                    go_on(core, live, owner, task, info.id);
                    Seen::Working
                }
                Err(Off::Room(why)) => {
                    tries(-1);
                    wait(WaitKind::Room, format!("{who} waits for room to go on: {why}"))
                }
                Err(Off::Failed(why)) => Seen::Ended(failed(format!("{error} (it could not be brought back: {why})"))),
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
            {
                return Seen::Ended(text::outcome(summary));
            }
            if let Some(s) = finished(core, &info, run.after) {
                return Seen::Ended(text::outcome(&s));
            }
            // Turned off by hand is the end of its task, also while it waited for a limit. The online cap's doing is not.
            if !back && !core.activity.was_evicted(info.id) {
                return Seen::Ended(failed("was turned off before it finished"));
            }
            if let Some(h) = &info.meta.hold {
                return held(h, &who, info.id);
            }
            if has_cards(core, &info) {
                return wait(WaitKind::Owner, format!("{who} waits for your answer."));
            }
            if quiet {
                return restarting();
            }
            match online(core, info.id).await {
                Ok(()) => {
                    mem.restart.remove(task);
                    mem.idle.remove(&info.id);
                    go_on(core, live, owner, task, info.id);
                    Seen::Working
                }
                Err(Off::Room(why)) => wait(WaitKind::Room, format!("{who} waits for room to go on: {why}")),
                Err(Off::Failed(why)) => Seen::Ended(failed(format!("could not be brought back online: {why}"))),
            }
        }
    }
}

/// Turn off the workers whose task has ended, so they take no room. One that finished and got more to do keeps on
/// until that is done; a cancelled or failed one is stopped, and what it had written is saved on its branch. Answers
/// when to look again at one that is still on: [`BRIEF`] when it is between two turns.
pub(super) async fn release(core: &Arc<Core>, live: &Live) -> Option<Duration> {
    let due: Vec<(String, AgentId, bool)> = live.read(|r| {
        r.runs
            .iter()
            .filter(|(_, x)| !x.released)
            .filter_map(|(n, x)| r.task(n).filter(|t| t.state.is_finished()).map(|t| (n.clone(), x.agent, matches!(t.state, TaskState::Done { .. }))))
            .collect()
    });
    if due.is_empty() {
        return None;
    }
    // All of them hear it first: turning them off one by one waits for each to stop.
    let stopped: Vec<AgentId> = due.iter().filter(|d| !d.2).map(|d| d.1).collect();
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
    for (task, id, done) in due {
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
                        later(SAFETY);
                        continue;
                    }
                }
                if !done {
                    save_unfinished(core, live, &info).await;
                }
            }
        }
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(&task) {
                x.released = true;
            }
        });
    }
    again
}

/// A stopped worker commits nothing any more: what its working copy holds goes on its own branch, which is where the
/// report sends the reader. It is not merged.
async fn save_unfinished(core: &Arc<Core>, live: &Live, info: &AgentInfo) {
    // Nobody brings it back meanwhile.
    let _guard = core.lifecycle.lock().await;
    if core.agent_rt(info.id).is_some() || !info.workdir.is_dir() {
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
