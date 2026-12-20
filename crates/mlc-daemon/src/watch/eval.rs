//! The evaluator (docs/specs/autonomy.md §2.1, §2.3, §2.4, §8.1): one `core.bus` loop and a tick.
//!
//! * Events come from the bus: lifecycle edges of `AgentUpserted` (busy → idle starts a 3 s settle; online, offline,
//!   failed; a usage hold is "out of credit"), the agents' messages (output, a `finish_task` post, a long message is
//!   progress), commits on an agent's branch (progress), new permission and plan cards (waiting).
//! * The quick pass (after every event and at its deadlines): settles that are due become `agent_idle`, owed nudges
//!   whose agent is idle go out, the coordinator's digest is sent once its 20 s window closes.
//! * The full pass (every 30 s, [`TICK_MS`]): timetables, silence, cards waiting for the owner, `until`, and
//!   watches paused for the hourly cap.

use super::{
    apply, clip, inner, now, queue_digest, svc, Effect, Inner, CAPPED_WHY, CREDIT_WHY, FAILED_WHY, SERVICES,
};
use crate::core::Core;
use crate::routing::at_name;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::watch::{
    text, AgentEvent, Watch, WatchDo, WatchId, WatchKind, WatchOn, WatchState, WatchTie, IDLE_SETTLE_MS, MAX_NUDGES_PER_HOUR, NO_PROGRESS_PAUSE,
    NO_PROGRESS_TELL, PROGRESS_MESSAGE_CHARS, TICK_MS,
};
use mlc_protocol::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// What the actor posts when `finish_task` succeeds (`mlc-agent` actor; `crate::spawn` reads it too).
const FINISH_PREFIX: &str = "**Task finished.** ";
const HOUR_MS: Millis = 60 * 60_000;

/// What the evaluator knows of one agent.
pub(super) struct Track {
    life: Lifecycle,
    room: Room,
    branch: String,
    name: String,
    /// When it last became busy (a finish post after this makes the idle `finished`).
    busy_since: Millis,
    /// Busy → idle: the moment `agent_idle` is checked (after [`IDLE_SETTLE_MS`]).
    settle_at: Option<Millis>,
    /// Settled idle (no settle pending since the last idle event).
    idle: bool,
    /// The last idle came after a `finish_task` post.
    last_finished: bool,
    finished_ms: Option<Millis>,
    /// Its last output (message, delta), for `agent_silent`.
    output_ms: Millis,
    /// Its last progress (§2.4): a commit with changes, `finish_task`, `goal_done`, a message over 200 characters.
    progress_ms: Option<Millis>,
    held: bool,
    /// It was in error since it was last online: coming online again (often by way of Offline, when the owner turns
    /// it back on) resumes what its failure paused.
    failed: bool,
}

impl Track {
    fn new(info: &AgentInfo, life: Lifecycle, now: Millis) -> Track {
        Track {
            life,
            room: info.room,
            branch: info.branch.clone(),
            name: info.spec.name.clone(),
            busy_since: now,
            settle_at: None,
            idle: life == Lifecycle::OnlineIdle,
            last_finished: false,
            finished_ms: None,
            output_ms: now,
            progress_ms: None,
            held: info.meta.hold.is_some(),
            failed: life == Lifecycle::Error,
        }
    }
}

// ─────────────────────────────── the loop ───────────────────────────────

/// Start the evaluator (event loop and tick). Called once from `Daemon::start`.
pub(crate) fn start(core: &Arc<Core>) {
    let s = svc(core);
    {
        let mut g = inner(core, &s);
        seed(core, &mut g, now(core));
    }
    let mut rx = core.bus.subscribe();
    let core = core.clone();
    tokio::spawn(async move {
        let mut shutdown = core.shutdown_tx.subscribe();
        let mut next_full = now(&core);
        loop {
            let t = now(&core);
            let soon = if t >= next_full {
                next_full = t + TICK_MS;
                pass(&core)
            } else {
                quick(&core)
            };
            let due = soon.map_or(next_full, |s| s.min(next_full));
            let wait = Duration::from_millis(due.saturating_sub(now(&core)).clamp(50, TICK_MS));
            tokio::select! {
                r = rx.recv() => match r {
                    Ok(ev) => on_event(&core, &ev),
                    Err(RecvError::Lagged(_)) => rescan(&core),
                    Err(RecvError::Closed) => break,
                },
                _ = tokio::time::sleep(wait) => {}
                _ = s.wake.notified() => next_full = 0,
                _ = shutdown.wait_for(|v| *v) => break,
            }
        }
        let k = super::key(&core);
        let mut all = SERVICES.lock();
        if all.get(&k).is_some_and(|x| Arc::ptr_eq(x, &s)) {
            all.remove(&k);
        }
    });
}

