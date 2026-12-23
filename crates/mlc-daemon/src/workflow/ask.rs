//! Questions to the orchestrator (docs/specs/pragma-engine.md §8): tasks to decide, the phase to write, plans an agent
//! called wrong.
//!
//! * One message for all of them ([`View::ask`]), when it is at rest and nothing new has come for a while, or at once when
//!   nothing else can go on. Its id is in the record before it is posted ([`super::Asked`]), so a restart hands over the same one.
//! * It counts as read when a turn that began on it has ended. No answer then: two reminders, then the owner is asked.
//!   Nothing runs out. An orchestrator that is off or stopped with an error is brought back; one whose provider does not
//!   answer is not reminded for that.
//! * The hold ([`step`]'s second answer): nothing of a phase that has not begun starts while an agent's `replan` is
//!   unanswered, or while the orchestrator is in a turn (the owner may just have changed the request).

use super::hands::{Off, has_cards, online};
use super::run::{BRIEF, Mem, SAFETY, SETTLE, Step, Wait, behind, closing};
use super::{Asked, Live, Record};
use crate::core::Core;
use crate::routing::at_name;
use mlc_agent::swarm::View;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::MentionRole;
use mlc_protocol::workflow::faults::{Trouble, trouble_of};
use mlc_protocol::workflow::graph;
use mlc_protocol::workflow::steer::Questions;
use mlc_protocol::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Times it is told again when its turn ended without an answer.
const MAX_NUDGES: u8 = 2;
/// `Asked::nudges` of a question that is the owner's now.
const OVER: u8 = MAX_NUDGES + 1;

/// What this process knows of the orchestrator besides the record.
#[derive(Default)]
pub(super) struct Mind {
    /// Since when something is to be asked that no message has.
    news: Option<Instant>,
    /// Since when a phase that could start waits for the end of a turn.
    held: HashMap<String, Instant>,
    /// The turn in which it answered: what it decided does not wait for the end of that turn.
    answered: Option<u64>,
    /// Times it was brought back after an error since its last good turn, and when the next one is.
    pub(super) tries: u32,
    next: Option<Instant>,
    /// Its last turn ended with an error.
    failed: bool,
    /// That was its provider, which did not answer: it did not leave the question open.
    excused: bool,
    /// The same for the merge it decides, and that merge with the last reminder of it (`land.rs`).
    pub(super) merge_excused: bool,
    pub(super) merge_told: Option<(String, MessageId)>,
    /// The question is the owner's since this turn of it. After another one (the owner told it something) it is reminded once.
    over: Option<u64>,
}

