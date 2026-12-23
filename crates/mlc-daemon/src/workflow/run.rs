//! The loop of one workflow (docs/specs/pragma-engine.md §13): look at the record and at the agents, do the next thing,
//! wait for an event.
//!
//! * One look goes through the parts in the order of §13, and each part reads the record as it is then. When a part changed
//!   something the next look begins at once after it, but only after every part had its turn: a row of merges, or of checks
//!   that end, does not hold up those that can start.
//! * A look that says that something changed, while the record says that nothing did, again and again, is taken for one that
//!   found nothing ([`SPINS`]).
//! * All tasks are looked at, whatever their phase: what may start, what never can and how it ends is said by
//!   `mlc_protocol::workflow::graph`.
//! * [`look`] decides from what is true now (the record, the agents' states, the repository), never from the event that
//!   woke it. Doing it once more changes nothing, so a missed event or a restart only costs time.
//! * It is woken by the event bus ([`Mem::concerns`]), by [`Live::wake`] (a finish, a cancel, `poke`) and by the nearest
//!   deadline. [`SAFETY`] is the longest it sleeps: it repairs a missed event, nothing depends on it.
//! * While mlcd shuts down agents stop without a reason of their own, so nothing is concluded then ([`closing`]).

use super::ask::Given;
use super::hands::{Off, hand, online, release};
use super::land::{heads, late, leave_merge};
use super::room::Full;
use super::{BY_THE_OWNER, DEFAULT_EFFORT, Live, Record, Run, ask, hands, judge, land, pause, reviews, room, settings_of};
use crate::core::Core;
use crate::routing::at_name;
use crate::spawn::{NoWorker, WorkerSpec, spawn_worker};
use mlc_agent::AgentCtx;
use mlc_agent::swarm::{Closing, ticked};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::MentionRole;
use mlc_protocol::workflow::faults::{TaskFault, nth_agent, shared_failure};
use mlc_protocol::workflow::graph;
use mlc_protocol::workflow::steer::Questions;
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
/// Agents started in one look: then the others are looked at again.
const STARTS: usize = 4;
/// Looks one after the other that change nothing and say that they did: more, and the next one waits for an event.
const SPINS: usize = 20;
/// The longest the end waits for a finished worker that is neither at rest nor busy.
const BETWEEN: Duration = Duration::from_secs(10);
/// How long the stop of a turn that waits for a permission may take before the permission is denied.
pub(super) const CANCELLED: Duration = Duration::from_millis(500);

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
    /// Tasks whose agents were stopped by mlcd, a pause or their provider, not by themselves or a person, and were not looked
    /// at since they may go on.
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
    /// Agents that could not be started: how often, and when the next try is due.
    pub unstarted: HashMap<String, (usize, Instant)>,
    /// Since when the end waits for a worker between two turns.
    pub between: Option<Instant>,
    /// How many may run now (`room.rs`).
    pub room: room::Window,
    /// The orchestrator's side of a question (`ask.rs`).
    pub ask: ask::Mind,
    /// The agents at work (`hands.rs`), and the checks that run (`judge.rs`).
    pub hands: hands::Memo,
    pub judge: judge::Memo,
    /// Money, and the way out of a pause (`pause.rs`).
    pub pause: pause::Mind,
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
    let restart = if restarted { live.read(|r| r.status.tasks().filter(|t| r.works(t)).map(|t| t.name.clone()).collect()) } else { HashSet::new() };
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
    let (mut seen, mut spins) = (live.changes(), 0);
    loop {
        if closing(core) {
            return Next::After(SAFETY);
        }
        spins = if live.changes() == seen { spins + 1 } else { 0 };
        seen = live.changes();
        if spins > SPINS {
            tracing::warn!("workflow {}: {SPINS} looks in a row changed nothing; the next one waits", live.id);
            return Next::After(SETTLE);
        }
        let (ended, cancelling, owner) = live.read(|r| (r.status.state.is_finished(), r.cancelling, r.owner));
        if ended {
            return report(core, live, mem).await;
        }
        let gone = match core.agent_info(owner) {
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
                stop(core, live, mem, false).await;
                continue;
            }
        };
        if closing(core) {
            return Next::After(SAFETY);
        }
        if cancelling {
            stop(core, live, mem, crate::pragma::is_on(core, &owner)).await;
            continue;
        }

        mem.waits.clear();
        let mut soon = SAFETY;
        if let Some(d) = pause::hold(core, live).await {
            // Checks that run are stopped too: they run again after it.
            mem.judge = judge::Memo::default();
            // Who is no longer needed (a decision during the pause) is turned off all the same.
            release(core, live, mem).await;
            return Next::After(d);
        }

        // What runs: the agents, what they reported, its reviews, its way into the orchestrator's branch.
        let mut again = hands::watch(core, live, mem, &owner).await.again(&mut soon);
        // What was seen while the agents were being stopped is not about their work.
        if closing(core) {
            return Next::After(SAFETY);
        }
        let left = release(core, live, mem).await;
        soon = soon.min(left.unwrap_or(SAFETY));
        // A key that is refused, or the owner, has paused it since: nothing is judged, merged or started.
        if paused(live) {
            continue;
        }
        again |= judge::step(core, live, mem, &owner).await.again(&mut soon);
        again |= reviews::step(core, live).again(&mut soon);
        again |= land::step(core, live, mem, &owner).await.again(&mut soon);
        if closing(core) {
            return Next::After(SAFETY);
        }

        // What follows from it: what can never start, lists that are complete, a failure that ends the rest.
        again |= follow(core, live);
        let (step, hold) = ask::step(core, live, mem, &owner).await;
        if step.again(&mut soon) || pause::check(core, live, mem).again(&mut soon) || room::outage(core, live, mem).await.again(&mut soon) {
            continue;
        }
        let full = match start(core, live, mem, &owner, hold).await {
            Started::Some => continue,
            Started::Full(full) => {
                soon = soon.min(full.after);
                Some(full)
            }
            Started::None(after) => {
                soon = soon.min(after);
                None
            }
        };

        // Whoever could start has started; now the rest of what is going on.
        if again {
            // It moves again: what it waited for before is not so any more.
            if waits_for(live, std::mem::take(&mut mem.waits), full).is_none() {
                set_waiting(core, live, None);
            }
            continue;
        }

        // Nothing is left to do: the review of the whole result, or the end.
        if let Some(state) = live.read(over) {
            // One that finished and is about to begin on something else, or has not quite ended its turn: a moment later
            // it is plain which.
            if left == Some(BRIEF) && mem.between.get_or_insert_with(Instant::now).elapsed() < BETWEEN {
                return Next::After(BRIEF);
            }
            mem.between = None;
            if reviews::close(core, live) {
                tracing::info!("workflow {}: phase \"{}\" was added", live.id, live.read(|r| r.spec.phases.last().map(|p| p.name.clone()).unwrap_or_default()));
                continue;
            }
            let late = late(core, &live.read(Record::clone)).await;
            if closing(core) {
                return Next::After(SAFETY);
            }
            let pragma = crate::pragma::is_on(core, &owner);
            // The report says what it cost.
            pause::add_up(core, live, &mut mem.pause);
            live.change(core, |r| {
                // The plan may have grown meanwhile.
                if !r.cancelling && over(r) == Some(state) {
                    finish(r, &owner.spec.name, state, late, pragma);
                }
            });
            continue;
        }

        mem.full = full.is_some() || mem.waits.iter().any(|w| w.kind == WaitKind::Room);
        let wait = waits_for(live, std::mem::take(&mut mem.waits), full);
        set_waiting(core, live, wait);
        return Next::After(soon);
    }
}