/// Every agent's lifecycle as it is now (start, and after a `Lagged`), without events.
fn seed(core: &Core, g: &mut Inner, now: Millis) {
    let Ok(agents) = core.list_agents(None) else { return };
    for info in agents {
        let life = core.effective_state(&info).lifecycle();
        let t = g.track.entry(info.id).or_insert_with(|| Track::new(&info, life, now));
        t.life = life;
        t.idle = life == Lifecycle::OnlineIdle;
        t.settle_at = None;
        t.held = info.meta.hold.is_some();
    }
}

fn rescan(core: &Core) {
    let s = svc(core);
    let mut g = inner(core, &s);
    seed(core, &mut g, now(core));
}

fn on_event(core: &Core, ev: &Event) {
    match ev {
        Event::AgentUpserted(info) => upserted(core, info),
        Event::AgentRemoved { id, .. } => super::forget(core, *id),
        Event::MessageCreated(m) => message(core, m),
        Event::MessageDelta { room, .. } => {
            let s = svc(core);
            let now = now(core);
            let mut g = inner(core, &s);
            if let Some(t) = g.track.values_mut().find(|t| t.room == *room) {
                t.output_ms = now;
            }
        }
        Event::MessageFinished { id, room, status, .. } => {
            if let mlc_protocol::MessageStatus::Failed { error } = status
                && let Some(why) = refused_for_good(error)
            {
                turn_refused(core, *room, why);
            } else if matches!(status, mlc_protocol::MessageStatus::Complete) {
                turn_answered(core, *id, *room);
            }
            long_message(core, *id, *room)
        }
        Event::Committed { changeset, .. } if changeset.files_changed > 0 => {
            let s = svc(core);
            let now = now(core);
            let mut g = inner(core, &s);
            if let Some(t) = g.track.values_mut().find(|t| t.branch == changeset.branch) {
                t.progress_ms = Some(now);
            }
        }
        Event::PermissionRequested(p) => waiting(core, Some(p.agent)),
        Event::DecisionChanged(d) if d.state == mlc_protocol::decision::DecisionState::Pending => waiting(core, Some(d.agent)),
        _ => {}
    }
}

fn upserted(core: &Core, info: &AgentInfo) {
    let now = now(core);
    let s = svc(core);
    let mut effects = Vec::new();
    let mut child_of = None;
    {
        let mut g = inner(core, &s);
        let life = info.state.lifecycle();
        let held = info.meta.hold.is_some();
        let fresh = !g.track.contains_key(&info.id);
        let t = g.track.entry(info.id).or_insert_with(|| Track::new(info, Lifecycle::Offline, now));
        t.room = info.room;
        t.branch = info.branch.clone();
        t.name = info.spec.name.clone();
        let (prev, was_held) = (t.life, t.held);
        if fresh {
            t.held = held;
        }
        let mut events = Vec::new();
        let mut resume = Vec::new();
        if prev != life {
            t.life = life;
            match life {
                Lifecycle::Busy => {
                    t.busy_since = now;
                    t.settle_at = None;
                    t.idle = false;
                }
                Lifecycle::OnlineIdle if prev == Lifecycle::Busy => {
                    t.settle_at = Some(now + IDLE_SETTLE_MS);
                    t.idle = false;
                }
                Lifecycle::OnlineIdle => t.idle = true,
                _ => {
                    t.settle_at = None;
                    t.idle = false;
                }
            }
            if life.is_online() {
                t.output_ms = t.output_ms.max(now);
            }
            if prev == Lifecycle::Offline && life.is_online() {
                events.push(AgentEvent::Online);
            }
            if prev.is_online() && life == Lifecycle::Offline {
                events.push(AgentEvent::Offline);
            }
            if life == Lifecycle::Error {
                t.failed = true;
                let why = match &info.state {
                    AgentState::Failed { error } => Some(clip(error, 100)),
                    _ => None,
                };
                events.push(AgentEvent::Failed { why });
            }
            if t.failed && life.is_online() {
                t.failed = false;
                resume.push(FAILED_WHY);
            }
        }
        if !fresh && held != was_held {
            t.held = held;
            if held {
                t.settle_at = None;
                events.push(AgentEvent::OutOfCredit { provider: Some(info.spec.provider.to_string()) });
            } else {
                resume.push(CREDIT_WHY);
            }
        }
        // A worker the coordinator just spawned: it is told about it like an `assign_task` (§8.1).
        if fresh
            && let Some(parent) = info.meta.parent
            && now_ms().saturating_sub(info.created_ms) < 120_000
            && crate::chordinator::marked(core, info.category) == Some(parent)
        {
            child_of = Some(parent);
        }
        for why in resume {
            resume_paused(&mut g, info.id, why, &mut effects);
        }
        for e in events {
            emit(core, &mut g, info.id, &e, now, &mut effects);
        }
    }
    apply(core, effects);
    if let Some(parent) = child_of {
        super::auto_subscribe(core, parent, info, "the task it was spawned with");
    }
}

