//! The loop of one workflow (docs/specs/pragma.md §4.3): look at the record and at the agents, do the next thing, wait
//! for an event.
//!
//! * [`look`] decides from what is true now (the record, the agents' states, the repository), never from the event that
//!   woke it. Doing it once more changes nothing, so a missed event or a restart only costs time.
//! * It is woken by the event bus ([`Mem::concerns`]), by [`Live::wake`] (a finish, a cancel, `poke`) and by the nearest
//!   deadline. [`SAFETY`] is the longest it sleeps: it repairs a missed event, nothing depends on it.
//! * While mlcd shuts down agents stop without a reason of their own, so nothing is concluded then ([`closing`]).

use super::integrate::{Integrated, MergeState, integrate, merge_state};
use super::{Live, Merging, Record, Run, text};
use crate::core::{Core, blocking, vcs_err};
use crate::routing::at_name;
use crate::spawn::{NoWorker, WorkerSpec, last_finish, spawn_worker};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::{MentionRole, MentionedAgent};
use mlc_protocol::*;
use std::collections::{HashMap, HashSet};
use std::mem::Discriminant;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::{
    Receiver,
    error::{RecvError, TryRecvError},
};

/// An agent is idle for good after this (its finish message is posted just after its turn ends).
const SETTLE: Duration = Duration::from_secs(3);
/// The longest sleep between two looks.
const SAFETY: Duration = Duration::from_secs(30);
/// Events come in bursts: one look for all of them.
const BURST: Duration = Duration::from_millis(30);
/// Times a worker (or the orchestrator, for a merge) is told to go on.
const MAX_NUDGES: u8 = 2;
/// Times a worker is brought back after an error.
const MAX_RETRIES: u8 = 1;
/// A busy worker that says and does nothing for this long has failed.
const SILENT_MS: Millis = 60 * 60_000;
/// The longest wait for a person or for room.
const WAIT_MS: Millis = 24 * 60 * 60_000;

/// What the loop does after a look.
enum Next {
    After(Duration),
    End,
}

/// What nothing moves for.
struct Wait {
    kind: WaitKind,
    text: String,
    agent: Option<AgentId>,
    merge: Option<String>,
}

/// A running task's worker, as it is now.
enum Seen {
    Working,
    /// Not decided yet: look again after this.
    Soon(Duration),
    Waits(Wait),
    Ended(TaskState),
}

enum Merged {
    /// Every finished worker of the phase is in the orchestrator's branch.
    All,
    /// Something changed: look again.
    Again,
    Waits(Wait, Duration),
}

/// Why an agent is not online.
enum Off {
    Room(String),
    Failed(String),
}

/// What this process knows of the agents besides the record.
#[derive(Default)]
struct Mem {
    restarted: bool,
    /// Tasks that ran when mlcd stopped and were not looked at since.
    restart: HashSet<String>,
    /// Since when an agent is idle, and after which of its turns.
    idle: HashMap<AgentId, (u64, Instant)>,
    /// When a worker last did something.
    heard: HashMap<AgentId, Millis>,
    rooms: HashMap<Room, AgentId>,
    /// The last state seen of each agent (`AgentUpserted` also comes for token counts).
    seen: HashMap<AgentId, (Discriminant<AgentState>, bool, bool)>,
    /// It waits for room: any agent that stops may make some.
    full: bool,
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
    fn settling(&mut self, agent: AgentId, turn: u64) -> Duration {
        let (t, at) = self.idle.entry(agent).or_insert_with(|| (turn, Instant::now()));
        if *t != turn {
            (*t, *at) = (turn, Instant::now());
        }
        SETTLE.saturating_sub(at.elapsed())
    }
}

/// mlcd is stopping: the agents' states say nothing about their work any more.
fn closing(core: &Core) -> bool { core.is_shutting_down() || *core.shutdown_tx.borrow() }

