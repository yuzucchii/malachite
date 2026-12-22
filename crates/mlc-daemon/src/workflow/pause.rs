//! A workflow that stands still (docs/specs/pragma-engine.md §8): paused by the owner, by what it cost, by a key or sign-in
//! that does not work, or by a full disk. It costs nothing meanwhile, survives a restart and never runs out.
//!
//! * [`pause`] writes it down and cuts every turn of its agents; [`hold`] (the first thing of a look) keeps it so: a turn that
//!   the engine had just begun, or that a queued message of the engine begins, is cut too. An agent the owner writes to
//!   meanwhile answers him.
//! * [`resume`] ends it. The agents that were cut (`Record::cut`) go on one after the other ([`go_on`]).
//! * [`check`] adds up what the agents used and looks at the disk.

use super::hands::has_cards;
use super::run::{BRIEF, CANCELLED, Mem, SAFETY, Step};
use super::{Live, Record, conflict, room};
use crate::core::{Core, RpcResult};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::pragma::{MAX_MAX_PARALLEL, MIN_MAX_PARALLEL};
use mlc_protocol::usage::format_usd;
use mlc_protocol::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const GB: u64 = 1 << 30;
/// Less free than this: it pauses. More than [`DISK_ROOM`]: it goes on by itself.
const DISK_FULL: u64 = 5 * GB;
const DISK_ROOM: u64 = 10 * GB;
/// What the agents used is added up at most this often.
const ADD_UP: Duration = Duration::from_secs(2);

/// What one agent has used.
#[derive(Clone, Copy, Default)]
struct Used {
    tokens: u64,
    micro_usd: u64,
    estimated: bool,
    /// Read after its agent was turned off: it does not change any more.
    last: bool,
}

/// What this process knows of a workflow's money and of the way out of a pause.
#[derive(Default)]
pub(super) struct Mind {
    added_up: Option<Instant>,
    used: HashMap<AgentId, Used>,
    /// What agents used that are gone since before this process: in the stored sum, and nowhere else.
    lost: Option<Used>,
    /// When the next agent that was cut goes on.
    next: Option<Instant>,
}

// ───────────────────────────────── standing still ─────────────────────────────────

/// The workflow stands still from now on. `why`: one sentence for people. The owner's own pause takes the place of another
/// one (it does not end by itself), nothing takes the place of the owner's.
pub(super) fn pause(core: &Core, live: &Live, by: PausedBy, why: &str) {
    let new = live.change(core, |r| {
        let old = r.status.paused.as_ref().map(|p| p.by);
        if r.cancelling || r.status.state.is_finished() || old == Some(by) || old == Some(PausedBy::Owner) {
            return false;
        }
        let since_ms = now_ms();
        r.status.paused = Some(WorkflowPause { by, why: why.to_string(), since_ms });
        r.status.waiting = Some(WorkflowWait { kind: WaitKind::Paused, text: why.to_string(), merge: None, agent: None, since_ms });
        r.status.pace = None;
        true
    });
    if new {
        tracing::info!("workflow {} is paused ({by:?})", live.id);
        cut(core, live, |_, _| true);
        live.wake.notify_one();
    }
}

/// Cut the turns of the agents that work, and remember whose: they go on where they stopped. `which`: the agent's run, and
/// the message its turn answers.
fn cut(core: &Core, live: &Live, which: impl Fn(&super::Run, Option<MessageId>) -> bool) -> Vec<AgentId> {
    let at_work: Vec<(String, AgentId)> = live.read(|r| {
        let runs = r.runs.iter().filter(|(t, _)| r.status.task(t).is_some_and(|t| t.state == TaskState::Running));
        runs.filter(|(_, x)| core.agent_rt(x.agent).is_some_and(|rt| rt.handle.is_alive() && !rt.handle.at_rest() && which(x, rt.handle.current_input()))).map(|(t, x)| (t.clone(), x.agent)).collect()
    });
    if at_work.is_empty() {
        return Vec::new();
    }
    live.change(core, |r| {
        for (t, _) in &at_work {
            if !r.cut.contains(t) {
                r.cut.push(t.clone());
            }
        }
    });
    for rt in at_work.iter().filter_map(|(_, a)| core.agent_rt(*a)) {
        rt.handle.cancel();
    }
    at_work.into_iter().map(|(_, a)| a).collect()
}