fn message(core: &Core, m: &Message) {
    let Author::Agent(a) = m.author else { return };
    let now = now(core);
    let s = svc(core);
    let mut effects = Vec::new();
    {
        let mut g = inner(core, &s);
        let Some(t) = g.track.get_mut(&a) else { return };
        t.output_ms = now;
        let text = m.text();
        if m.room == t.room
            && let Some(rest) = text.strip_prefix(FINISH_PREFIX)
        {
            t.finished_ms = Some(now);
            t.progress_ms = Some(now);
            let what = rest.lines().next().map(|l| clip(l, 80)).filter(|l| !l.is_empty());
            emit(core, &mut g, a, &AgentEvent::Finished { what }, now, &mut effects);
        } else if text.chars().count() > PROGRESS_MESSAGE_CHARS || text.starts_with("**Goal met.**") {
            t.progress_ms = Some(now);
        }
    }
    apply(core, effects);
}

/// A streamed message that ended: long enough to count as progress?
/// A failed turn the provider will refuse again however often the agent is nudged (a key, account, credit or access
/// refusal: HTTP 401, 402, 403, 404), named in a short line. Rate limits, timeouts and the rest are not: those pass.
fn refused_for_good(error: &str) -> Option<String> {
    let e = error.trim();
    let refused = ["http 401", "http 402", "http 403", "http 404", "Unauthorized", "out of credits"].iter().any(|k| e.contains(k));
    (refused && !e.contains("rate") && !e.contains("429")).then(|| clip(e, 160))
}

/// The agent's turn was refused for good: the same as the agent failing (`agent_failed`): its goal and check-ins
/// pause instead of nudging into the same refusal, and the coordinator hears why.
fn turn_refused(core: &Core, room: Room, why: String) {
    let s = svc(core);
    let now = now(core);
    let mut effects = Vec::new();
    {
        let mut g = inner(core, &s);
        let Some(agent) = g.track.iter().find(|(_, t)| t.room == room).map(|(a, _)| *a) else { return };
        emit(core, &mut g, agent, &AgentEvent::Failed { why: Some(why) }, now, &mut effects);
    }
    apply(core, effects);
}

/// A turn of the agent's own answered again (the owner changed its model or key, the provider let it through): what a
/// refusal paused picks up again.
fn turn_answered(core: &Core, id: MessageId, room: Room) {
    let s = svc(core);
    let mut effects = Vec::new();
    {
        let mut g = inner(core, &s);
        let Some(agent) = g.track.iter().find(|(_, t)| t.room == room).map(|(a, _)| *a) else { return };
        let Some(m) = core.live_message(id).or_else(|| core.store.get_message(id).ok().flatten()) else { return };
        if m.author != Author::Agent(agent) {
            return;
        }
        resume_paused(&mut g, agent, FAILED_WHY, &mut effects);
    }
    apply(core, effects);
}

fn long_message(core: &Core, id: MessageId, room: Room) {
    let s = svc(core);
    let agent = {
        let g = inner(core, &s);
        g.track.iter().find(|(_, t)| t.room == room).map(|(a, _)| *a)
    };
    let Some(agent) = agent else { return };
    let Some(m) = core.live_message(id).or_else(|| core.store.get_message(id).ok().flatten()) else { return };
    if m.author != Author::Agent(agent) || m.text().chars().count() <= PROGRESS_MESSAGE_CHARS {
        return;
    }
    let now = now(core);
    let mut g = inner(core, &s);
    if let Some(t) = g.track.get_mut(&agent) {
        t.progress_ms = Some(now);
        t.output_ms = now;
    }
}

// ─────────────────────────────── passes ───────────────────────────────