pub(super) async fn drive(core: &Arc<Core>, live: &Live, mut events: Receiver<Event>, restarted: bool) {
    let mut shutdown = core.shutdown_tx.subscribe();
    let restart = if restarted { live.read(|r| r.now().iter().filter(|t| t.state == TaskState::Running).map(|t| t.name.clone()).collect()) } else { HashSet::new() };
    let mut mem = Mem { restarted, restart, ..Mem::default() };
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

        // The workers.
        let (mut working, mut soon, mut ended) = (0usize, SAFETY, false);
        let mut waits: Vec<Wait> = Vec::new();
        for t in r.now().iter().filter(|t| t.state == TaskState::Running) {
            let seen = match r.runs.get(&t.name) {
                Some(run) => worker(core, live, mem, &owner, &t.name, run).await,
                None => Seen::Ended(failed("its worker is not known")),
            };
            // What was seen while the agents were being stopped is not about their work.
            if closing(core) {
                return Next::After(SAFETY);
            }
            let seen = waited(core, live, &t.name, seen);
            match seen {
                Seen::Working => working += 1,
                Seen::Soon(d) => {
                    working += 1;
                    soon = soon.min(d);
                }
                Seen::Waits(w) => waits.push(w),
                Seen::Ended(state) => {
                    tracing::info!("workflow {}: task {} ended: {}", live.id, t.name, if matches!(state, TaskState::Done { .. }) { "done" } else { "failed" });
                    live.change(core, |r| r.end_task(&t.name, state));
                    ended = true;
                }
            }
        }
        release(core, live).await;
        if ended {
            continue;
        }

        // A failed task ends the phase for the others (`stop_all`).
        let open = r.now().iter().any(|t| !t.state.is_finished());
        if open && r.spec.on_failure == OnFailure::StopAll && r.now().iter().any(|t| matches!(t.state, TaskState::Failed { .. })) {
            live.change(core, cancel_open);
            release(core, live).await;
            continue;
        }

        // The next worker. None while one waits at a provider's limit: another would only wait there too.
        let running = r.now().iter().filter(|t| t.state == TaskState::Running).count();
        let at_once = r.spec.max_parallel.map_or(crate::pragma::max_parallel(core), |n| n.min(crate::pragma::max_parallel(core))).max(1);
        let queued = r.now().iter().any(|t| t.state == TaskState::Waiting);
        let mut full = None;
        if queued && running < usize::from(at_once) && !waits.iter().any(|w| w.kind == WaitKind::Limit) {
            match start_next(core, live, &owner, running == 0).await {
                None => continue,
                Some(why) => full = Some(why),
            }
        }

        if !open {
            match merge(core, live, mem, &owner).await {
                Merged::All => {
                    live.change(core, advance);
                    continue;
                }
                Merged::Again => continue,
                Merged::Waits(w, after) => {
                    set_waiting(core, live, Some(w));
                    return Next::After(after);
                }
            }
        }

        mem.full = full.is_some() || waits.iter().any(|w| w.kind == WaitKind::Room);
        if working > 0 {
            set_waiting(core, live, None);
            return Next::After(soon);
        }
        // Who has to act first: the owner, then a clock, then room.
        for kind in [WaitKind::Owner, WaitKind::Limit] {
            if let Some(i) = waits.iter().position(|w| w.kind == kind) {
                set_waiting(core, live, Some(waits.swap_remove(i)));
                return Next::After(soon);
            }
        }
        let wait = match (waits.pop(), &full) {
            (Some(w), _) => Some(w),
            (None, Some(why)) => Some(Wait { kind: WaitKind::Room, text: format!("No room for another agent now: {}.", why.trim_end_matches('.')), agent: None, merge: None }),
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

fn failed(error: impl Into<String>) -> TaskState { TaskState::Failed { error: error.into() } }

/// Remember since when a worker waits for a person or for room; after 24 hours its task has failed.
fn waited(core: &Core, live: &Live, task: &str, seen: Seen) -> Seen {
    let what = match &seen {
        Seen::Waits(w) if w.kind == WaitKind::Owner => Some("waited 24 hours for the owner"),
        Seen::Waits(w) if w.kind == WaitKind::Room => Some("waited 24 hours for room to go on"),
        _ => None,
    };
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

/// The workflow has ended: the report is written, and its message chosen, in the same write.
fn finish(r: &mut Record, state: WorkflowState) {
    r.status.state = state;
    r.status.finished_ms = Some(now_ms());
    r.status.waiting = None;
    r.merge = None;
    r.report_message = Some(MessageId::new());
    r.status.report = Some(text::report(r));
    tracing::info!("workflow {} ended: {state:?}", r.status.id);
}

/// Every task of the phase has ended and is merged: the next phase, or the end.
fn advance(r: &mut Record) {
    if r.cancelling || r.status.state.is_finished() {
        return;
    }
    let done = |p: &PhaseStatus| p.tasks.iter().any(|t| matches!(t.state, TaskState::Done { .. }));
    let i = r.status.current_phase;
    let stop_all = r.spec.on_failure == OnFailure::StopAll;
    let p = &mut r.status.phases[i];
    let broke = p.tasks.iter().any(|t| matches!(t.state, TaskState::Failed { .. }));
    p.state = if !broke || (!stop_all && done(p)) { PhaseState::Done } else { PhaseState::Failed };
    if broke && stop_all {
        skip_later(r);
        return finish(r, WorkflowState::Failed);
    }
    if i + 1 < r.status.phases.len() {
        r.status.current_phase = i + 1;
        r.status.waiting = None;
        return;
    }
    let state = if r.status.phases.iter().all(done) { WorkflowState::Done } else { WorkflowState::Failed };
    finish(r, state);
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
    if !closing(core) {
        live.change(core, |r| finish(r, WorkflowState::Cancelled));
    }
}

// ───────────────────────────────── the workers ─────────────────────────────────

/// Start the first task that waits. `None`: something happened, look again; else why there is no room.
/// `only`: no worker of this workflow runs.
async fn start_next(core: &Arc<Core>, live: &Live, owner: &AgentInfo, only: bool) -> Option<String> {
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
        };
        Some((t.name.clone(), spec))
    })?;
    // A worker that was made just before a restart, and not recorded any more, is that task's worker.
    let role = WorkflowRole { id: live.id.clone(), task: name.clone() };
    let made = core.list_agents(Some(owner.category)).unwrap_or_default().into_iter().find(|a| a.meta.workflow.as_ref() == Some(&role) && a.meta.fired.is_none());
    let info = match made {
        Some(i) => i,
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
        let run = Run {
            agent: info.id,
            name: info.spec.name.clone(),
            branch: info.branch.clone(),
            message: MessageId::new(),
            delivered: false,
            nudges: 0,
            retries: 0,
            merged: false,
            released: false,
            waits_since: None,
        };
        r.runs.insert(name.clone(), run);
        if let Some(t) = r.task_mut(&name) {
            t.state = TaskState::Running;
            t.agent = Some(info.id);
            t.started_ms = Some(now_ms());
        }
    });
    if !live.read(|r| r.cancelling) {
        hand(core, live, owner, &name, false);
    }
    None
}

