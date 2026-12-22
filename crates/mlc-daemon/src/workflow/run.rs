//! The loop of one workflow (docs/specs/pragma.md §4.3): look at the record and at the agents, do the next thing, wait
//! for an event.
//!
//! * [`look`] decides from what is true now (the record, the agents' states, the repository), never from the event that
//!   woke it. Doing it once more changes nothing, so a missed event or a restart only costs time.
//! * It is woken by the event bus ([`Mem::concerns`]), by [`Live::wake`] (a finish, a cancel, `poke`) and by the nearest
//!   deadline. [`SAFETY`] is the longest it sleeps: it repairs a missed event, nothing depends on it.
//! * While mlcd shuts down agents stop without a reason of their own, so nothing is concluded then ([`closing`]).

use super::hands::{Off, failed, hand, online, release};
use super::land::{Merged, heads, late, leave_merge, merge};
use super::{Live, Record, Run, ask, hands, judge, pause, reviews, text};
use crate::core::Core;
use crate::spawn::{NoWorker, WorkerSpec, spawn_worker};
use mlc_agent::AgentCtx;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::MentionRole;
use mlc_protocol::*;
use std::collections::{HashMap, HashSet};
use std::mem::Discriminant;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::{
    Receiver,
    error::{RecvError, TryRecvError},
};

/// What a part answers after its look (docs/specs/pragma-engine.md §13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Nothing to do: an event says when there is.
    Idle,
    /// Something changed: look again now.
    Changed,
    /// Look again after this at the latest.
    Soon(Duration),
}

impl Step {
    /// Take the answer of one part into the look: true when the look has to begin again.
    fn again(self, soon: &mut Duration) -> bool {
        if let Step::Soon(d) = self {
            *soon = (*soon).min(d);
        }
        self == Step::Changed
    }
}

/// An agent is idle for good after this (its finish message is posted just after its turn ends).
pub(super) const SETTLE: Duration = Duration::from_secs(3);
/// The longest sleep between two looks.
pub(super) const SAFETY: Duration = Duration::from_secs(30);
/// Events come in bursts: one look for all of them.
pub(super) const BURST: Duration = Duration::from_millis(30);
/// A turn is about to begin or to end (nothing is sent for either): look again after this.
pub(super) const BRIEF: Duration = Duration::from_millis(100);
/// The longest the barrier waits for a finished worker that is neither at rest nor busy.
const BETWEEN: Duration = Duration::from_secs(10);
/// How long the stop of a turn that waits for a permission may take before the permission is denied.
pub(super) const CANCELLED: Duration = Duration::from_millis(500);
/// The longest wait for room.
const WAIT_MS: Millis = 24 * 60 * 60_000;

/// What the loop does after a look.
enum Next {
    After(Duration),
    End,
}

/// What nothing moves for.
#[derive(Clone, Debug)]
pub(super) struct Wait {
    pub kind: WaitKind,
    pub text: String,
    /// Whom it is about. Of the tasks that run, one whose agent is named here does not move.
    pub agent: Option<AgentId>,
    pub merge: Option<String>,
    /// The whole account waits: another agent on it would only wait too.
    pub account: bool,
}


/// What this process knows of the agents besides the record.
#[derive(Default)]
pub(super) struct Mem {
    /// When this process took the workflow up.
    pub since: Millis,
    /// Why nothing moves, for `WorkflowStatus::waiting`: filled by the parts, cleared at the start of a look.
    pub waits: Vec<Wait>,
    /// Tasks that ran when mlcd stopped and were not looked at since.
    pub restart: HashSet<String>,
    /// Since when an agent is idle, and after which of its turns.
    pub idle: HashMap<AgentId, (u64, Instant)>,
    /// When a worker last did something.
    pub heard: HashMap<AgentId, Millis>,
    pub rooms: HashMap<Room, AgentId>,
    /// The last state seen of each agent (`AgentUpserted` also comes for token counts).
    pub seen: HashMap<AgentId, (Discriminant<AgentState>, bool, bool)>,
    /// It waits for room: any agent that stops may make some.
    pub full: bool,
    /// Since when the barrier waits for a worker between two turns.
    pub between: Option<Instant>,
}