/// How the workflow ends, when nothing is left to do: every task has ended and is merged, and nobody has to decide anything.
fn over(r: &Record) -> Option<WorkflowState> {
    // A record of the first engine ends a task before its work is merged.
    let on_its_way = |t: &TaskStatus| t.is_done() && r.runs.get(&t.name).is_some_and(|x| !x.merged) && !r.task_spec(&t.name).is_some_and(TaskSpec::reports_only);
    graph::verdict(&r.spec, &r.status).filter(|_| r.merge.is_none() && !r.status.tasks().any(on_its_way))
}

/// What nothing moves for, or `None` while something does. `full`: why no agent starts although tasks wait.
fn waits_for(live: &Live, waits: Vec<Wait>, full: Option<Full>) -> Option<Wait> {
    let stands = |a: Option<AgentId>| a.is_some_and(|a| waits.iter().any(|w| w.agent == Some(a)));
    let moves = live.read(|r| {
        // (Who looks at one in review is a task of its own.)
        r.status.tasks().filter(|t| !stands(t.agent)).any(|t| r.works(t) || (t.state == TaskState::Running && t.step == TaskStep::Check))
    });
    if moves {
        return None;
    }
    // Who has to act first: the owner, then a clock, then the orchestrator, then room.
    let first = |kind: WaitKind| waits.iter().find(|w| w.kind == kind);
    [WaitKind::Owner, WaitKind::Provider, WaitKind::Limit, WaitKind::Plan, WaitKind::Merge].into_iter().find_map(first).or(waits.last()).cloned().or_else(|| {
        let why = full?.why.unwrap_or_else(|| "as many agents work as may".into());
        Some(Wait { kind: WaitKind::Room, text: format!("No room for another agent now: {}.", why.trim_end_matches('.')), agent: None, merge: None, account: false })
    })
}