/// Hand a worker its task: the message is posted once (its id is recorded) and delivered. `again`: it did not take a
/// turn on it. False when it could not be handed over now.
fn hand(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, again: bool) -> bool {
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
fn tell(core: &Core, info: &AgentInfo, words: &str) -> bool {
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
        tell(core, &info, text::GO_ON);
    } else {
        hand(core, live, owner, task, true);
    }
}

async fn online(core: &Arc<Core>, agent: AgentId) -> Result<(), Off> {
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

/// The last thing in its room is its own message, stopped by a person.
fn was_stopped(core: &Core, info: &AgentInfo) -> bool {
    core.history(info.room, None, 1).is_ok_and(|m| m.last().is_some_and(|m| m.author == Author::Agent(info.id) && m.status == MessageStatus::Cancelled))
}

/// It is offline because the online limit turned it off, not a person (`Core::make_room` says so in its room).
fn was_evicted(core: &Core, info: &AgentInfo) -> bool {
    core.history(info.room, None, 20)
        .is_ok_and(|m| m.iter().rev().find(|m| m.author == Author::System).is_some_and(|m| m.text().contains("was turned off to stay within the limit of")))
}

/// A question, plan or permission of this agent waits for the owner.
fn has_cards(core: &Core, info: &AgentInfo) -> bool {
    crate::plans::list(core, None, Some(info.id), true).is_ok_and(|l| !l.is_empty())
        || core.store.list_pending_permissions(Some(info.category)).is_ok_and(|l| l.iter().any(|p| p.agent == info.id))
}

fn held(h: &UsageHold, who: &str) -> (WaitKind, String) {
    if h.auto_resumes() {
        return (WaitKind::Limit, format!("{who} waits for the limit of {} to reset, and goes on by itself.", h.provider));
    }
    let why = h.note.as_deref().map(|n| n.trim_end_matches('.').to_string()).unwrap_or_else(|| "its limit is reached".into());
    (WaitKind::Owner, format!("{who} waits for you to resume it: {why}."))
}

/// Look at the worker of a running task, and help it on when it stopped.
async fn worker(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, task: &str, run: &Run) -> Seen {
    let who = at_name(&run.name);
    let wait = |kind: WaitKind, text: String| Seen::Waits(Wait { kind, text, agent: Some(run.agent), merge: None });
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
    if back && let Some(s) = last_finish(core, &info) {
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
            if rt.handle.has_pending_input() {
                return Seen::Working;
            }
            if let Some(h) = &info.meta.hold {
                let (kind, text) = held(h, &who);
                return wait(kind, text);
            }
            if has_cards(core, &info) {
                return wait(WaitKind::Owner, format!("{who} waits for your answer."));
            }
            let left = mem.settling(info.id, rt.handle.turn());
            if run.delivered && !left.is_zero() {
                return Seen::Soon(left);
            }
            if let Some(s) = last_finish(core, &info) {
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
                tell(core, &info, text::NUDGE);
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
                let (kind, text) = held(h, &who);
                return wait(kind, text);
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
            if let Some(s) = last_finish(core, &info) {
                return Seen::Ended(text::outcome(&s));
            }
            if let Some(h) = &info.meta.hold {
                let (kind, text) = held(h, &who);
                return wait(kind, text);
            }
            if !back && !was_evicted(core, &info) {
                return Seen::Ended(failed("was turned off before it finished"));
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
/// until that is done; a cancelled or failed one is stopped.
async fn release(core: &Arc<Core>, live: &Live) {
    let due: Vec<(String, AgentId, bool)> = live.read(|r| {
        r.runs
            .iter()
            .filter(|(_, x)| !x.released)
            .filter_map(|(n, x)| r.task(n).filter(|t| t.state.is_finished()).map(|t| (n.clone(), x.agent, matches!(t.state, TaskState::Done { .. }))))
            .collect()
    });
    // All of them hear it first: turning them off one by one waits for each to stop.
    for (_, id, _) in due.iter().filter(|d| !d.2) {
        if let Some(rt) = core.agent_rt(*id) {
            rt.handle.cancel();
        }
    }
    for (task, id, done) in due {
        let off = match core.agent_info(id) {
            Err(e) => e.code == ErrorCode::NotFound,
            Ok(info) => {
                let life = core.effective_state(&info).lifecycle();
                let pending = core.agent_rt(id).is_some_and(|rt| rt.handle.has_pending_input());
                if closing(core) || (done && (life == Lifecycle::Busy || pending)) {
                    false
                } else if life == Lifecycle::Offline {
                    true
                } else {
                    // A turn that waits for a person would hold the stop until its timeout.
                    core.deny_pending_of(info.category, &[id], "the workflow stopped this agent");
                    match core.agent_off(&AgentRef::Id { id }, true).await {
                        Ok(_) => true,
                        Err(e) => {
                            tracing::warn!("workflow {}: turn off {}: {}", live.id, info.spec.name, e.message);
                            false
                        }
                    }
                }
            }
        };
        if off {
            live.change(core, |r| {
                if let Some(x) = r.runs.get_mut(&task) {
                    x.released = true;
                }
            });
        }
    }
}

// ───────────────────────────────── the barrier ─────────────────────────────────

/// A finished task whose work did not get into the orchestrator's branch.
fn not_merged(r: &mut Record, task: &str, why: &str) {
    r.merge = None;
    if let Some(t) = r.task_mut(task) {
        let said = match &t.state {
            TaskState::Done { summary } => format!(" It had reported: {summary}"),
            _ => String::new(),
        };
        t.state = failed(text::clip(&format!("{why}{said}"), super::SUMMARY_CHARS));
    }
}

fn merged(r: &mut Record, task: &str) {
    r.merge = None;
    if let Some(x) = r.runs.get_mut(task) {
        x.merged = true;
    }
}

/// Merge the next finished worker of the phase into the orchestrator's branch, in the order of the spec.
async fn merge(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Merged {
    let r = live.read(Record::clone);
    if let Some(m) = &r.merge {
        return merge_waits(core, live, mem, owner, &r, m).await;
    }
    let next = r.now().iter().filter(|t| matches!(t.state, TaskState::Done { .. })).find_map(|t| r.runs.get(&t.name).filter(|x| !x.merged).map(|x| (t.name.clone(), x)));
    let Some((task, run)) = next else { return Merged::All };
    if crate::quiesce::is_quiesced(core) {
        let text = "The work of this phase is merged after the restart for an update.".to_string();
        return Merged::Waits(Wait { kind: WaitKind::Room, text, agent: None, merge: None }, SAFETY);
    }
    // A worker that was removed after it finished: its branch is still there.
    let worker = core.agent_info(run.agent).unwrap_or_else(|_| AgentInfo {
        id: run.agent,
        branch: run.branch.clone(),
        spec: AgentSpec { name: run.name.clone(), ..owner.spec.clone() },
        ..owner.clone()
    });
    let out = integrate(core, owner, &worker).await;
    match out {
        Integrated::Done | Integrated::Nothing => live.change(core, |r| merged(r, &task)),
        Integrated::Waiting { merge } => live.change(core, |r| {
            r.merge = Some(Merging { task: task.clone(), id: merge, nudges: 0, since_ms: now_ms() });
        }),
        Integrated::Refused { .. } if closing(core) => {}
        Integrated::Refused { why } => live.change(core, |r| not_merged(r, &task, &why)),
    }
    Merged::Again
}

/// The pending merge itself, or the one that took its place.
async fn pending(core: &Arc<Core>, category: CategoryId, id: &str, into: &str, from: &str) -> Option<PendingMerge> {
    let cat = core.cat_rt(category).ok()?;
    let all = blocking(move || Ok(cat.repo.pending_merges().map_err(vcs_err)?.into_iter().map(crate::merges::present).collect::<Vec<_>>())).await.ok()?;
    let of = |m: &&PendingMerge| m.into == into && m.from.as_deref() == Some(from);
    all.iter().find(|m| m.id == id).or_else(|| all.iter().find(of)).cloned()
}

/// A merge waits for decisions: is it over, and does the orchestrator know that it is waited for?
async fn merge_waits(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, r: &Record, m: &Merging) -> Merged {
    let (c, category, id) = (core.clone(), owner.category, m.id.clone());
    let state = tokio::task::spawn_blocking(move || merge_state(&c, category, &id)).await.unwrap_or(MergeState::Open);
    match state {
        MergeState::Finished => {
            live.change(core, |r| merged(r, &m.task));
            return Merged::Again;
        }
        MergeState::Abandoned => {
            live.change(core, |r| not_merged(r, &m.task, "its merge into your branch was abandoned, so its work is only on its own branch."));
            return Merged::Again;
        }
        MergeState::Open if now_ms().saturating_sub(m.since_ms) > WAIT_MS => {
            live.change(core, |r| not_merged(r, &m.task, "its merge into your branch waited 24 hours for a decision."));
            return Merged::Again;
        }
        MergeState::Open => {}
    }
    let Some(run) = r.runs.get(&m.task) else {
        live.change(core, |r| not_merged(r, &m.task, "its worker is not known"));
        return Merged::Again;
    };
    let waiting = pending(core, owner.category, &m.id, &owner.branch, &run.branch).await;
    let files: Vec<String> = waiting.iter().flat_map(|p| p.undecided()).map(|f| f.path.clone()).collect();
    let asked = waiting.iter().flat_map(|p| p.undecided()).any(|f| f.question.is_some());
    let shown = waiting.map_or_else(|| m.id.clone(), |p| p.id);
    let words = match files.len() {
        0 => format!("Merging {} into your branch is decided and has to be finished.", at_name(&run.name)),
        1 => format!("Merging {} into your branch needs a decision on 1 file.", at_name(&run.name)),
        n => format!("Merging {} into your branch needs a decision on {n} files.", at_name(&run.name)),
    };
    let wait = |kind: WaitKind, after: Duration| Merged::Waits(Wait { kind, text: words.clone(), agent: Some(run.agent), merge: Some(shown.clone()) }, after);
    // It was told twice, or it asked: only the owner moves it now.
    if asked || m.nudges >= MAX_NUDGES {
        return wait(WaitKind::Owner, SAFETY);
    }
    if crate::quiesce::is_quiesced(core) {
        return wait(WaitKind::Merge, SAFETY);
    }
    match core.effective_state(owner).lifecycle() {
        Lifecycle::Busy => return wait(WaitKind::Merge, SAFETY),
        Lifecycle::OnlineIdle => {
            let Some(rt) = core.agent_rt(owner.id) else { return wait(WaitKind::Merge, SETTLE) };
            if rt.handle.has_pending_input() || owner.meta.hold.is_some() {
                return wait(WaitKind::Merge, SAFETY);
            }
            if has_cards(core, owner) {
                return wait(WaitKind::Owner, SAFETY);
            }
            let left = mem.settling(owner.id, rt.handle.turn());
            if !left.is_zero() {
                return wait(WaitKind::Merge, left);
            }
        }
        // Off or in error: it is brought back for the decision.
        Lifecycle::Offline | Lifecycle::Error => match online(core, owner.id).await {
            Ok(()) => {}
            Err(Off::Room(_)) => {
                mem.full = true;
                return wait(WaitKind::Merge, SAFETY);
            }
            Err(Off::Failed(why)) => {
                tracing::warn!("workflow {}: {} could not be brought back for merge {}: {why}", live.id, owner.spec.name, m.id);
                live.change(core, |r| {
                    if let Some(m) = &mut r.merge {
                        m.nudges = MAX_NUDGES;
                    }
                });
                return wait(WaitKind::Owner, SAFETY);
            }
        },
    }
    if closing(core) {
        return wait(WaitKind::Merge, SAFETY);
    }
    live.change(core, |r| {
        if let Some(m) = &mut r.merge {
            m.nudges += 1;
        }
    });
    mem.idle.remove(&owner.id);
    if let Ok(o) = core.agent_info(owner.id) {
        tell(core, &o, &text::merge_reminder(r, &run.name, &shown, &files));
    }
    wait(WaitKind::Merge, SAFETY)
}

// ───────────────────────────────── the report ─────────────────────────────────

/// The workflow has ended: one message in the orchestrator's room wakes it, brings it online when it is off, and waits
/// while no turn may start. Its id was stored with the end, so a restart in between hands over the same message.
async fn report(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Next {
    let (owner, id, words, reported) = live.read(|r| (r.owner, r.report_message, r.status.report.clone().unwrap_or_default(), r.reported));
    let done = || {
        live.change(core, |r| r.reported = true);
        Next::End
    };
    let Some(id) = id.filter(|_| !reported) else { return done() };
    release(core, live).await;
    let owner = match core.agent_info(owner) {
        Ok(o) => o,
        Err(e) if e.code == ErrorCode::NotFound => return done(),
        Err(_) => return Next::After(SAFETY),
    };
    let mut msg = crate::agents::text_message(owner.category, owner.room, Author::System, &words);
    msg.id = id;
    let posted = matches!(core.store.get_message(id), Ok(Some(_)));
    if !posted {
        core.publish(Event::MessageCreated(msg.clone()));
    }
    if owner.meta.fired.is_some() || core.dispatched.has(id, owner.id) {
        return done();
    }
    // Handed over before a restart, and answered.
    if mem.restarted
        && posted
        && core.history(owner.room, None, 100).is_ok_and(|h| h.iter().rev().take_while(|m| m.id != id).any(|m| m.author == Author::Agent(owner.id)))
    {
        return done();
    }
    if closing(core) || crate::quiesce::is_quiesced(core) {
        return Next::After(SAFETY);
    }
    if !core.effective_state(&owner).lifecycle().is_online() {
        match online(core, owner.id).await {
            Ok(()) => {}
            Err(Off::Room(why)) => {
                tracing::info!("workflow {}: the report waits for room to bring {} back: {why}", live.id, owner.spec.name);
                mem.full = true;
                return Next::After(SAFETY);
            }
            Err(Off::Failed(why)) => {
                // Its room shows the error and the report; bringing it back by hand is the owner's.
                tracing::warn!("workflow {}: {} could not be brought back for the report: {why}", live.id, owner.spec.name);
                return done();
            }
        }
    }
    let Ok(owner) = core.agent_info(owner.id) else { return Next::After(SETTLE) };
    if core.deliver(&owner, &msg, &words, MentionRole::Routed, Vec::new(), Vec::new()) || core.dispatched.has(id, owner.id) {
        return done();
    }
    Next::After(SETTLE)
}