impl Mem {
    /// Does this event change what [`look`] would do?
    fn concerns(&mut self, live: &Live, ev: &Event) -> bool {
        let mine = |id: AgentId| live.read(|r| r.owner == id || r.runs.values().any(|x| x.agent == id));
        match ev {
            Event::MessageDelta { room, .. } | Event::MessageFinished { room, .. } => {
                self.hear(*room);
                false
            }
            Event::MessageCreated(m) => {
                self.hear(m.room);
                false
            }
            Event::AgentUpserted(i) => {
                self.hear(i.room);
                let now = (std::mem::discriminant(&i.state), i.meta.hold.is_some(), i.meta.fired.is_some());
                self.seen.insert(i.id, now) != Some(now) && (self.full || mine(i.id))
            }
            Event::AgentRemoved { id, .. } => {
                self.seen.remove(id);
                self.full || mine(*id)
            }
            Event::PermissionRequested(p) => mine(p.agent),
            Event::DecisionChanged(d) => mine(d.agent),
            Event::MergePending { category, .. } | Event::MergeResolved { category, .. } | Event::MergeFinished { category, .. } => live.read(|r| r.merge.is_some() && r.status.category == *category),
            _ => false,
        }
    }

    fn hear(&mut self, room: Room) {
        if let Some(a) = self.rooms.get(&room) {
            self.heard.insert(*a, now_ms());
        }
    }

    /// How long until `agent`, idle since its turn number `turn`, counts as settled (zero: now).
    pub fn settling(&mut self, agent: AgentId, turn: u64) -> Duration {
        let (t, at) = self.idle.entry(agent).or_insert_with(|| (turn, Instant::now()));
        if *t != turn {
            (*t, *at) = (turn, Instant::now());
        }
        SETTLE.saturating_sub(at.elapsed())
    }
}

/// mlcd is stopping: the agents' states say nothing about their work any more.
pub(super) fn closing(core: &Core) -> bool { core.is_shutting_down() || *core.shutdown_tx.borrow() }