/// It is paused: every turn is cut and nothing starts. `Some`: look again after this.
pub(super) async fn hold(core: &Arc<Core>, live: &Live) -> Option<Duration> {
    let p = live.read(|r| r.status.paused.clone())?;
    if p.by == PausedBy::Disk && core.cfg.mac.disk_free(&core.cfg.data_dir).is_none_or(|free| free > DISK_ROOM) {
        tracing::info!("workflow {}: there is room on the disk again", live.id);
        end(core, live);
        return None;
    }
    // The look that ran when the pause came may have written what it saw over it.
    if live.read(|r| r.status.waiting.as_ref().is_none_or(|w| w.kind != WaitKind::Paused)) {
        live.change(core, |r| {
            r.status.waiting = r.status.paused.as_ref().map(|p| WorkflowWait { kind: WaitKind::Paused, text: p.why.clone(), merge: None, agent: None, since_ms: p.since_ms });
            r.status.pace = None;
        });
    }
    // What the engine had begun when the pause came, or what waited in a mailbox: cut as well.
    let cut = cut(core, live, |x, input| input.is_some_and(|m| m == x.message || Some(m) == x.after));
    // One that waits for a permission ends its turn on the cancel. Its question goes away: it asks again when it goes on.
    let asks = |a: &AgentId| core.agent_rt(*a).is_some_and(|rt| matches!(rt.handle.info().state, AgentState::AwaitingPermission { .. }));
    let stopped: Vec<AgentId> = live.read(|r| r.cut.iter().filter_map(|t| r.runs.get(t)).map(|x| x.agent).collect());
    let till = Instant::now() + CANCELLED;
    while stopped.iter().any(asks) && Instant::now() < till {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for info in stopped.iter().filter(|a| asks(a)).filter_map(|a| core.agent_info(*a).ok()).filter(|i| has_cards(core, i)) {
        core.deny_pending_of(info.category, &[info.id], "the workflow is paused");
    }
    Some(if cut.is_empty() { SAFETY } else { BRIEF })
}

fn end(core: &Core, live: &Live) {
    room::set_right(core, live);
    live.change(core, |r| {
        r.status.paused = None;
        if r.status.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Paused) {
            r.status.waiting = None;
        }
    });
    live.wake.notify_one();
}

/// The agents a pause has cut go on, one after the other and only while there is room: [`super::hands::watch`] tells one
/// that is in `Mem::restart` to go on, like one that a stop of mlcd has cut.
pub(super) fn go_on(core: &Core, live: &Live, mem: &mut Mem) -> Step {
    let Some(first) = live.read(|r| r.cut.first().cloned()) else { return Step::Idle };
    let agent = live.read(|r| r.status.task(&first).filter(|t| t.state == TaskState::Running).and_then(|_| r.runs.get(&first)).filter(|x| !x.released).map(|x| x.agent));
    let Some(agent) = agent else {
        live.change(core, |r| r.cut.retain(|t| *t != first));
        return Step::Changed;
    };
    if let Some(left) = mem.pause.next.map(|n| n.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero()) {
        return Step::Soon(left);
    }
    // Its turn is still ending.
    if core.agent_rt(agent).is_some_and(|rt| rt.handle.is_alive() && !rt.handle.at_rest()) {
        let busy = core.agent_rt(agent).is_some_and(|rt| rt.handle.info().state.lifecycle() == Lifecycle::Busy);
        // The owner wrote to it during the pause: it works, and is told nothing.
        if busy && mem.pause.next.is_some() {
            live.change(core, |r| r.cut.retain(|t| *t != first));
            return Step::Changed;
        }
        return Step::Soon(BRIEF);
    }
    let (provider, alone) = live.read(|r| (r.provider.clone(), !r.runs.values().any(|x| core.agent_rt(x.agent).is_some_and(|rt| rt.handle.info().state.lifecycle() == Lifecycle::Busy))));
    if let Err(full) = room::room(core, live, mem, &provider, alone) {
        mem.full = true;
        return Step::Soon(full.after);
    }
    mem.pause.next = Some(Instant::now() + core.cfg.swarm.apart);
    mem.restart.insert(first.clone());
    mem.idle.remove(&agent);
    live.change(core, |r| r.cut.retain(|t| *t != first));
    Step::Changed
}

// ───────────────────────────────── money and disk ─────────────────────────────────

/// Does it have to pause for what it cost, or for the disk?
pub(super) fn check(core: &Core, live: &Live, mem: &mut Mem) -> Step {
    if let Some(free) = core.cfg.mac.disk_free(&core.cfg.data_dir).filter(|f| *f < DISK_FULL) {
        pause(core, live, PausedBy::Disk, &format!("Only {} GB of the disk are free. It goes on by itself when there are more than {}.", free / GB, DISK_ROOM / GB));
        return Step::Changed;
    }
    if let Some(left) = mem.pause.added_up.map(|at| ADD_UP.saturating_sub(at.elapsed())).filter(|l| !l.is_zero()) {
        return Step::Soon(left);
    }
    add_up(core, live, &mut mem.pause);
    let (spent, budget) = live.read(|r| (r.status.spend.micro_usd, r.status.budget_micro_usd));
    match budget {
        Some(b) if spent >= b => {
            pause(core, live, PausedBy::Budget, &format!("It has cost {}, and it may cost {}.", format_usd(spent), format_usd(b)));
            Step::Changed
        }
        _ => Step::Idle,
    }
}