fn set_waiting(core: &Core, live: &Live, wait: Option<Wait>) {
    let same = |r: &Record| match (&r.status.waiting, &wait) {
        (None, None) => true,
        (Some(o), Some(w)) => o.kind == w.kind && o.text == w.text && o.agent == w.agent && o.merge == w.merge,
        _ => false,
    };
    if live.read(same) {
        return;
    }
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

/// Fewer agents run than may, and why.
fn set_pace(core: &Core, live: &Live, pace: Option<String>) {
    if live.read(|r| r.status.pace != pace) {
        live.change(core, |r| r.status.pace = pace);
    }
}

// ───────────────────────────────── what follows ─────────────────────────────────

/// Bring the plan and its status in line with what has ended (§3, §4). True when something changed.
fn follow(core: &Core, live: &Live) -> bool {
    let (moved, due, stops) = live.read(|r| {
        let mut st = r.status.clone();
        let moved = graph::settle(&r.spec, &mut st);
        let open = r.spec.phases.iter().any(|p| p.tasks.is_empty()) || st.tasks().any(|t| !t.is_settled());
        (moved, !graph::due_templates(&r.spec, &st, held(&r.spec, &st)).is_empty(), open && graph::stops(&r.spec, &st))
    });
    if !moved && !due && !stops {
        return false;
    }
    let set = settings_of(core);
    live.change(core, |r| {
        if stops {
            tracing::info!("workflow {}: a task failed, and that ends the rest", r.status.id);
            r.replan(graph::stop_rest);
            return;
        }
        let phase = r.status.current_phase;
        graph::settle(&r.spec, &mut r.status);
        for t in graph::due_templates(&r.spec, &r.status, held(&r.spec, &r.status)) {
            let places = r.places_left(&set) + 1;
            count_out(r, &t, places);
        }
        graph::settle(&r.spec, &mut r.status);
        if r.status.current_phase != phase {
            tracing::info!("workflow {}: phase {} of {}", r.status.id, r.status.current_phase + 1, r.status.phases.len());
        }
    });
    true
}

/// An agent called the plan wrong: nothing of a phase that has not begun starts before the answer.
fn held(spec: &WorkflowSpec, status: &WorkflowStatus) -> Option<usize> { Questions::of(spec, status).hold(status) }

/// The list of `template` is complete: one agent per item. `places`: agents that may still be added, its own place included.
fn count_out(r: &mut Record, template: &str, places: usize) {
    // A result can be accepted without the report that has the list.
    let (sources, without): (Vec<String>, Vec<String>) = graph::sources(&r.spec, &r.status, template).into_iter().partition(|s| r.list_of(s).is_some());
    if sources.is_empty() && !without.is_empty() {
        // That is not an empty list.
        let of = r.task_spec(template).and_then(|t| t.each_from.clone()).unwrap_or_default();
        tracing::warn!("workflow {}: {of} is done and gave no list for {template}", r.status.id);
        graph::without_list(&mut r.status, template, &format!("`{of}` is done, and gave no list"));
        r.status.notes.push(format!("Nobody did \"{template}\": one agent per entry of the list of `{of}` was planned, and that is done without a list."));
        return;
    }
    if !without.is_empty() {
        r.status.notes.push(format!("{} gave no list, so nobody did what \"{template}\" had to do for it.", ticked(&without, 10)));
    }
    let items: Vec<(String, String)> = sources.iter().flat_map(|s| r.list_of(s).into_iter().flatten().map(|i| (s.clone(), i.clone()))).collect();
    let made = r.replan(|spec, status| graph::count_out(spec, status, template, &items, places));
    tracing::info!("workflow {}: {} agents for the list of {template}, {} entries left out", r.status.id, made.made, made.left_out.len());
    if let Some(t) = r.task_mut(template).filter(|t| t.state.is_finished()) {
        t.finished_ms.get_or_insert_with(now_ms);
    }
    if !made.left_out.is_empty() {
        let names: Vec<String> = made.left_out.iter().map(|i| workflow::clip(&i.split_whitespace().collect::<Vec<_>>().join(" "), 80)).collect();
        r.status.notes.push(format!("{} entries of the list of \"{template}\" got no agent, because the workflow has as many as it may have. Nobody does: {}.", names.len(), ticked(&names, 10)));
    }
}

// ───────────────────────────────── the end ─────────────────────────────────

/// The workflow has ended: the report is written, and its message chosen, in the same write. `late`: see [`late`].
/// `pragma`: the orchestrator (its name) can start another one.
fn finish(r: &mut Record, orchestrator: &str, state: WorkflowState, late: Vec<String>, pragma: bool) {
    let st = &mut r.status;
    st.state = state;
    st.finished_ms = Some(now_ms());
    (st.waiting, st.paused, st.pace) = (None, None, None);
    leave_merge(r);
    r.asked = None;
    r.outage = None;
    r.late = late;
    r.report_message = Some(MessageId::new());
    r.status.report = Some(closing_words(r, orchestrator, pragma));
    tracing::info!("workflow {} ended: {state:?}", r.status.id);
}

/// The closing report, with what only the record knows.
fn closing_words(r: &Record, orchestrator: &str, pragma: bool) -> String {
    let merges = |task: &str| !r.task_spec(task).is_some_and(TaskSpec::reports_only);
    let branch = |x: &Run| format!("{} ({})", x.branch, at_name(&x.name));
    let mut unmerged: Vec<String> = r.runs.iter().filter(|(t, x)| !x.merged && merges(t)).map(|(_, x)| branch(x)).collect();
    // The work of one that was replaced, when no other agent went on from it and none got the task done.
    let lost = |t: &str, x: &Run| merges(t) && !r.task(t).is_some_and(TaskStatus::is_done) && !r.runs.get(t).is_some_and(|n| n.takes_over || n.branch == x.branch);
    unmerged.extend(r.past.iter().filter(|(t, x)| lost(t, x)).map(|(_, x)| branch(x)));
    let mut more = Vec::new();
    for m in &r.left_merges {
        let who = r.runs.get(&m.task).map_or_else(|| format!("task {}", m.task), |x| at_name(&x.name));
        more.push(format!("Merging {who} into your branch (merge `{}`) still waits, and no new workflow can start before that is settled: decide it (merge_conflicts, then finish_merge), or the owner abandons it.", m.id));
    }
    for x in r.late.iter().filter_map(|t| r.runs.get(t)) {
        more.push(format!("{} was asked for more besides its task: what it does after its report is only on its own branch, {}.", at_name(&x.name), x.branch));
    }
    let stopped = r.cancelled_why.as_deref();
    r.words(orchestrator, |v| v.closing(&Closing { stopped, by_owner: stopped == Some(BY_THE_OWNER), unmerged: &unmerged, more: &more, pragma }))
}

/// It is being cancelled: nothing starts, nothing more is merged, the workers stop; what they committed stays.
async fn stop(core: &Arc<Core>, live: &Live, mem: &mut Mem, pragma: bool) {
    live.change(core, |r| {
        r.replan(graph::stop_rest);
        r.status.waiting = None;
    });
    release(core, live, mem).await;
    let late = late(core, &live.read(Record::clone)).await;
    let name = core.agent_info(live.read(|r| r.owner)).map(|i| i.spec.name).unwrap_or_default();
    if !closing(core) {
        pause::add_up(core, live, &mut pause::Mind::default());
        live.change(core, |r| finish(r, &name, WorkflowState::Cancelled, late, pragma));
    }
}

// ───────────────────────────────── the workers ─────────────────────────────────

/// What came of starting what is ready.
enum Started {
    Some,
    /// Nothing to start, or not now: look again after this.
    None(Duration),
    /// There is no room for another one.
    Full(Full),
}

/// Give out the places that are free, as many as there is room for (§4, §10.2): first to agents that were stopped in the
/// middle of their work, one after the other, then to those that have to repair or combine what they did, then to the tasks
/// that are ready. Nobody else begins a turn of an agent that has no place. `hold`: nothing of this phase or a later one starts.
async fn start(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, hold: Option<usize>) -> Started {
    let most = crate::pragma::max_parallel(core);
    let (back, ready, mut working, at_once, shown, provider) = live.read(|r| {
        let stuck = stuck(r);
        let ready: Vec<String> = graph::ready(&r.spec, &r.status, hold).into_iter().filter(|t| !stuck.contains(t)).collect();
        // Nobody can be told anything while mlcd waits for an update.
        let told = !crate::quiesce::is_quiesced(core);
        let queued = r.status.tasks().filter(|t| told && t.queued && t.state == TaskState::Running);
        let back: Vec<Back> = queued.filter_map(|t| r.runs.get(&t.name).map(|x| Back { task: t.name.clone(), agent: x.agent, told: x.helped.is_owed(), stood_ms: x.stood_ms })).collect();
        (back, ready, r.working(), r.at_once(most), r.status.max_parallel, r.provider.clone())
    });
    if shown.map(usize::from) != Some(at_once) {
        live.change(core, |r| r.status.max_parallel = Some(at_once as u8));
    }
    mem.unstarted.retain(|t, _| ready.contains(t));
    // While one waits for the limit of the account another one would only wait there too.
    if (back.is_empty() && ready.is_empty()) || mem.waits.iter().any(|w| w.account && w.kind == WaitKind::Limit) {
        set_pace(core, live, None);
        return Started::None(SAFETY);
    }
    let (mut n, mut soon) = (0, SAFETY);
    // One that is in a turn (it answers the owner, or its turn is still ending) is at work: it takes a place. What it is to be
    // told it gets now, and it goes on when it rests.
    let (at_work, mut back): (Vec<Back>, Vec<Back>) = back.into_iter().partition(|b| core.agent_rt(b.agent).is_some_and(|rt| rt.handle.is_alive() && !rt.handle.at_rest()));
    working += at_work.len();
    let mut told = false;
    for b in at_work {
        if b.told && working <= at_once {
            go_back(core, live, mem, &b);
            told = true;
        } else {
            soon = soon.min(if core.agent_info(b.agent).is_ok_and(|i| core.effective_state(&i).lifecycle() == Lifecycle::Busy) { SETTLE } else { BRIEF });
        }
    }
    if told {
        return Started::Some;
    }
    // Who had a place last goes on first: a restart gives nobody the place of another.
    back.sort_by_key(|b| (b.told, std::cmp::Reverse(b.stood_ms)));
    let comes_back = back.len();
    // Places of those that go on a little later: nobody else gets them.
    let mut kept = 0;
    for (i, task) in back.iter().map(|b| b.task.clone()).chain(ready).enumerate() {
        if closing(core) || n == STARTS || paused(live) {
            break;
        }
        if working + n + kept >= at_once {
            set_pace(core, live, None);
            return match (n, kept) {
                (0, 0) => Started::Full(Full { why: None, after: soon }),
                (0, _) => Started::None(soon),
                _ => Started::Some,
            };
        }
        // Agents that all go on again begin one after the other.
        if back.get(i).is_some_and(|b| !b.told)
            && let Some(left) = mem.hands.next.map(|t| t.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero())
        {
            kept += 1;
            soon = soon.min(left);
            continue;
        }
        // It goes on from the work of an agent that is still being stopped: what that one had not committed comes first.
        let before = live.read(|r| r.past.iter().find(|(t, x)| i >= comes_back && *t == task && !x.released && r.from.contains_key(t)).map(|(_, x)| (x.agent, at_name(&x.name))));
        if let Some((agent, who)) = before {
            match mem.hands.stays.get(&agent) {
                Some((why, _)) => {
                    let text = format!("{who} cannot be turned off ({}), and the next agent of {task} goes on from its work: that is tried again.", why.trim_end_matches('.'));
                    mem.waits.push(Wait { kind: WaitKind::Room, text, agent: None, merge: None, account: false });
                }
                None => soon = soon.min(BRIEF),
            }
            continue;
        }
        if let Some((_, due)) = mem.unstarted.get(&task).filter(|(_, due)| *due > Instant::now()) {
            soon = soon.min(due.duration_since(Instant::now()));
            mem.waits.push(Wait { kind: WaitKind::Room, text: format!("The agent of {task} could not be started: that is tried again."), agent: None, merge: None, account: false });
            continue;
        }
        let alone = working + n == 0;
        let full = match room::room(core, live, mem, &provider, alone) {
            Err(full) => full,
            Ok(()) if i < comes_back => {
                go_back(core, live, mem, &back[i]);
                n += 1;
                continue;
            }
            Ok(()) => match start_one(core, live, mem, owner, &task).await {
                Ok(()) => {
                    n += 1;
                    continue;
                }
                Err(NoWorker::Room(why)) => Full { why: Some(why), after: SAFETY },
                Err(NoWorker::Failed(why)) => {
                    if closing(core) {
                        break;
                    }
                    if not_started(core, live, mem, &task, &why) {
                        return Started::Some;
                    }
                    soon = BRIEF;
                    continue;
                }
            },
        };
        set_pace(core, live, room::pace(working + n, at_once, &full));
        return Started::Full(Full { after: full.after.min(soon), ..full });
    }
    set_pace(core, live, None);
    if n > 0 { Started::Some } else { Started::None(soon) }
}

/// A task whose agent waits for a place.
struct Back {
    task: String,
    agent: AgentId,
    /// There is something to tell it (`Record::send_back`); else it goes on where it stopped (`Record::stand`).
    told: bool,
    /// When it lost its place ([`Record::stand`]).
    stood_ms: Option<Millis>,
}

/// There is a place for this agent again: it is told what it has to repair or to combine, or to go on. One that is off, or
/// has an error, is brought back by who watches it, and gets it then.
fn go_back(core: &Core, live: &Live, mem: &mut Mem, b: &Back) {
    live.change(core, |r| r.give_place(&b.task));
    mem.idle.remove(&b.agent);
    // What a usage limit that ended meanwhile has kept for it.
    crate::usage::came_online(core, b.agent);
    if b.told {
        hands::post(core, live, &b.task);
    }
    // The owner's answers to its cards.
    crate::plans::deliver_pending(core, b.agent);
    if b.told {
        return;
    }
    mem.hands.next = Some(Instant::now() + core.cfg.swarm.apart);
    mem.restart.insert(b.task.clone());
}

/// Tasks of a phase in which several failed alike while nothing of it is done: the cause is asked about once, and nobody
/// else is sent into it before the answer.
fn stuck(r: &Record) -> HashSet<String> {
    let asked = |t: &String| r.task(t).is_some_and(|t| t.ask.is_some());
    let alike = |p: &&PhaseStatus| shared_failure(p).is_some_and(|(tasks, _)| tasks.iter().any(asked));
    r.status.phases.iter().filter(alike).flat_map(|p| &p.tasks).filter(|t| t.role == TaskRole::Worker).map(|t| t.name.clone()).collect()
}

/// The agent of `task` could not be started. It is tried again a few times; true when it is a fault of the task now.
fn not_started(core: &Core, live: &Live, mem: &mut Mem, task: &str, why: &str) -> bool {
    tracing::warn!("workflow {}: no agent for task {task}: {why}", live.id);
    let (tries, due) = mem.unstarted.entry(task.to_string()).or_insert_with(|| (0, Instant::now()));
    if let Some(d) = core.cfg.swarm.not_started.get(*tries) {
        *tries += 1;
        *due = Instant::now() + *d;
        return false;
    }
    mem.unstarted.remove(task);
    hands::fault(core, live, task, None, TaskFault::NotStarted, &format!("its agent could not be started: {why}"));
    true
}

/// Nothing begins now, and what is seen of the agents is that their turns were cut.
fn paused(live: &Live) -> bool { live.read(|r| r.status.paused.is_some()) }

/// Start the agent of `task`: its branch, what it looks at, the record, then its first message.
async fn start_one(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, task: &str) -> Result<(), NoWorker> {
    let found = live.read(|r| {
        let (t, row) = (r.task_spec(task)?, r.task(task)?);
        // Who looks starts from the work it looks at, who takes over from what the one before it did.
        let from = match t.role {
            TaskRole::Checker => t.of.as_ref().and_then(|of| r.runs.get(of)).map(|x| x.branch.clone()),
            _ => r.from.get(task).cloned(),
        };
        let spec = WorkerSpec {
            workflow: r.status.id.clone(),
            task: task.to_string(),
            provider: r.provider.clone(),
            model: r.model.clone(),
            effort: row.effort.clone().or_else(|| t.effort.clone()).or_else(|| Some(DEFAULT_EFFORT.to_string())),
            guardrails: t.guardrails,
            from,
        };
        let replaced: Vec<AgentId> = r.past.iter().map(|(_, x)| x.agent).chain(row.tried.iter().map(|t| t.agent)).collect();
        let goes_on = r.from.contains_key(task);
        // Its changes are counted from where the first one began.
        let base = r.past.iter().rev().find(|(t, _)| t == task && goes_on).and_then(|(_, x)| x.base);
        Some((spec, replaced, goes_on, base))
    });
    let Some((spec, replaced, goes_on, base)) = found else { return Ok(()) };
    // An agent that was made just before a restart, and not recorded any more, is that task's agent. One that was replaced is not.
    let role = WorkflowRole { id: live.id.clone(), task: task.to_string() };
    let made = core.list_agents(Some(owner.category)).unwrap_or_default().into_iter().find(|a| a.meta.workflow.as_ref() == Some(&role) && a.meta.fired.is_none() && !replaced.contains(&a.id));
    let info = match made {
        // Off, if more were online than may be: that says nothing about its task (as for one that ran already).
        Some(i) => {
            mem.restart.insert(task.to_string());
            i
        }
        None => spawn_worker(core, owner.id, spec).await?,
    };
    mem.unstarted.remove(task);
    // Before the record: an agent that is recorded has what it is told to look at.
    reviews::prepare(core, live, task, &info).await;
    let head = head_of(core, info.category, &info.branch).await;
    let wanted = live.change(core, |r| {
        r.status.spend.agents = r.status.spend.agents.saturating_add(1);
        let run = Run { base: base.or(head), takes_over: goes_on, ..Run::new(&info) };
        // The plan was changed meanwhile: nobody waits for this one, and it is turned off.
        let Some(t) = r.task_mut(task).filter(|t| t.state == TaskState::Waiting) else {
            r.past.push((task.to_string(), run));
            return false;
        };
        t.state = TaskState::Running;
        t.step = TaskStep::Work;
        t.agent = Some(info.id);
        t.started_ms = Some(now_ms());
        t.finished_ms = None;
        t.note = nth_agent(t.tried.len());
        r.from.remove(task);
        r.runs.insert(task.to_string(), run);
        true
    });
    // mlcd stops, or it was paused meanwhile: the agent is written down, and gets its task when it goes on.
    if wanted && !closing(core) && !live.read(|r| r.cancelling || r.status.paused.is_some()) {
        hand(core, live, owner, task, false);
    }
    Ok(())
}

/// The head of a branch now.
pub(super) async fn head_of(core: &Arc<Core>, category: CategoryId, branch: &str) -> Option<ChangesetId> { heads(core, category, vec![branch.to_string()]).await.remove(branch) }

// ───────────────────────────────── the report ─────────────────────────────────

/// The workflow has ended: its report is read, and its last workers are turned off. A finished one that was asked for
/// more goes on until that is done, and is waited for here (another workflow can start meanwhile).
async fn report(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Next {
    let workers = release(core, live, mem).await;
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
    match ask::given(core, mem, &owner, id) {
        Given::Read => return done(),
        Given::Underway(d) => return Some(d),
        Given::Not => {}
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
pub(super) async fn behind(core: &Arc<Core>, owner: &AgentInfo) -> Option<String> {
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
        n => Some(format!("Your working copy has {}, so the merged files are not in it yet: commit first, then check.", mlc_protocol::plural(n, "uncommitted file"))),
    }
}