/// Settles, owed nudges and the digest. Answers the next deadline (usage clock), if any.
fn quick(core: &Core) -> Option<Millis> {
    let now = now(core);
    let s = svc(core);
    let mut effects = Vec::new();
    let mut next: Option<Millis> = None;
    let mut soonest = |t: Millis| next = Some(next.map_or(t, |n: Millis| n.min(t)));
    {
        let mut g = inner(core, &s);
        // Busy → idle, settled: `agent_idle`.
        let due: Vec<AgentId> = g.track.iter().filter_map(|(a, t)| t.settle_at.filter(|s| *s <= now).map(|_| *a)).collect();
        for t in g.track.values() {
            if let Some(s) = t.settle_at.filter(|s| *s > now) {
                soonest(s);
            }
        }
        for a in due {
            let Some(t) = g.track.get_mut(&a) else { continue };
            t.settle_at = None;
            if !really_idle(core, a, t.held) {
                continue;
            }
            t.idle = true;
            let finished = t.finished_ms.is_some_and(|f| f >= t.busy_since);
            t.last_finished = finished;
            emit(core, &mut g, a, &AgentEvent::Idle { finished }, now, &mut effects);
        }
        // Owed nudges: their agent is idle and the cooldown is over.
        let owed: Vec<WatchId> = g.owed.iter().copied().collect();
        for id in owed {
            let Some(w) = g.watches.get(&id).cloned() else {
                g.owed.remove(&id);
                continue;
            };
            if !w.state.is_active() {
                g.owed.remove(&id);
                continue;
            }
            if !w.may_fire(now) {
                if let Some(l) = w.last_fired_ms {
                    soonest(l + w.cooldown_ms());
                }
                continue;
            }
            let Some((idle, settling, held, finished)) = g.track.get(&w.agent).map(|t| (t.idle, t.settle_at.is_some(), t.held, t.last_finished || t.finished_ms.is_some_and(|f| f >= t.busy_since))) else { continue };
            if !idle || settling || !really_idle(core, w.agent, held) {
                continue;
            }
            g.owed.remove(&id);
            if w.kind == WatchKind::Goal {
                goal_idle(core, &mut g, id, finished, now, &mut effects);
            } else {
                let text = check_in_text(&w);
                nudge_counted(core, &mut g, id, text, true, now, &mut effects);
            }
        }
        // The coordinator's digest, once its window closed.
        let cats: Vec<CategoryId> = g.digests.iter().filter(|(_, d)| !d.lines.is_empty()).map(|(c, _)| *c).collect();
        for c in cats {
            let d = g.digests.get_mut(&c).expect("listed");
            if d.flush_at <= now {
                let text = text::digest(&super::clock_time(d.since), &d.lines);
                d.lines.clear();
                effects.push(Effect::Digest { category: c, text });
            } else {
                soonest(d.flush_at);
            }
        }
    }
    apply(core, effects);
    next
}

/// The full pass: [`quick`], then timetables, silence, waiting cards, `until` and the hourly cap.
pub(super) fn pass(core: &Core) -> Option<Millis> {
    let now = now(core);
    let s = svc(core);
    let mut effects = Vec::new();
    {
        let mut g = inner(core, &s);
        let ids: Vec<WatchId> = g.watches.keys().copied().collect();
        for id in ids {
            let Some(w) = g.watches.get(&id).cloned() else { continue };
            // `until` ran out.
            if w.state.is_live() && w.until_ms.is_some_and(|u| u <= now) {
                end_watch(core, &mut g, id, text::TIME_RAN_OUT, &mut effects);
                continue;
            }
            // Paused for the hourly cap: resumes when the hour has room again.
            if matches!(&w.state, WatchState::Paused { why } if why == CAPPED_WHY) && sent_last_hour(&mut g, w.agent, now) < MAX_NUDGES_PER_HOUR as usize {
                let ww = g.watches.get_mut(&id).expect("listed");
                ww.state = WatchState::Active;
                effects.push(Effect::Save(ww.clone()));
                continue;
            }
            if !w.state.is_active() {
                continue;
            }
            match &w.on {
                WatchOn::Timetable { .. } => timetable(core, &mut g, &w, now, &mut effects),
                WatchOn::AgentSilent { minutes } => {
                    let Some(t) = g.track.get(&w.agent) else { continue };
                    let gap = Millis::from(*minutes) * 60_000;
                    if t.life.is_online() && now >= t.output_ms + gap && w.last_fired_ms.is_none_or(|l| l < t.output_ms) {
                        let quiet = ((now - t.output_ms) / 60_000) as u32;
                        fire(core, &mut g, id, &AgentEvent::Silent { minutes: quiet }, now, &mut effects);
                    }
                }
                _ => {}
            }
        }
    }
    apply(core, effects);
    waiting(core, None);
    quick(core)
}

/// Is the agent idle right now, with nothing in its mailbox, not held and not quiesced?
fn really_idle(core: &Core, agent: AgentId, held: bool) -> bool {
    if held || crate::quiesce::is_quiesced(core) {
        return false;
    }
    let Some(rt) = core.agent_rt(agent).filter(|rt| rt.handle.is_alive()) else { return false };
    rt.handle.info().state.lifecycle() == Lifecycle::OnlineIdle && !rt.handle.has_pending_input()
}