/// Ask what has to be asked. The second answer is the hold: nothing of this phase or a later one starts now.
pub(super) async fn step(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> (Step, Option<usize>) {
    let q = live.read(|r| Questions::of(&r.spec, &r.status));
    let answered = live.read(|r| r.asked.is_some()) && live.change(core, |r| forget_answered(r, &q));
    if answered && let Some(rt) = core.agent_rt(owner.id).filter(|rt| !rt.handle.at_rest()) {
        mem.ask.answered = Some(rt.handle.turn());
    }
    let asked = if q.is_empty() {
        mem.ask.news = None;
        Step::Idle
    } else {
        ask(core, live, mem, owner, &q).await
    };
    if asked == Step::Changed {
        return (asked, None);
    }
    waits_for(live, mem, owner, &q);
    let replan = live.read(|r| q.hold(&r.status));
    let (turn, soon) = in_a_turn(core, live, mem, owner);
    (if soon.is_some() { sooner(asked, soon) } else { asked }, replan.into_iter().chain(turn).min())
}

fn sooner(step: Step, other: Option<Duration>) -> Step {
    match (step, other) {
        (Step::Soon(a), Some(b)) => Step::Soon(a.min(b)),
        (Step::Idle, Some(b)) => Step::Soon(b),
        (s, _) => s,
    }
}

// ───────────────────────────────── what is asked ─────────────────────────────────

fn phase_name(r: &Record, i: usize) -> Option<String> { r.spec.phases.get(i).map(|p| p.name.clone()) }

/// What was decided is no longer asked: the same task may come back with another failure. True when something was.
fn forget_answered(r: &mut Record, q: &Questions) -> bool {
    let plan = q.plan.and_then(|i| phase_name(r, i));
    let Some(a) = &mut r.asked else { return false };
    let before = (a.tasks.len(), a.plan.is_some(), a.replan.len());
    a.tasks.retain(|t| q.tasks.contains(t));
    a.replan.retain(|t| q.replan.contains(t));
    a.plan = a.plan.take().filter(|p| plan.as_ref() == Some(p));
    let after = (a.tasks.len(), a.plan.is_some(), a.replan.len());
    if after == (0, false, 0) {
        r.asked = None;
    }
    before != after
}

/// Something is open that the last message did not have.
fn is_new(r: &Record, q: &Questions) -> bool {
    let Some(a) = &r.asked else { return true };
    let later = |t: &String| r.status.task(t).and_then(|t| t.ask.as_ref()).is_some_and(|k| k.since_ms > a.since_ms);
    q.tasks.iter().any(|t| !a.tasks.contains(t) || later(t)) || q.replan.iter().any(|t| !a.replan.contains(t)) || q.plan.and_then(|i| phase_name(r, i)).is_some_and(|p| a.plan.as_ref() != Some(&p))
}

/// Nothing else of the workflow can go on: whoever waits, waits for the answer.
fn alone(r: &Record, q: &Questions) -> bool { !r.status.tasks().any(|t| t.state == TaskState::Running) && graph::ready(&r.spec, &r.status, q.hold(&r.status)).is_empty() }

/// The words for the orchestrator, from the plan as it is now.
fn words(r: &Record, orchestrator: &str, f: impl FnOnce(&View) -> String) -> String {
    let agent = |t: &str| r.runs.get(t).map(|x| x.name.clone());
    let report = |t: &str| r.runs.get(t).and_then(|x| x.report.as_ref()).map(|x| x.summary.clone());
    f(&View { orchestrator, spec: &r.spec, status: &r.status, ledger: &r.ledger, agent: &agent, report: &report })
}

async fn ask(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, q: &Questions) -> Step {
    if live.read(|r| is_new(r, q)) {
        let since = *mem.ask.news.get_or_insert_with(Instant::now);
        let left = core.cfg.swarm.gather.saturating_sub(since.elapsed());
        if !left.is_zero() && !live.read(|r| alone(r, q)) {
            return Step::Soon(left);
        }
        if let Err(wait) = reach(core, live, mem, owner).await {
            return wait;
        }
        choose(core, live, q, 0);
        mem.ask.news = None;
        (mem.ask.failed, mem.ask.excused, mem.ask.over) = (false, false, None);
        return bring(core, live, mem, owner, q).await;
    }
    mem.ask.news = None;
    let Some(asked) = live.read(|r| r.asked.clone()) else { return Step::Idle };
    if asked.nudges >= OVER {
        let Some(turn) = core.agent_rt(owner.id).map(|rt| rt.handle.turn()) else { return Step::Idle };
        if *mem.ask.over.get_or_insert(turn) == turn || !at_rest(core, owner) || owner.meta.hold.is_some() {
            return Step::Idle;
        }
        let left = mem.settling(owner.id, turn);
        if !left.is_zero() {
            return Step::Soon(left);
        }
        mem.ask.over = None;
        choose(core, live, q, MAX_NUDGES);
        return bring(core, live, mem, owner, q).await;
    }
    let Some(id) = asked.message else {
        choose(core, live, q, 0);
        return Step::Changed;
    };
    match given(core, mem, owner, id) {
        Given::Underway(d) => Step::Soon(d),
        Given::Not => match reach(core, live, mem, owner).await {
            Ok(()) => bring(core, live, mem, owner, q).await,
            Err(wait) => wait,
        },
        Given::Read => {
            if let Err(wait) = reach(core, live, mem, owner).await {
                return wait;
            }
            if has_cards(core, owner) {
                mem.waits.push(Wait { kind: WaitKind::Owner, text: format!("{} waits for your answer.", at_name(&owner.spec.name)), agent: None, merge: None, account: false });
                return Step::Soon(SAFETY);
            }
            if helpers(core, owner) {
                return Step::Soon(SAFETY);
            }
            let Some(rt) = core.agent_rt(owner.id) else { return Step::Soon(SETTLE) };
            let left = mem.settling(owner.id, rt.handle.turn());
            if !left.is_zero() {
                return Step::Soon(left);
            }
            if !std::mem::take(&mut mem.ask.failed) {
                mem.ask.tries = 0;
            }
            if mem.ask.excused {
                // The same message once more: an outage of hours leaves one in its room, not one for each try.
                core.dispatched.release(id, owner.id);
                let next = bring(core, live, mem, owner, q).await;
                mem.ask.excused = !core.dispatched.has(id, owner.id);
                return next;
            }
            if asked.nudges < MAX_NUDGES {
                choose(core, live, q, asked.nudges + 1);
            } else {
                to_the_owner(core, live, owner, q);
                mem.ask.over = Some(rt.handle.turn());
                return Step::Changed;
            }
            bring(core, live, mem, owner, q).await
        }
    }
}

/// The next message is chosen: its id is in the record before anything is posted.
fn choose(core: &Core, live: &Live, q: &Questions, nudges: u8) {
    live.change(core, |r| {
        let plan = q.plan.and_then(|i| phase_name(r, i));
        r.asked = Some(Asked { message: Some(MessageId::new()), delivered: false, nudges, since_ms: now_ms(), tasks: q.tasks.clone(), plan, replan: q.replan.clone() });
    });
}

/// It was told often enough: the owner decides, and the plan goes on without a word about a `replan` it read.
fn to_the_owner(core: &Core, live: &Live, owner: &AgentInfo, q: &Questions) {
    tracing::info!("workflow {}: {} did not answer; the owner is asked", live.id, owner.spec.name);
    live.change(core, |r| {
        for t in &q.tasks {
            if let Some(a) = r.status.task_mut(t).and_then(|t| t.ask.as_mut()) {
                a.owner = true;
            }
        }
        for t in &q.replan {
            if let Some(t) = r.status.task_mut(t) {
                t.replan = None;
            }
            r.status.notes.push(format!("{t} said that the plan has to change. {} did not answer that, so the plan went on as it was.", at_name(&owner.spec.name)));
        }
        if let Some(a) = &mut r.asked {
            a.nudges = OVER;
        }
    });
}

// ───────────────────────────────── the orchestrator's room ─────────────────────────────────

/// A message to the orchestrator, chosen in the record, as it stands now.
pub(super) enum Given {
    /// It has not had it: post it when it is not there yet, and hand it over.
    Not,
    /// It waits in the mailbox, or a turn reads it: look again after this.
    Underway(Duration),
    /// A turn that began on it has ended (or a conversation built from its room had it).
    Read,
}

/// Has the orchestrator had the message `id`? In the mailbox is not read: that is only in memory, and is dropped when it is
/// turned off or mlcd stops.
pub(super) fn given(core: &Core, mem: &Mem, owner: &AgentInfo, id: MessageId) -> Given {
    let rt = core.agent_rt(owner.id);
    let reading = rt.as_ref().is_some_and(|rt| rt.handle.current_input() == Some(id));
    let rests = rt.as_ref().is_none_or(|rt| rt.handle.at_rest());
    let busy = core.effective_state(owner).lifecycle() == Lifecycle::Busy;
    let taken = crate::resume::taken_at(core, owner.id, id);
    // Asked after the look at its turn: a turn that this stop of mlcd cut did not end by itself.
    if closing(core) {
        return Given::Underway(SAFETY);
    }
    if let Some(at) = taken {
        if reading {
            return Given::Underway(if busy { SAFETY } else { BRIEF });
        }
        // Read, or stopped by the owner while it read: it is in its conversation, and nobody is asked twice.
        if at >= mem.since {
            return Given::Read;
        }
        // A restart was in the way. Its turn was cut (it is told to continue, with the message in its conversation), or
        // had ended and that was not written down any more.
        if !rests || busy || owner.meta.hold.is_some() {
            return Given::Underway(if busy || rests { SAFETY } else { BRIEF });
        }
        if core.history(owner.room, None, 100).is_ok_and(|h| h.iter().any(|m| m.author == Author::Agent(owner.id) && m.created_ms >= at && m.status == MessageStatus::Complete)) {
            return Given::Read;
        }
    }
    // It waits in the mailbox behind another turn, or for the end of a hold.
    if core.dispatched.has(id, owner.id) {
        return Given::Underway(if busy || rests { SAFETY } else { BRIEF });
    }
    Given::Not
}

/// Online, and nothing waits, runs or ends.
fn at_rest(core: &Core, owner: &AgentInfo) -> bool { core.agent_rt(owner.id).is_some_and(|rt| rt.handle.is_alive() && rt.handle.at_rest() && rt.handle.info().state.lifecycle() == Lifecycle::OnlineIdle) }

/// Can the orchestrator be told something now? One that is off is brought back. `Err`: not yet.
pub(super) async fn reach(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Result<(), Step> {
    let who = at_name(&owner.spec.name);
    let wait = |mem: &mut Mem, kind: WaitKind, text: String| mem.waits.push(Wait { kind, text, agent: None, merge: None, account: false });
    if closing(core) || crate::quiesce::is_quiesced(core) {
        return Err(Step::Soon(SAFETY));
    }
    if let Some(h) = &owner.meta.hold {
        let why = h.note.as_deref().map(|n| n.trim_end_matches('.').to_string()).unwrap_or_else(|| format!("the limit of {} is reached", h.provider));
        if h.auto_resumes() {
            wait(mem, WaitKind::Limit, format!("{who} pauses and answers when it goes on by itself: {why}."));
        } else {
            wait(mem, WaitKind::Owner, format!("{who} waits for you to resume it: {why}."));
        }
        return Err(Step::Soon(SAFETY));
    }
    let state = core.effective_state(owner);
    match state.lifecycle() {
        Lifecycle::Busy => {
            if matches!(state, AgentState::AwaitingPermission { .. }) {
                wait(mem, WaitKind::Owner, format!("{who} needs your permission to go on."));
            }
            return Err(Step::Soon(SAFETY));
        }
        Lifecycle::OnlineIdle => {
            let Some(rt) = core.agent_rt(owner.id) else { return Err(Step::Soon(SETTLE)) };
            return if rt.handle.at_rest() { Ok(()) } else { Err(Step::Soon(BRIEF)) };
        }
        Lifecycle::Error | Lifecycle::Offline => {}
    }
    // Its turn ended with an error: at once again the first time, unless its provider does not answer.
    let error = if let AgentState::Failed { error } = &state { Some(error.as_str()) } else { None };
    let provider = error.is_some_and(|e| trouble_of(e) == Trouble::Provider);
    mem.ask.failed |= error.is_some();
    mem.ask.excused |= provider;
    mem.ask.merge_excused |= provider;
    if mem.ask.next.is_none() && (provider || mem.ask.tries > 0) {
        let after = (core.cfg.swarm.probe_after_ms)(mem.ask.tries.saturating_sub(u32::from(!provider)));
        mem.ask.next = Some(Instant::now() + Duration::from_millis(after));
    }
    if let Some(left) = mem.ask.next.map(|n| n.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero()) {
        if provider {
            wait(mem, WaitKind::Provider, format!("{who} has to answer, and its provider does not: it is tried again by itself."));
        } else {
            wait(mem, WaitKind::Owner, format!("{who} has to answer, and could not be brought back: look at its room."));
        }
        return Err(Step::Soon(left));
    }
    mem.ask.next = None;
    mem.idle.remove(&owner.id);
    match online(core, owner.id).await {
        Ok(()) => {
            if error.is_some() {
                mem.ask.tries += 1;
            }
            Err(Step::Soon(BRIEF))
        }
        Err(Off::Room(why)) => {
            mem.full = true;
            wait(mem, WaitKind::Room, format!("{who} has to answer, and there is no room to bring it back: {why}"));
            Err(Step::Soon(SAFETY))
        }
        Err(Off::Failed(why)) => {
            tracing::warn!("workflow {}: {} could not be brought back for a question: {why}", live.id, owner.spec.name);
            mem.ask.tries += 1;
            wait(mem, WaitKind::Owner, format!("{who} has to answer, and could not be brought back: {why}"));
            Err(Step::Soon(BRIEF))
        }
    }
}

/// Post the chosen message, if it is not in its room yet, and hand it over.
async fn bring(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, q: &Questions) -> Step {
    let Some((id, nudges, told)) = live.read(|r| r.asked.as_ref().and_then(|a| Some((a.message?, a.nudges, r.told_ms)))) else { return Step::Idle };
    let message = |text: &str| Message { id, ..crate::agents::text_message(owner.category, owner.room, Author::System, text) };
    let text = match core.store.get_message(id) {
        Ok(Some(m)) => m.text(),
        _ => {
            let mut text = live.read(|r| words(r, &owner.spec.name, |v| if nudges == 0 { v.ask(q, told, now_ms()) } else { v.remind(q, nudges >= MAX_NUDGES) }));
            if nudges == 0 && let Some(line) = behind(core, owner).await {
                text = format!("{text}\n{line}");
            }
            // The answer may have come meanwhile (a client, the owner).
            if live.read(|r| r.asked.as_ref().and_then(|a| a.message) != Some(id) || Questions::of(&r.spec, &r.status) != *q) {
                return Step::Changed;
            }
            core.publish(Event::MessageCreated(message(&text)));
            // Woken for another reason before this reaches it, it knows it.
            crate::resume::owe(core, owner.id, id);
            text
        }
    };
    if !core.deliver(owner, &message(&text), &text, MentionRole::Routed, Vec::new(), Vec::new()) && !core.dispatched.has(id, owner.id) {
        return Step::Soon(SETTLE);
    }
    mem.idle.remove(&owner.id);
    live.change(core, |r| {
        let Some(a) = r.asked.as_mut().filter(|a| a.message == Some(id)) else { return };
        a.delivered = true;
        if a.nudges == 0 {
            r.told_ms = a.since_ms;
        }
    });
    tracing::info!("workflow {}: {} is asked ({} to decide, a phase to write: {}, {} plans called wrong; reminder {nudges})", live.id, owner.spec.name, q.tasks.len(), q.plan.is_some(), q.replan.len());
    Step::Soon(SETTLE)
}

/// Helpers the orchestrator started by itself still work: it waits for them, and answers after that.
fn helpers(core: &Core, owner: &AgentInfo) -> bool {
    core.list_agents(Some(owner.category)).unwrap_or_default().iter().any(|a| a.meta.parent == Some(owner.id) && a.meta.workflow.is_none() && core.effective_state(a).lifecycle() == Lifecycle::Busy)
}

// ───────────────────────────────── what people see ─────────────────────────────────

fn names(tasks: &[&TaskStatus]) -> String {
    let more = if tasks.len() > 4 { ", …" } else { "" };
    format!("{} tasks ({}{more})", tasks.len(), tasks.iter().take(4).map(|t| t.name.as_str()).collect::<Vec<_>>().join(", "))
}

/// Why nothing moves, when nothing does.
fn waits_for(live: &Live, mem: &mut Mem, owner: &AgentInfo, q: &Questions) {
    let who = at_name(&owner.spec.name);
    let mut put = |kind: WaitKind, text: String, agent: Option<AgentId>| mem.waits.push(Wait { kind, text, agent, merge: None, account: false });
    live.read(|r| {
        let over = r.asked.as_ref().is_some_and(|a| a.nudges >= OVER);
        for t in &q.replan {
            put(WaitKind::Plan, format!("{who} looks at the plan again: {t} says that it has to change."), None);
        }
        if let Some(p) = q.plan.and_then(|i| phase_name(r, i)) {
            if over {
                put(WaitKind::Owner, format!("{who} did not write the tasks of phase \"{p}\": tell it what to do, or stop the workflow."), None);
            } else {
                put(WaitKind::Plan, format!("{who} writes the tasks of phase \"{p}\"."), None);
            }
        }
        let asked = |of_owner: bool| r.status.tasks().filter(|t| t.ask.as_ref().is_some_and(|a| a.owner == of_owner)).collect::<Vec<_>>();
        match asked(false).as_slice() {
            [] => {}
            [t] => put(WaitKind::Plan, format!("{who} decides about {}: its agent {}.", t.name, t.ask.as_ref().map_or("", |a| a.fault.words())), t.agent),
            all => put(WaitKind::Plan, format!("{who} decides about {}.", names(all)), None),
        }
        match asked(true).as_slice() {
            [] => {}
            [t] => {
                let what = match t.ask.as_ref().map(|a| a.fault) {
                    Some(TaskFault::Stopped) => "you stopped its agent".to_string(),
                    f => format!("its agent {}", f.map_or("", TaskFault::words)),
                };
                put(WaitKind::Owner, format!("{} waits for your decision: {what}.", t.name), t.agent);
            }
            all => put(WaitKind::Owner, format!("{} wait for your decision.", names(all)), None),
        }
    });
}

// ───────────────────────────────── the hold ─────────────────────────────────

/// While the orchestrator is in a turn no new phase begins, for a while: the owner may just have changed the request. The
/// first phase does not wait (its turn is the one that started the workflow), nor what it decided in this turn.
fn in_a_turn(core: &Core, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> (Option<usize>, Option<Duration>) {
    let Some(rt) = core.agent_rt(owner.id).filter(|rt| rt.handle.is_alive() && !rt.handle.at_rest()) else { return (None, None) };
    if mem.ask.answered == Some(rt.handle.turn()) {
        return (None, None);
    }
    let next = live.read(|r| {
        let i = graph::first_unstarted(&r.status);
        let due = |names: Vec<String>| names.iter().any(|t| r.spec.phase_of(t).is_some_and(|p| p >= i));
        let name = phase_name(r, i).filter(|_| i > 0)?;
        (due(graph::ready(&r.spec, &r.status, None)) || due(graph::due_templates(&r.spec, &r.status, None))).then_some((i, name))
    });
    let Some((i, name)) = next else { return (None, None) };
    let since = *mem.ask.held.entry(name.clone()).or_insert_with(Instant::now);
    let left = core.cfg.swarm.owner_turn.saturating_sub(since.elapsed());
    if left.is_zero() {
        return (None, None);
    }
    mem.waits.push(Wait { kind: WaitKind::Plan, text: format!("Phase \"{name}\" starts when {} has ended its turn.", at_name(&owner.spec.name)), agent: None, merge: None, account: false });
    // Between two turns nothing is sent.
    let busy = rt.handle.info().state.lifecycle() == Lifecycle::Busy;
    (Some(i), Some(if busy { left } else { left.min(BRIEF) }))
}

/// The agent waits for its own workflow, or for the report of it, whatever its state says: no goal or nudge then
/// (`watch/eval.rs`).
pub(crate) fn waited_for(core: &Core, agent: AgentId) -> bool {
    let Some(s) = super::service(core) else { return false };
    let all: Vec<Arc<Live>> = s.live.lock().values().cloned().collect();
    all.iter().any(|l| l.read(|r| r.owner == agent && !(r.status.state.is_finished() && r.reported)))
}