pub(super) async fn drive(core: &Arc<Core>, live: &Live, mut events: Receiver<Event>, restarted: bool) {
    let mut shutdown = core.shutdown_tx.subscribe();
    let restart = if restarted { live.read(|r| r.now().iter().filter(|t| t.state == TaskState::Running).map(|t| t.name.clone()).collect()) } else { HashSet::new() };
    let mut mem = Mem { since: now_ms(), restart, ..Mem::default() };
    loop {
        if closing(core) {
            return;
        }
        let after = match look(core, live, &mut mem).await {
            Next::End => return,
            Next::After(d) => d.min(SAFETY),
        };
        let deadline = tokio::time::Instant::now() + after;
        loop {
            tokio::select! {
                e = events.recv() => match e {
                    Ok(ev) => if mem.concerns(live, &ev) { break },
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => return,
                },
                _ = live.wake.notified() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                _ = shutdown.wait_for(|v| *v) => return,
            }
        }
        tokio::time::sleep(BURST).await;
        loop {
            match events.try_recv() {
                Ok(ev) => {
                    mem.concerns(live, &ev);
                }
                Err(TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
    }
}

// ───────────────────────────────── one look ─────────────────────────────────

async fn look(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Next {
    loop {
        if closing(core) {
            return Next::After(SAFETY);
        }
        let r = live.read(Record::clone);
        if r.status.state.is_finished() {
            return report(core, live, mem).await;
        }
        let gone = match core.agent_info(r.owner) {
            Ok(o) if o.meta.fired.is_none() => Ok(o),
            Ok(_) => Err("because the agent that ran it was let go"),
            Err(e) if e.code == ErrorCode::NotFound => Err("because the agent that ran it was removed"),
            Err(e) => {
                tracing::warn!("workflow {}: its agent could not be read: {}", live.id, e.message);
                return Next::After(SAFETY);
            }
        };
        let owner = match gone {
            Ok(o) => o,
            Err(why) => {
                live.change(core, |r| {
                    r.cancelling = true;
                    r.cancelled_why.get_or_insert_with(|| why.to_string());
                });
                stop(core, live).await;
                continue;
            }
        };
        if closing(core) {
            return Next::After(SAFETY);
        }
        if r.cancelling {
            stop(core, live).await;
            continue;
        }
        if r.status.phases.get(r.status.current_phase).is_some_and(|p| p.state == PhaseState::Waiting) {
            live.change(core, |r| {
                let i = r.status.current_phase;
                r.status.phases[i].state = PhaseState::Running;
            });
            continue;
        }

        mem.waits.clear();
        let mut soon = SAFETY;
        if let Some(d) = pause::hold(core, live).await {
            return Next::After(d);
        }

        // What runs: the agents, what they reported, its reviews.
        let step = hands::watch(core, live, mem, &owner).await;
        // What was seen while the agents were being stopped is not about their work.
        if closing(core) {
            return Next::After(SAFETY);
        }
        if step.again(&mut soon) {
            release(core, live).await;
            continue;
        }
        let left = release(core, live).await;
        soon = soon.min(left.unwrap_or(SAFETY));
        if judge::step(core, live, mem, &owner).await.again(&mut soon) || reviews::step(core, live).again(&mut soon) {
            continue;
        }
        let r = live.read(Record::clone);

        // A failed task ends the phase for the others (`stop_all`).
        let open = r.now().iter().any(|t| !t.state.is_finished());
        if open && r.spec.on_failure == OnFailure::StopAll && r.now().iter().any(|t| matches!(t.state, TaskState::Failed { .. })) {
            live.change(core, cancel_open);
            release(core, live).await;
            continue;
        }

        let (step, _hold) = ask::step(core, live, mem, &owner).await;
        if step.again(&mut soon) || pause::check(core, live).again(&mut soon) {
            continue;
        }

        // The next worker. None while one waits for the limit of the account: another would only wait there too.
        let running = r.now().iter().filter(|t| t.state == TaskState::Running).count();
        let at_once = r.spec.max_parallel.map_or(crate::pragma::max_parallel(core), |n| n.min(crate::pragma::max_parallel(core))).max(1);
        if r.status.max_parallel != Some(at_once) {
            live.change(core, |r| r.status.max_parallel = Some(at_once));
        }
        let queued = r.now().iter().any(|t| t.state == TaskState::Waiting);
        let mut full = None;
        if queued && running < usize::from(at_once) && !mem.waits.iter().any(|w| w.account) {
            match start_next(core, live, mem, &owner, running == 0).await {
                None => continue,
                Some(why) => full = Some(why),
            }
        }
        // With nobody at work the wait itself says it.
        room_note(core, live, full.as_ref().filter(|_| running > 0).map(|why| format!("{running} of {at_once} agents run at once: {}.", why.trim_end_matches('.'))));

        if !open {
            // One that finished and is about to begin on something else, or has not quite ended its turn: a moment later
            // it is plain which.
            if left == Some(BRIEF) && mem.between.get_or_insert_with(Instant::now).elapsed() < BETWEEN {
                return Next::After(BRIEF);
            }
            mem.between = None;
            match merge(core, live, mem, &owner).await {
                Merged::All => {
                    let late = late(core, &live.read(Record::clone)).await;
                    live.change(core, |r| advance(r, late));
                    continue;
                }
                Merged::Again => continue,
                Merged::Waits(w, after) => {
                    set_waiting(core, live, Some(w));
                    return Next::After(after);
                }
            }
        }

        mem.full = full.is_some() || mem.waits.iter().any(|w| w.kind == WaitKind::Room);
        let waits = std::mem::take(&mut mem.waits);
        let stands = |t: &TaskStatus| t.agent.is_some_and(|a| waits.iter().any(|w| w.agent == Some(a)));
        if r.now().iter().any(|t| t.state == TaskState::Running && !stands(t)) {
            set_waiting(core, live, None);
            return Next::After(soon);
        }
        // Who has to act first: the owner, then a clock, then room.
        for kind in [WaitKind::Owner, WaitKind::Limit] {
            if let Some(w) = waits.iter().find(|w| w.kind == kind) {
                set_waiting(core, live, Some(w.clone()));
                return Next::After(soon);
            }
        }
        let wait = match (waits.last().cloned(), &full) {
            (Some(w), _) => Some(w),
            (None, Some(why)) => Some(Wait { kind: WaitKind::Room, text: format!("No room for another agent now: {}.", why.trim_end_matches('.')), agent: None, merge: None, account: false }),
            (None, None) => None,
        };
        set_waiting(core, live, wait);
        let since = live.read(|r| r.status.waiting.as_ref().map(|w| w.since_ms));
        if let (Some(why), Some(since), 0) = (&full, since, running)
            && now_ms().saturating_sub(since) > WAIT_MS
        {
            let error = format!("there was no room for its agent for 24 hours: {why}");
            live.change(core, |r| {
                let names: Vec<String> = r.now().iter().filter(|t| t.state == TaskState::Waiting).map(|t| t.name.clone()).collect();
                for n in names {
                    r.end_task(&n, failed(error.clone()));
                }
            });
            continue;
        }
        return Next::After(soon);
    }
}


fn set_waiting(core: &Core, live: &Live, wait: Option<Wait>) {
    live.change(core, |r| {
        let old = r.status.waiting.take();
        r.status.waiting = wait.map(|w| WorkflowWait {
            since_ms: old.filter(|o| o.kind == w.kind && o.agent == w.agent && o.merge == w.merge).map_or_else(now_ms, |o| o.since_ms),
            kind: w.kind,
            text: w.text,
            merge: w.merge,
            agent: w.agent,
        });
    });
}

/// Why fewer workers run than may, while tasks wait for a place (`None`: no such reason).
fn room_note(core: &Core, live: &Live, note: Option<String>) {
    if live.read(|r| r.room_note != note) {
        live.change(core, |r| {
            drop_room_note(r);
            r.status.notes.extend(note.clone());
            r.room_note = note;
        });
    }
}

fn drop_room_note(r: &mut Record) {
    if let Some(old) = r.room_note.take() {
        r.status.notes.retain(|n| *n != old);
    }
}

/// The open tasks of the current phase are cancelled.
fn cancel_open(r: &mut Record) {
    let names: Vec<String> = r.now().iter().filter(|t| !t.state.is_finished()).map(|t| t.name.clone()).collect();
    for n in names {
        r.end_task(&n, TaskState::Cancelled);
    }
}

fn skip_later(r: &mut Record) {
    let next = r.status.current_phase + 1;
    for t in r.status.phases.iter_mut().skip(next).flat_map(|p| &mut p.tasks) {
        if !t.state.is_finished() {
            t.state = TaskState::Skipped;
        }
    }
}

/// The workflow has ended: the report is written, and its message chosen, in the same write. `late`: see [`late`].
fn finish(r: &mut Record, state: WorkflowState, late: Vec<String>) {
    r.status.state = state;
    r.status.finished_ms = Some(now_ms());
    r.status.waiting = None;
    leave_merge(r);
    drop_room_note(r);
    r.late = late;
    r.report_message = Some(MessageId::new());
    r.status.report = Some(text::report(r));
    tracing::info!("workflow {} ended: {state:?}", r.status.id);
}


/// Every task of the phase has ended and is merged: the next phase, or the end.
fn advance(r: &mut Record, late: Vec<String>) {
    if r.cancelling || r.status.state.is_finished() {
        return;
    }
    let done = |p: &PhaseStatus| p.tasks.iter().any(|t| matches!(t.state, TaskState::Done { .. }));
    let i = r.status.current_phase;
    let stop_all = r.spec.on_failure == OnFailure::StopAll;
    let p = &mut r.status.phases[i];
    let broke = p.tasks.iter().any(|t| matches!(t.state, TaskState::Failed { .. }));
    p.state = if !broke || (!stop_all && done(p)) { PhaseState::Done } else { PhaseState::Failed };
    // With `continue` too when nothing of the phase was done: the workflow can only fail now, and the later phases
    // would be paid for to build on nothing.
    if broke && (stop_all || !done(&r.status.phases[i])) {
        skip_later(r);
        return finish(r, WorkflowState::Failed, late);
    }
    if i + 1 < r.status.phases.len() {
        r.status.current_phase = i + 1;
        r.status.waiting = None;
        return;
    }
    let state = if r.status.phases.iter().all(done) { WorkflowState::Done } else { WorkflowState::Failed };
    finish(r, state, late);
}

/// It is being cancelled: nothing starts, nothing more is merged, the workers stop; what they committed stays.
async fn stop(core: &Arc<Core>, live: &Live) {
    live.change(core, |r| {
        cancel_open(r);
        skip_later(r);
        let i = r.status.current_phase;
        r.status.phases[i].state = PhaseState::Failed;
        r.status.waiting = None;
    });
    release(core, live).await;
    let late = late(core, &live.read(Record::clone)).await;
    if !closing(core) {
        live.change(core, |r| finish(r, WorkflowState::Cancelled, late));
    }
}


// ───────────────────────────────── the workers ─────────────────────────────────

/// Start the first task that waits. `None`: something happened, look again; else why there is no room.
/// `only`: no worker of this workflow runs.
async fn start_next(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, only: bool) -> Option<String> {
    let (name, spec) = live.read(|r| {
        let t = r.now().iter().find(|t| t.state == TaskState::Waiting).filter(|_| !r.cancelling)?;
        let spec = WorkerSpec {
            workflow: r.status.id.clone(),
            task: t.name.clone(),
            provider: r.provider.clone(),
            model: r.model.clone(),
            effort: t.effort.clone(),
            guardrails: r.task_spec(&t.name).and_then(|s| s.guardrails),
            may_evict_owner: only,
            from: None,
        };
        Some((t.name.clone(), spec))
    })?;
    // A worker that was made just before a restart, and not recorded any more, is that task's worker.
    let role = WorkflowRole { id: live.id.clone(), task: name.clone() };
    let made = core.list_agents(Some(owner.category)).unwrap_or_default().into_iter().find(|a| a.meta.workflow.as_ref() == Some(&role) && a.meta.fired.is_none());
    let info = match made {
        // Off, if more were online than may be: that says nothing about its task (as for one that ran already).
        Some(i) => {
            mem.restart.insert(name.clone());
            i
        }
        None => match spawn_worker(core, owner.id, spec).await {
            Ok(i) => i,
            Err(NoWorker::Room(why)) => return Some(why),
            Err(NoWorker::Failed(why)) => {
                if !closing(core) {
                    tracing::warn!("workflow {}: no worker for task {name}: {why}", live.id);
                    live.change(core, |r| r.end_task(&name, failed(format!("its agent could not be started: {why}"))));
                }
                return None;
            }
        },
    };
    live.change(core, |r| {
        r.runs.insert(name.clone(), Run::new(&info));
        if let Some(t) = r.task_mut(&name) {
            t.state = TaskState::Running;
            t.agent = Some(info.id);
            t.started_ms = Some(now_ms());
        }
    });
    // mlcd stops: the worker is written down, and the next one hands it its task.
    if !closing(core) && !live.read(|r| r.cancelling) {
        hand(core, live, owner, &name, false);
    }
    None
}

// ───────────────────────────────── the report ─────────────────────────────────

/// The workflow has ended: its report is read, and its last workers are turned off. A finished one that was asked for
/// more goes on until that is done, and is waited for here (another workflow can start meanwhile).
async fn report(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Next {
    let workers = release(core, live).await;
    let read = if live.read(|r| r.reported) { None } else { hand_over(core, live, mem).await };
    match (read, workers) {
        (None, None) => Next::End,
        (a, b) => Next::After(a.unwrap_or(SAFETY).min(b.unwrap_or(SAFETY))),
    }
}

/// One message in the orchestrator's room wakes it, brings it online when it is off, and waits while no turn may start.
/// Its id was stored with the end, so a restart hands over the same message. It counts as read when a turn that began
/// on it has ended (or it is in a conversation that was built from the room), not when it is in the mailbox: that is
/// only in memory, and is dropped when the orchestrator is turned off or mlcd stops. `None`: read (or nobody is left to read it), else when to look again.
async fn hand_over(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Option<Duration> {
    let (owner, room, category, id, mut words) = live.read(|r| (r.owner, r.room, r.status.category, r.report_message, r.status.report.clone().unwrap_or_default()));
    let done = || {
        live.change(core, |r| r.reported = true);
        None
    };
    let Some(id) = id else { return done() };
    let posted = matches!(core.store.get_message(id), Ok(Some(_)));
    let message = |room: Room, words: &str| {
        let mut m = crate::agents::text_message(category, room, Author::System, words);
        m.id = id;
        m
    };
    let owner = match core.agent_info(owner) {
        Ok(o) => o,
        Err(e) if e.code == ErrorCode::NotFound => {
            // Its room stays when an agent is removed, and is where the owner looks.
            if let Some(room) = room.filter(|r| !posted && core.room_category(*r).is_ok()) {
                core.publish(Event::MessageCreated(message(room, &words)));
            }
            return done();
        }
        Err(_) => return Some(SAFETY),
    };
    if !posted {
        if let Some(line) = behind(core, &owner).await {
            words = format!("{words}\n{line}");
            live.change(core, |r| r.status.report = Some(words.clone()));
        }
        core.publish(Event::MessageCreated(message(owner.room, &words)));
        // Woken for another reason before this reaches it (somebody asks what came of the workflow), it knows it.
        crate::resume::owe(core, owner.id, id);
    }
    if owner.meta.fired.is_some() {
        return done();
    }
    let rt = core.agent_rt(owner.id);
    let reading = rt.as_ref().is_some_and(|rt| rt.handle.current_input() == Some(id));
    let rests = rt.as_ref().is_none_or(|rt| rt.handle.at_rest());
    let busy = core.effective_state(&owner).lifecycle() == Lifecycle::Busy;
    let taken = crate::resume::taken_at(core, owner.id, id);
    // Asked after the look at its turn: a turn that this stop of mlcd cut did not end by itself.
    if closing(core) {
        return Some(SAFETY);
    }
    if let Some(at) = taken {
        if reading {
            return Some(if busy { SAFETY } else { BRIEF });
        }
        // Read, or stopped by the owner while it read: it is in its conversation, and nobody is asked twice.
        if at >= mem.since {
            return done();
        }
        // A restart was in the way. Its turn was cut (it is told to continue, with the report in its conversation), or
        // had ended and that was not written down any more.
        if !rests || busy || owner.meta.hold.is_some() {
            return Some(if busy || rests { SAFETY } else { BRIEF });
        }
        let answered = core.history(owner.room, None, 100).is_ok_and(|h| h.iter().any(|m| m.author == Author::Agent(owner.id) && m.created_ms >= at && m.status == MessageStatus::Complete));
        if answered {
            return done();
        }
    }
    // It waits in the mailbox behind another turn, or for the end of a hold.
    if core.dispatched.has(id, owner.id) {
        return Some(if busy || rests { SAFETY } else { BRIEF });
    }
    // Nothing may start a turn now, or its hold keeps no more messages (each try would be answered in its room).
    let full = owner.meta.hold.as_ref().is_some_and(|h| h.queued.len() >= mlc_protocol::usage::MAX_QUEUED);
    if full || crate::quiesce::is_quiesced(core) {
        return Some(SAFETY);
    }
    if !core.effective_state(&owner).lifecycle().is_online() {
        match online(core, owner.id).await {
            Ok(()) => {}
            Err(Off::Room(why)) => {
                tracing::info!("workflow {}: the report waits for room to bring {} back: {why}", live.id, owner.spec.name);
                mem.full = true;
                return Some(SAFETY);
            }
            Err(Off::Failed(why)) => {
                // Its room shows the error and the report; bringing it back by hand is the owner's.
                tracing::warn!("workflow {}: {} could not be brought back for the report: {why}", live.id, owner.spec.name);
                return done();
            }
        }
    }
    if let Ok(owner) = core.agent_info(owner.id) {
        core.deliver(&owner, &message(owner.room, &words), &words, MentionRole::Routed, Vec::new(), Vec::new());
    }
    Some(BRIEF)
}

/// What the orchestrator has to know before it looks for the merged files on its disk: a merge moves its branch, and
/// its working copy follows only when it has no edits of its own.
async fn behind(core: &Arc<Core>, owner: &AgentInfo) -> Option<String> {
    let ws = core.workspace_for(&AgentCtx::from_info(owner)).await.ok()?;
    let head = heads(core, owner.category, vec![owner.branch.clone()]).await.remove(&owner.branch)?;
    if ws.head().await.ok()? == head {
        return None;
    }
    if core.agent_rt(owner.id).is_some_and(|rt| rt.handle.has_pending_input()) {
        return Some("Your working copy does not have all of the merged files yet: they arrive with your next commit.".into());
    }
    // Asked for its status, a clean working copy follows its branch.
    match ws.status().await.ok()?.len() {
        0 => None,
        n => Some(format!("Your working copy has {n} uncommitted file(s), so the merged files are not in it yet: commit first, then check.")),
    }
}