/// A timetable came due: nudge an idle agent, owe it to a busy one, skip an offline one; then the next time.
fn timetable(core: &Core, g: &mut Inner, w: &Watch, now: Millis, effects: &mut Vec<Effect>) {
    let next = match w.next_ms {
        Some(n) => n,
        None => {
            let n = next_time(w, now);
            if let Some(ww) = g.watches.get_mut(&w.id) {
                ww.next_ms = n;
                effects.push(Effect::Save(ww.clone()));
            }
            return;
        }
    };
    if now < next {
        return;
    }
    if let Some(ww) = g.watches.get_mut(&w.id) {
        ww.next_ms = next_time(ww, now);
    }
    match &w.action {
        WatchDo::Nudge { .. } => {
            let (online, idle) = match g.track.get(&w.agent) {
                Some(t) => (t.life.is_online(), t.idle && t.settle_at.is_none() && really_idle(core, w.agent, t.held)),
                None => (false, false),
            };
            if idle && w.may_fire(now) {
                nudge_counted(core, g, w.id, check_in_text(w), true, now, effects);
            } else if online {
                // Coalesced: at most one waits, for the next idle moment.
                g.owed.insert(w.id);
            }
        }
        _ => {
            let line = format!("@{}: {}", g.track.get(&w.agent).map(|t| t.name.clone()).unwrap_or_default(), w.on.describe());
            tell(g, w.id, line, now, effects);
        }
    }
    if let Some(ww) = g.watches.get(&w.id) {
        effects.push(Effect::Save(ww.clone()));
    }
}

/// The next time a timetable fires after `from` (`None` for events, or a timetable that no longer parses).
pub(super) fn next_time(w: &Watch, from: Millis) -> Option<Millis> {
    use mlc_protocol::when::When;
    let WatchOn::Timetable { when } = &w.on else { return None };
    match mlc_protocol::when::parse_local(when, from).ok()? {
        w @ When::Every(_) => Some(from + (w.every_minutes()?.max(1) as Millis) * 60_000),
        When::Calendar { cron } => mlc_protocol::cron::CronExpr::parse(&cron).ok()?.next_fire_local(from),
        When::Once { at_ms } => (at_ms as Millis > from).then_some(at_ms as Millis),
    }
}

fn check_in_text(w: &Watch) -> String {
    match &w.action {
        WatchDo::Nudge { text: t } => text::check_in(t.as_deref()),
        _ => text::check_in(None),
    }
}

// ─────────────────────────────── waiting for the owner ───────────────────────────────

/// The agent's pending cards, oldest first: `(key, title, created_ms)`.
fn pending_cards(core: &Core, agent: AgentId) -> Vec<(String, String, Millis)> {
    let mut out: Vec<(String, String, Millis)> = Vec::new();
    if let Ok(perms) = core.store.list_pending_permissions(None) {
        for p in perms.into_iter().filter(|p| p.agent == agent) {
            let title = match &p.subject {
                PermissionSubject::Command { command, .. } => format!("`{}`", clip(command, 60)),
                PermissionSubject::WriteOutside { path } => format!("writing {}", path.display()),
                PermissionSubject::Network { host } => format!("network access to {host}"),
                PermissionSubject::Tool { name, .. } => format!("`{name}`"),
            };
            out.push((format!("permission:{}", p.id), title, p.created_ms));
        }
    }
    if let Ok(cards) = crate::plans::list(core, None, Some(agent), true) {
        for d in cards {
            out.push((format!("decision:{}", d.id), d.title(), d.created_ms));
        }
    }
    out.sort_by_key(|c| c.2);
    out
}

/// `agent_waiting_approval{minutes}` for one agent (a card just appeared) or all of them (the tick): each watch fires
/// once per card, when the oldest card it was not told about has waited its minutes.
fn waiting(core: &Core, only: Option<AgentId>) {
    let now = now(core);
    let s = svc(core);
    let mut effects = Vec::new();
    {
        let mut g = inner(core, &s);
        let ids: Vec<WatchId> = g
            .watches
            .values()
            .filter(|w| w.state.is_active() && matches!(w.on, WatchOn::AgentWaitingApproval { .. }) && only.is_none_or(|a| a == w.agent))
            .map(|w| w.id)
            .collect();
        for id in ids {
            let Some(w) = g.watches.get(&id).cloned() else { continue };
            let WatchOn::AgentWaitingApproval { minutes } = w.on else { continue };
            let cards = pending_cards(core, w.agent);
            let Some((key, title, created)) = cards.iter().find(|c| !w.waited_on.contains(&c.0)).cloned() else { continue };
            let waited = now.saturating_sub(created);
            if waited < Millis::from(minutes) * 60_000 || !w.may_fire(now) {
                continue;
            }
            if let Some(ww) = g.watches.get_mut(&id) {
                ww.waited_on.retain(|k| cards.iter().any(|c| &c.0 == k));
                ww.waited_on.push(key);
            }
            let ev = AgentEvent::WaitingApproval { minutes: (waited / 60_000) as u32, card: Some(title) };
            fire(core, &mut g, id, &ev, now, &mut effects);
        }
    }
    apply(core, effects);
}