/// What all agents of the workflow have used, replaced ones too. It never goes down: an agent that is removed has cost what
/// it has cost.
pub(super) fn add_up(core: &Core, live: &Live, mind: &mut Mind) {
    mind.added_up = Some(Instant::now());
    let agents: Vec<(String, AgentId, bool)> = live.read(|r| r.runs.iter().map(|(t, x)| (t.clone(), x.agent, x.released)).chain(r.past.iter().map(|(t, x)| (t.clone(), x.agent, true))).collect());
    let (mut all, mut by_task) = (Used::default(), BTreeMap::<String, u64>::new());
    for (task, agent, over) in agents {
        // One that was turned off uses nothing more.
        if !mind.used.get(&agent).is_some_and(|u| u.last)
            && let Ok(i) = core.agent_info(agent)
        {
            let s = i.meta.spend;
            mind.used.insert(agent, Used { tokens: i.input_tokens.saturating_add(i.output_tokens), micro_usd: s.micro_usd, estimated: s.estimated, last: over });
        }
        let u = mind.used.get(&agent).copied().unwrap_or_default();
        all = Used { tokens: all.tokens.saturating_add(u.tokens), micro_usd: all.micro_usd.saturating_add(u.micro_usd), estimated: all.estimated | u.estimated, last: false };
        *by_task.entry(task).or_default() += u.tokens;
    }
    let differs = |r: &Record, lost: Used| {
        let s = &r.status.spend;
        s.tokens < all.tokens + lost.tokens || s.micro_usd < all.micro_usd + lost.micro_usd || s.estimated != (all.estimated | lost.estimated)
    };
    let lost = *mind.lost.get_or_insert_with(|| {
        let s = live.read(|r| r.status.spend);
        Used { tokens: s.tokens.saturating_sub(all.tokens), micro_usd: s.micro_usd.saturating_sub(all.micro_usd), estimated: s.estimated, last: true }
    });
    if !live.read(|r| differs(r, lost)) {
        return;
    }
    live.change(core, |r| {
        let s = &mut r.status.spend;
        s.tokens = s.tokens.max(all.tokens + lost.tokens);
        s.micro_usd = s.micro_usd.max(all.micro_usd + lost.micro_usd);
        s.estimated |= all.estimated;
        for t in r.status.phases.iter_mut().flat_map(|p| &mut p.tasks) {
            if let Some(n) = by_task.get(&t.name) {
                t.tokens = t.tokens.max(*n);
            }
        }
    });
}

// ───────────────────────────────── the owner ─────────────────────────────────

/// What the owner does with a running workflow. (`Decide` goes through `super::steer`.)
pub(crate) fn act(core: &Core, live: &Live, action: WorkflowAction) -> RpcResult<()> {
    let (name, ended, stopping) = live.read(|r| (r.status.name.clone(), r.status.state.is_finished(), r.cancelling));
    if ended || stopping {
        return Err(conflict(format!("workflow `{name}` ({}) {}", live.id, if ended { "has already ended" } else { "is being stopped" })));
    }
    match action {
        WorkflowAction::Pause => {
            pause(core, live, PausedBy::Owner, "You paused it.");
            Ok(())
        }
        WorkflowAction::Resume => resume(core, live),
        WorkflowAction::Limits { max_parallel, budget_micro_usd } => limits(core, live, max_parallel, budget_micro_usd),
        WorkflowAction::Decide { .. } => Err(RpcError::internal("a decision goes through the plan")),
    }
}

fn resume(core: &Core, live: &Live) -> RpcResult<()> {
    let (paused, spent, budget) = live.read(|r| (r.status.paused.is_some(), r.status.spend.micro_usd, r.status.budget_micro_usd));
    if !paused {
        return Ok(());
    }
    if let Some(b) = budget.filter(|b| spent >= *b) {
        return Err(conflict(format!("it has cost {} and may cost {}: raise its budget or take the limit away, then it goes on", format_usd(spent), format_usd(b))));
    }
    if let Some(free) = core.cfg.mac.disk_free(&core.cfg.data_dir).filter(|f| *f < DISK_FULL) {
        return Err(conflict(format!("only {} GB of the disk are free, and builds fill it fast: make room first (it goes on by itself above {})", free / GB, DISK_ROOM / GB)));
    }
    tracing::info!("workflow {} goes on after its pause", live.id);
    end(core, live);
    Ok(())
}

fn limits(core: &Core, live: &Live, at_once: Option<u8>, budget: Option<Option<u64>>) -> RpcResult<()> {
    if let Some(n) = at_once.filter(|n| !(MIN_MAX_PARALLEL..=MAX_MAX_PARALLEL).contains(n)) {
        return Err(RpcError::bad_request(format!("{n} agents at once: give a number from {MIN_MAX_PARALLEL} to {MAX_MAX_PARALLEL}")));
    }
    let spent = live.read(|r| r.status.spend.micro_usd);
    if let Some(Some(b)) = budget
        && b <= spent
    {
        return Err(RpcError::bad_request(if b == 0 { "a budget is an amount above 0 (or none: no limit)".to_string() } else { format!("it has already cost {}: give a budget above that, or none", format_usd(spent)) }));
    }
    live.change(core, |r| {
        if let Some(n) = at_once {
            r.at_once = Some(n);
            r.status.max_parallel = Some(n);
        }
        if let Some(b) = budget {
            r.status.budget_micro_usd = b;
        }
    });
    if budget.is_some() && live.read(|r| r.status.paused.as_ref().is_some_and(|p| p.by == PausedBy::Budget)) {
        return resume(core, live);
    }
    live.wake.notify_one();
    Ok(())
}