// ─────────────────────────────── firing ───────────────────────────────

/// An event happened to `agent`: every active watch on it that waits for it fires; failing or running out of credit
/// pauses its goal and check-ins; finishing or failing ends the coordinator's task-tied subscriptions.
fn emit(core: &Core, g: &mut Inner, agent: AgentId, ev: &AgentEvent, now: Millis, effects: &mut Vec<Effect>) {
    let ids: Vec<WatchId> = g.watches.values().filter(|w| w.agent == agent && w.state.is_active() && ev.matches(&w.on)).map(|w| w.id).collect();
    for id in ids {
        fire(core, g, id, ev, now, effects);
    }
    match ev {
        AgentEvent::Idle { .. } => {
            // A timetable that came due while it was busy goes out now (owed, see `quick`).
        }
        AgentEvent::Failed { why } => {
            let why_text = match why {
                Some(w) => format!("it failed ({w})"),
                None => "it failed".to_string(),
            };
            stop(g, agent, FAILED_WHY, &why_text, effects);
            end_tasks(g, agent, effects);
        }
        AgentEvent::OutOfCredit { provider } => {
            let why = text::out_of_credit(provider.as_deref());
            stop(g, agent, CREDIT_WHY, &why, effects);
        }
        AgentEvent::Finished { .. } => end_tasks(g, agent, effects),
        _ => {}
    }
}

/// Fire one watch for an event.
fn fire(core: &Core, g: &mut Inner, id: WatchId, ev: &AgentEvent, now: Millis, effects: &mut Vec<Effect>) {
    let Some(w) = g.watches.get(&id).cloned() else { return };
    if !w.state.is_active() {
        return;
    }
    let name = g.track.get(&w.agent).map(|t| t.name.clone()).or_else(|| core.agent_info(w.agent).ok().map(|i| i.spec.name)).unwrap_or_default();
    match &w.action {
        WatchDo::TellCoordinator { text: note } => {
            let mut line = ev.digest_line(&name);
            if !note.trim().is_empty() {
                line.push_str(&format!(" (your note: {})", clip(note, 120)));
            }
            tell(g, id, line, now, effects);
        }
        WatchDo::NotifyOwner { text: t } => {
            if !w.may_fire(now) {
                return;
            }
            let line = if t.trim().is_empty() { ev.digest_line(&name) } else { format!("{} ({})", t.trim(), ev.digest_line(&name)) };
            mark_fired(g, id, now, effects, &line);
            effects.push(Effect::Owner { agent: w.agent, text: line });
        }
        WatchDo::Nudge { .. } => match ev {
            AgentEvent::Idle { finished } if w.kind == WatchKind::Goal => goal_idle(core, g, id, *finished, now, effects),
            AgentEvent::Idle { .. } => {
                if !pending_cards(core, w.agent).is_empty() {
                    return;
                }
                nudge_counted(core, g, id, check_in_text(&w), true, now, effects);
            }
            // A nudge on another event waits for the agent's next idle moment.
            _ => {
                g.owed.insert(id);
            }
        },
    }
}

/// A subscription fired: its line goes into the coordinator's digest.
fn tell(g: &mut Inner, id: WatchId, line: String, now: Millis, effects: &mut Vec<Effect>) {
    let Some(w) = g.watches.get(&id) else { return };
    if !w.may_fire(now) {
        return;
    }
    let category = w.category;
    queue_digest(g, category, line.clone(), now);
    mark_fired(g, id, now, effects, &format!("told @chordinator: {line}"));
}

fn mark_fired(g: &mut Inner, id: WatchId, now: Millis, effects: &mut Vec<Effect>, what: &str) {
    let Some(w) = g.watches.get_mut(&id) else { return };
    w.fires += 1;
    w.last_fired_ms = Some(now);
    effects.push(Effect::Save(w.clone()));
    effects.push(Effect::Fired { watch: id, agent: w.agent, category: w.category, what: what.to_string() });
}

/// A goal's agent went idle: the waiting text (once per card) while a card waits for the owner, else the goal nudge
/// ("Step done" after a `finish_task`).
fn goal_idle(core: &Core, g: &mut Inner, id: WatchId, finished: bool, now: Millis, effects: &mut Vec<Effect>) {
    let Some(w) = g.watches.get(&id).cloned() else { return };
    let goal = w.goal.clone().unwrap_or_default();
    let cards = pending_cards(core, w.agent);
    if !cards.is_empty() {
        let Some((_, title, _)) = cards.iter().find(|c| !w.waited_on.contains(&c.0)).cloned() else { return };
        if let Some(ww) = g.watches.get_mut(&id) {
            ww.waited_on = cards.iter().map(|c| c.0.clone()).collect();
        }
        nudge_counted(core, g, id, text::waiting(&title, &goal), false, now, effects);
        return;
    }
    let t = if finished { text::step_done(&goal) } else { text::idle(&goal) };
    nudge_counted(core, g, id, t, true, now, effects);
}

/// Nudges sent to the agent in the last hour (older ones dropped).
fn sent_last_hour(g: &mut Inner, agent: AgentId, now: Millis) -> usize {
    let q = g.sent.entry(agent).or_default();
    while q.front().is_some_and(|t| *t + HOUR_MS <= now) {
        q.pop_front();
    }
    q.len()
}

/// Send a nudge for watch `id` within the storm limits (§2.4): the cooldown (else owed), the no-progress count
/// (`stalls`: the coordinator told after 3, paused after 6), the hourly cap per agent.
fn nudge_counted(core: &Core, g: &mut Inner, id: WatchId, text_: String, count_stall: bool, now: Millis, effects: &mut Vec<Effect>) {
    let Some(w) = g.watches.get(&id).cloned() else { return };
    let waiting_text = !count_stall;
    if !waiting_text && !w.may_fire(now) {
        g.owed.insert(id);
        return;
    }
    let name = g.track.get(&w.agent).map(|t| t.name.clone()).or_else(|| core.agent_info(w.agent).ok().map(|i| i.spec.name)).unwrap_or_default();
    let mut stalls = w.stalls;
    if count_stall && w.fires > 0 {
        let progressed = match (w.last_fired_ms, g.track.get(&w.agent).and_then(|t| t.progress_ms)) {
            (Some(l), Some(p)) => p > l,
            _ => false,
        };
        stalls = if progressed { 0 } else { stalls + 1 };
    }
    if stalls >= NO_PROGRESS_PAUSE {
        let ww = g.watches.get_mut(&id).expect("exists");
        ww.stalls = stalls;
        ww.state = WatchState::Paused { why: text::no_progress_why(stalls) };
        effects.push(Effect::Save(ww.clone()));
        effects.push(Effect::Owner { agent: w.agent, text: text::paused_no_progress(&name, stalls) });
        g.owed.remove(&id);
        let what = w.goal.clone().unwrap_or_else(|| "its check-ins".into());
        queue_digest(g, w.category, format!("@{name}'s goal '{}' is paused: no progress after {stalls} nudges", clip(&what, 80)), now);
        return;
    }
    if count_stall && stalls == NO_PROGRESS_TELL && w.stalls != stalls {
        let what = w.goal.clone().unwrap_or_else(|| "its current task".into());
        queue_digest(g, w.category, text::no_progress(&name, stalls, &clip(&what, 80)), now);
    }
    if sent_last_hour(g, w.agent, now) >= MAX_NUDGES_PER_HOUR as usize {
        let mut told = false;
        let ids: Vec<WatchId> = g.watches.values().filter(|x| x.agent == w.agent && x.state.is_active() && matches!(x.action, WatchDo::Nudge { .. })).map(|x| x.id).collect();
        for x in ids {
            let xx = g.watches.get_mut(&x).expect("listed");
            xx.state = WatchState::Paused { why: CAPPED_WHY.into() };
            effects.push(Effect::Save(xx.clone()));
            told = true;
        }
        if told {
            effects.push(Effect::Owner { agent: w.agent, text: text::capped(&name) });
        }
        g.owed.remove(&id);
        return;
    }
    g.sent.entry(w.agent).or_default().push_back(now);
    g.owed.remove(&id);
    let ww = g.watches.get_mut(&id).expect("exists");
    ww.stalls = stalls;
    ww.fires += 1;
    ww.last_fired_ms = Some(now);
    effects.push(Effect::Save(ww.clone()));
    effects.push(Effect::Fired { watch: id, agent: w.agent, category: w.category, what: format!("nudged {}: {}", at_name(&name), clip(&text_, 120)) });
    effects.push(Effect::Nudge { agent: w.agent, text: text_, watch: Some(id) });
}

/// The agent failed or ran out of credit: its goal and check-ins pause (they resume on their own when it can run
/// again), and the owner is told once.
fn stop(g: &mut Inner, agent: AgentId, why_tag: &str, why_text: &str, effects: &mut Vec<Effect>) {
    let ids: Vec<WatchId> =
        g.watches.values().filter(|w| w.agent == agent && w.state.is_active() && matches!(w.kind, WatchKind::Goal | WatchKind::Nudge)).map(|w| w.id).collect();
    if ids.is_empty() {
        return;
    }
    let mut name = String::new();
    for id in ids {
        g.owed.remove(&id);
        let w = g.watches.get_mut(&id).expect("listed");
        w.state = WatchState::Paused { why: format!("{why_tag}: {why_text}") };
        effects.push(Effect::Save(w.clone()));
    }
    if let Some(t) = g.track.get(&agent) {
        name = t.name.clone();
    }
    effects.push(Effect::Owner { agent, text: text::stopped(&name, why_text) });
}

/// Watches paused by [`stop`] for `why_tag` start again.
fn resume_paused(g: &mut Inner, agent: AgentId, why_tag: &str, effects: &mut Vec<Effect>) {
    for w in g.watches.values_mut().filter(|w| w.agent == agent) {
        if matches!(&w.state, WatchState::Paused { why } if why.starts_with(why_tag)) {
            w.state = WatchState::Active;
            effects.push(Effect::Save(w.clone()));
        }
    }
}

/// The agent's task ended (finished or failed): the coordinator's task-tied subscriptions to it end.
fn end_tasks(g: &mut Inner, agent: AgentId, effects: &mut Vec<Effect>) {
    let ids: Vec<WatchId> = g.watches.values().filter(|w| w.agent == agent && matches!(w.tied_to, Some(WatchTie::Task { .. }))).map(|w| w.id).collect();
    for id in ids {
        g.owed.remove(&id);
        if let Some(w) = g.watches.remove(&id) {
            effects.push(Effect::Remove(w));
        }
    }
}

/// `until` passed: the watch ends ("time ran out"); a goal's owner is told and its subscriptions end.
fn end_watch(core: &Core, g: &mut Inner, id: WatchId, why: &str, effects: &mut Vec<Effect>) {
    g.owed.remove(&id);
    let Some(w) = g.watches.get_mut(&id) else { return };
    w.state = WatchState::Ended { why: why.to_string() };
    let w = w.clone();
    effects.push(Effect::Save(w.clone()));
    if w.kind == WatchKind::Goal {
        let name = core.agent_info(w.agent).map(|i| i.spec.name).unwrap_or_default();
        effects.push(Effect::Owner { agent: w.agent, text: text::time_ran_out(&name, w.goal.as_deref().unwrap_or("")) });
        effects.extend(super::end_ties(g, id));
    }
}

/// The coordinator's one-off `nudge_agent`: delivered now, counted in the agent's hourly cap.
pub(super) fn one_off(core: &Core, agent: &AgentInfo, text_: &str) -> Result<String, String> {
    let now = now(core);
    let s = svc(core);
    {
        let mut g = inner(core, &s);
        if sent_last_hour(&mut g, agent.id, now) >= MAX_NUDGES_PER_HOUR as usize {
            return Err(format!("{} already got {MAX_NUDGES_PER_HOUR} nudges this hour; wait, or tell the owner", at_name(&agent.spec.name)));
        }
        g.sent.entry(agent.id).or_default().push_back(now);
    }
    if !core.effective_state(agent).lifecycle().is_online() {
        return Err(format!("{} is offline: bring it online with agent_on first", at_name(&agent.spec.name)));
    }
    if super::nudge(core, agent.id, text_.trim()) {
        Ok(format!("Sent to {}.", at_name(&agent.spec.name)))
    } else {
        Err(format!("{} did not get it (it already had it, or Malachite is pausing for an update); try again shortly", at_name(&agent.spec.name)))
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::refused_for_good;

    #[test]
    fn only_refusals_that_repeat_pause_the_goal() {
        for e in ["http 403: OpenRouter has restricted this account", "http 402: out of credits", "http 404: no endpoint", "Unauthorized: bad key"] {
            assert!(refused_for_good(e).is_some(), "{e}");
        }
        for e in ["rate limited (retry after Some(1000) ms): Google (429)", "stream idle for 120 s", "http 500: upstream", "interrupted"] {
            assert!(refused_for_good(e).is_none(), "{e}");
        }
    }
}
