//! Room for another agent (docs/specs/pragma-engine.md §10): this Mac, the ramp, a provider that does not answer.
//!
//! * [`room`] is asked before every start and before an agent goes on. The agents of a running workflow count against
//!   nothing else ([`works`]): not the online cap, not the limits of spawning.
//! * [`trouble`] reads the error an agent ended with. When it is not the task's fault, the task waits: for the owner
//!   (`pause`), or for the provider ([`Outage`]). [`outage`] has one agent try again when it is time; when that one is
//!   answered the others wait for a place each (`Record::stand`) and go on one after the other, as after a pause.
//! * [`Noted`]: what a task says while its agent waits for something of this daemon.

use super::run::{Mem, Step, Wait};
use super::{Live, Outage, pause, service, statuses};
use crate::core::Core;
use mlc_llm::Backend;
use mlc_protocol::workflow::clip;
use mlc_protocol::workflow::faults::{Trouble, trouble_of};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const GB: u64 = 1 << 30;
/// Agents of all workflows at once.
const ALL: usize = 64;
/// Agents a workflow begins with, and how many more it may have each time ([`crate::SwarmTimes::ramp`]).
const RAMP: usize = 8;
/// After a rate limit so many may always work.
const LEAST: usize = 2;
/// Less free disk than this: nothing starts.
const DISK_LOW: u64 = 15 * GB;
/// With this much one agent may always start.
const DISK_ONE: u64 = 3 * GB;
/// Memory that is left to the owner.
const SPARE: u64 = 3 * GB;
/// Memory of an agent that is a process of its own, and of one mlcd runs.
const CLI_BYTES: u64 = 400 << 20;
const API_BYTES: u64 = 40 << 20;
/// How long what only a reading can change is not asked again.
const READ_AGAIN: Duration = Duration::from_secs(3);
/// How often the agent that tries the provider is looked at (its first words send no event that wakes the loop).
const PROBING: Duration = Duration::from_secs(2);

/// There is no room for another agent now.
pub(super) struct Full {
    /// For people, the middle of a sentence; `None`: the owner's own number is reached.
    pub why: Option<String>,
    /// Ask again after this.
    pub after: Duration,
}

impl Full {
    fn new(why: impl Into<String>, after: Duration) -> Self { Self { why: Some(why.into()), after } }
}

/// `WorkflowStatus::pace`: "18 of 40 at once: this Mac has no memory for more." With nobody at work the wait itself says it.
pub(super) fn pace(working: usize, at_once: usize, full: &Full) -> Option<String> { pace_of(working, at_once, full.why.as_deref()?) }

pub(super) fn pace_of(working: usize, at_once: usize, why: &str) -> Option<String> { (1..at_once).contains(&working).then(|| format!("{working} of {at_once} at once: {}.", why.trim_end_matches('.'))) }

/// How many agents may work by the ramp. In memory: after a restart it begins again.
#[derive(Default)]
pub(super) struct Window {
    /// 0: not begun.
    size: usize,
    /// Since when it is used up.
    full_since: Option<Instant>,
    /// A rate limit: nothing starts until then.
    shut_till: Option<Instant>,
    /// The holds that were seen, by agent.
    holds: HashMap<AgentId, Millis>,
}

impl Window {
    /// Somebody ran into a limit. Several at once are one limit.
    fn limited(&mut self, working: usize, shut: Duration, now: Instant) {
        if self.shut_till.is_none_or(|t| t <= now) {
            self.size = (working / 2).max(LEAST);
        }
        (self.shut_till, self.full_since) = (Some(now + shut), None);
    }

    /// May one more start? Else why not, and for how long at least.
    fn admit(&mut self, working: usize, ramp: Duration, now: Instant) -> Result<(), Full> {
        if self.size == 0 {
            // After a restart as many as came back.
            self.size = working.max(RAMP);
        }
        if let Some(left) = self.shut_till.map(|t| t.saturating_duration_since(now)).filter(|d| !d.is_zero()) {
            return Err(Full::new("its provider limits it, so it goes slower for a while", left));
        }
        if working < self.size {
            self.full_since = None;
            return Ok(());
        }
        let left = ramp.saturating_sub(now.duration_since(*self.full_since.get_or_insert(now)));
        if !left.is_zero() {
            return Err(Full::new("more agents start step by step", left));
        }
        self.size = working + RAMP;
        self.full_since = None;
        Ok(())
    }

    /// Begin again with a few.
    fn restart(&mut self) { (self.size, self.full_since, self.shut_till) = (RAMP, None, None); }
}

/// Agents of any workflow that were let start lately, with the memory they may still take: (the daemon, when, bytes).
static STARTED: Mutex<Vec<(usize, Instant, u64)>> = Mutex::new(Vec::new());

/// The agent is online: it works, or is at rest between two turns.
fn is_on(core: &Core, id: AgentId) -> bool { core.agent_rt(id).is_some_and(|rt| rt.handle.is_alive() && rt.handle.info().state.lifecycle().is_online()) }

/// The agents of a workflow that work at their tasks now.
fn at_work(core: &Core, live: &Live) -> Vec<AgentId> {
    let ids: Vec<AgentId> = live.read(|r| {
        if r.status.state.is_finished() {
            return Vec::new();
        }
        r.status.tasks().filter(|t| r.works(t)).filter_map(|t| r.runs.get(&t.name)).filter(|x| !x.released).map(|x| x.agent).collect()
    });
    ids.into_iter().filter(|id| is_on(core, *id)).collect()
}

fn lives(core: &Core) -> Vec<Arc<Live>> { service(core).map(|s| s.live.lock().values().cloned().collect()).unwrap_or_default() }

/// May one more agent start (or come back) on `provider`? `first`: nothing of this workflow runs.
pub(super) fn room(core: &Core, live: &Live, mem: &mut Mem, provider: &ProviderId, first: bool) -> Result<(), Full> {
    if live.read(|r| r.outage.is_some()) {
        return Err(Full::new(format!("{provider} does not answer"), PROBING));
    }
    let (now, times, mac) = (Instant::now(), &core.cfg.swarm, &core.cfg.mac);
    let cost = if matches!(core.backend(provider), Some(Backend::Agent(_))) { CLI_BYTES } else { API_BYTES };
    let me = std::ptr::from_ref(core) as usize;
    let started = || STARTED.lock().push((me, now, cost));
    let disk = mac.disk_free(&core.cfg.data_dir);
    let disk_full = |free: u64| Full::new(format!("only {} GB of the disk are free", free / GB), READ_AGAIN);
    if first {
        if let Some(free) = disk.filter(|d| *d < DISK_ONE) {
            return Err(disk_full(free));
        }
        started();
        return Ok(());
    }

    if lives(core).iter().map(|l| at_work(core, l).len()).sum::<usize>() >= ALL {
        return Err(Full::new(format!("{ALL} agents of workflows work already"), READ_AGAIN));
    }

    let mine = at_work(core, live);
    let mut limited = false;
    for id in &mine {
        // (One at its cap of dollars has no time to go on, and a connection that broke off has a note: neither is a limit.)
        if let Some(h) = core.agent_info(*id).ok().and_then(|i| i.meta.hold).filter(|h| h.until_ms.is_some() && h.note.is_none()) {
            limited |= mem.room.holds.insert(*id, h.since_ms) != Some(h.since_ms) && h.since_ms >= mem.since;
        }
    }
    if limited {
        mem.room.limited(mine.len(), times.limited, now);
    }
    mem.room.admit(mine.len(), times.ramp, now)?;

    if let Some(free) = disk.filter(|d| *d < DISK_LOW) {
        return Err(disk_full(free));
    }
    if let Some(m) = mac.memory() {
        let coming: u64 = {
            let mut all = STARTED.lock();
            all.retain(|(c, at, _)| *c != me || now.duration_since(*at) < times.settling);
            all.iter().filter(|(c, ..)| *c == me).map(|(.., b)| b).sum()
        };
        if m.pressed || m.free < SPARE + cost + coming {
            return Err(Full::new("this Mac has no memory for more", READ_AGAIN));
        }
    }
    started();
    Ok(())
}

// ───────────────────────────────── whose agents these are ─────────────────────────────────

/// Does this agent work for a workflow that has not let it go? Then the workflow's own limits are its limits, and
/// nobody else counts it, turns it off or tells it to go on.
pub(crate) fn employs(core: &Core, agent: AgentId) -> bool { lives(core).iter().any(|l| l.read(|r| r.runs.values().any(|x| x.agent == agent && !x.released))) }

/// [`employs`], also for one that was just made and is not in its workflow's record yet.
pub(crate) fn works(core: &Core, info: &AgentInfo) -> bool {
    let Some(role) = &info.meta.workflow else { return employs(core, info.id) };
    super::live(core, &role.id).is_some_and(|l| {
        l.read(|r| match r.runs.values().chain(r.past.iter().map(|(_, x)| x)).find(|x| x.agent == info.id) {
            Some(x) => !x.released,
            None => !r.status.state.is_finished(),
        })
    })
}

/// The stored workflows that have not ended: before [`super::find`] nobody else knows them.
pub(crate) fn unfinished(core: &Core) -> HashSet<WorkflowId> { statuses(core, None).into_iter().filter(|s| !s.state.is_finished()).map(|s| s.id).collect() }

/// The task of an agent says `note` as long as this lives.
pub(crate) struct Noted {
    core: Arc<Core>,
    at: Option<(Arc<Live>, String)>,
    agent: AgentId,
    note: &'static str,
    before: Option<String>,
}

impl Noted {
    pub(crate) fn new(core: &Arc<Core>, agent: AgentId, note: &'static str) -> Self {
        let find = |l: &Live| l.read(|r| r.runs.iter().find(|(_, x)| x.agent == agent && !x.released).map(|(t, _)| t.clone()));
        let at = lives(core).into_iter().find_map(|l| find(&l).map(|t| (l, t)));
        let before = at.as_ref().and_then(|(l, task)| l.change(core, |r| r.status.task_mut(task).and_then(|t| t.note.replace(note.to_string()))));
        Self { core: core.clone(), at, agent, note, before }
    }
}

impl Drop for Noted {
    fn drop(&mut self) {
        let Some((live, task)) = &self.at else { return };
        let before = self.before.take();
        live.change(&self.core, |r| {
            let mine = r.runs.get(task).is_some_and(|x| x.agent == self.agent);
            if let Some(t) = r.status.task_mut(task).filter(|t| t.note.as_deref() == Some(self.note)) {
                t.note = before.filter(|_| mine);
            }
        });
    }
}

// ───────────────────────────────── a provider that does not answer ─────────────────────────────────

/// The agent of `task` ended with `error`. True: that is not the task's fault, and no try is used up; who watches it
/// leaves it as it is, and brings it back when its task is in `Mem::restart`. (Asked at every look: the same error
/// changes nothing twice.)
pub(super) fn trouble(core: &Core, live: &Live, mem: &mut Mem, task: &str, error: &str) -> bool {
    let error = clip(error.trim(), 300);
    match trouble_of(&error) {
        Trouble::Work => false,
        // Whoever resumes the workflow has set it right: then the agent goes on like those the pause cut.
        Trouble::Setup => {
            let provider = live.read(|r| r.provider.clone());
            tracing::warn!("workflow {}: {provider} refuses the agent of task {task}", live.id);
            pause::pause(core, live, PausedBy::Setup, &format!("{provider} refuses its agents ({}). Set the key, the sign-in or the account right, then resume it.", error.trim_end_matches('.')));
            true
        }
        Trouble::Provider => {
            let next = |tries: u32| now_ms() + (core.cfg.swarm.probe_after_ms)(tries);
            let new = live.change(core, |r| match &mut r.outage {
                None => {
                    r.outage = Some(Outage { error, since_ms: now_ms(), tries: 0, next_ms: next(0), probe: None });
                    true
                }
                Some(o) => {
                    // The one that tried: not yet.
                    if o.probe.as_deref() == Some(task) {
                        let tries = o.tries.saturating_add(1);
                        (o.error, o.tries, o.next_ms, o.probe) = (error, tries, next(tries), None);
                    }
                    false
                }
            });
            if new {
                tracing::warn!("workflow {}: its provider does not answer (seen by the agent of task {task})", live.id);
                mem.room.restart();
            }
            true
        }
    }
}

/// What the agent that tries the provider came to.
enum Probe {
    Open,
    Answered,
    Failed,
    /// It cannot tell any more (its task was ended).
    Gone,
}

fn probed(core: &Core, live: &Live, mem: &Mem, task: &str, since: Millis) -> Probe {
    let found = live.read(|r| {
        let (t, x) = (r.status.task(task)?, r.runs.get(task)?);
        // It gave its place back before it knew (a pause, a restart).
        let stands = t.queued && !x.helped.is_owed();
        (!stands).then(|| (t.clone(), x.agent, r.works(t)))
    });
    let Some((t, agent, works)) = found else { return Probe::Gone };
    if matches!(t.state, TaskState::Done { .. }) || (t.state == TaskState::Running && !works) {
        return Probe::Answered;
    }
    let Some(info) = core.agent_info(agent).ok().filter(|_| t.state == TaskState::Running) else { return Probe::Gone };
    // It is not back yet.
    if mem.restart.contains(task) {
        return Probe::Open;
    }
    // A chat agent waits for itself when its provider breaks off.
    if info.meta.hold.as_ref().is_some_and(|h| h.since_ms >= since) {
        return Probe::Failed;
    }
    match core.effective_state(&info) {
        AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. } => return Probe::Answered,
        // The provider's error is read by `trouble`, when its watcher asks. Another one was an answer.
        AgentState::Failed { error } => return if trouble_of(&error) == Trouble::Work { Probe::Answered } else { Probe::Open },
        _ => {}
    }
    let said = |m: &Message| {
        m.author == Author::Agent(agent)
            && m.created_ms >= since
            && !matches!(m.status, MessageStatus::Failed { .. })
            && m.parts.iter().any(|p| match p {
                Part::Text { text } => !text.trim().is_empty(),
                Part::ToolCall { .. } => true,
                _ => false,
            })
    };
    if core.history(info.room, None, 10).is_ok_and(|all| all.iter().any(said)) { Probe::Answered } else { Probe::Open }
}

/// Tasks whose agents stand still because their provider does not answer: those that have a place, or (`queued`) wait for one.
fn cut_off(core: &Core, live: &Live, queued: bool) -> Vec<String> {
    let runs: Vec<(String, AgentId)> = live.read(|r| {
        let stands = r.status.tasks().filter(|t| if queued { t.queued } else { r.works(t) });
        stands.filter_map(|t| Some((t.name.clone(), r.runs.get(&t.name)?.agent))).collect()
    });
    let failed = |a: AgentId| core.agent_info(a).is_ok_and(|i| matches!(core.effective_state(&i), AgentState::Failed { error } if trouble_of(&error) == Trouble::Provider));
    runs.into_iter().filter(|(_, a)| failed(*a)).map(|(t, _)| t).collect()
}

/// A provider that did not answer: one agent tries again when it is time. Called after the agents were looked at.
pub(super) async fn outage(core: &Arc<Core>, live: &Live, mem: &mut Mem) -> Step {
    let Some(o) = live.read(|r| r.outage.clone()) else { return Step::Idle };
    let now = now_ms();
    let next = |tries: u32| now + (core.cfg.swarm.probe_after_ms)(tries);
    let set = |f: &dyn Fn(&mut Outage)| live.change(core, |r| r.outage.as_mut().map(f)).map_or(Step::Idle, |()| Step::Changed);
    if let Some(task) = &o.probe {
        // While one tries, `next_ms` is when it began.
        return match probed(core, live, mem, task, o.next_ms) {
            Probe::Open => {
                mem.waits.extend(waits(live, None));
                Step::Soon(PROBING)
            }
            Probe::Answered => over(core, live, mem),
            Probe::Failed => set(&|x| (x.tries, x.next_ms, x.probe) = (o.tries.saturating_add(1), next(o.tries.saturating_add(1)), None)),
            Probe::Gone => set(&|x| x.probe = None),
        };
    }
    let left = o.next_ms.saturating_sub(now);
    if left > 0 {
        mem.waits.extend(waits(live, None));
        return Step::Soon(Duration::from_millis(left));
    }
    // One that has a place already; after a restart nobody has.
    let task = cut_off(core, live, false).into_iter().next().or_else(|| cut_off(core, live, true).into_iter().next());
    // Nobody is left who was cut off: the next start tells.
    let Some(task) = task else { return over(core, live, mem) };
    let most = crate::pragma::max_parallel(core);
    let room = live.change(core, |r| {
        let room = !r.task(&task).is_some_and(|t| t.queued) || r.working() < r.at_once(most);
        if room {
            r.give_place(&task);
        }
        room
    });
    // Others work, and may be about to hear from it.
    if !room {
        mem.waits.extend(waits(live, None));
        return Step::Soon(PROBING);
    }
    tracing::info!("workflow {}: the agent of task {task} tries the provider again (try {})", live.id, o.tries + 1);
    mem.restart.insert(task.clone());
    set(&|x| (x.probe, x.next_ms) = (Some(task.clone()), now))
}

/// It answers: everybody goes on when there is a place, one after the other, and more start as at the beginning.
fn over(core: &Core, live: &Live, mem: &mut Mem) -> Step {
    let back = cut_off(core, live, false);
    tracing::info!("workflow {}: its provider answers again; {} more agents go on", live.id, back.len());
    live.change(core, |r| {
        r.outage = None;
        for t in &back {
            r.stand(t);
        }
    });
    mem.room.restart();
    Step::Changed
}

/// What `agent` (or the whole workflow) waits for while the provider does not answer; `None`: it answers.
pub(super) fn waits(live: &Live, agent: Option<AgentId>) -> Option<Wait> {
    let (provider, error) = live.read(|r| r.outage.as_ref().map(|o| (r.provider.to_string(), clip(&o.error, 160))))?;
    Some(Wait { kind: WaitKind::Provider, text: format!("{provider} does not answer ({}). It is tried again by itself.", error.trim_end_matches('.')), agent, merge: None, account: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAMP_TIME: Duration = Duration::from_secs(10);
    const SHUT: Duration = Duration::from_secs(30);

    /// As many as start at `now`, one after the other.
    fn fill(w: &mut Window, mut working: usize, most: usize, now: Instant) -> usize {
        while working < most && w.admit(working, RAMP_TIME, now).is_ok() {
            working += 1;
        }
        working
    }

    #[test]
    fn eight_more_every_ten_seconds() {
        let (mut w, t0) = (Window::default(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(fill(&mut w, 0, 40, at(0)), 8);
        assert_eq!(fill(&mut w, 8, 40, at(9)), 8);
        let left = w.admit(8, RAMP_TIME, at(9)).expect_err("full");
        assert_eq!((left.after, left.why.as_deref()), (Duration::from_secs(1), Some("more agents start step by step")));
        assert_eq!(fill(&mut w, 8, 40, at(10)), 16);
        assert_eq!(fill(&mut w, 16, 40, at(20)), 24);
        // Some ended: their places are taken at once.
        assert_eq!(fill(&mut w, 20, 40, at(21)), 24);
        assert_eq!(fill(&mut w, 24, 26, at(31)), 26);
    }

    #[test]
    fn a_rate_limit_halves_it_once_and_shuts_it_for_a_while() {
        let (mut w, t0) = (Window::default(), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(fill(&mut w, 0, 40, at(0)), 8);
        w.limited(8, SHUT, at(1));
        // The other seven hit the same limit a moment later.
        w.limited(8, SHUT, at(2));
        assert_eq!(w.size, 4);
        assert_eq!(fill(&mut w, 1, 40, at(31)), 1, "nothing starts for 30 s after the last one");
        assert_eq!(fill(&mut w, 1, 40, at(32)), 4);
        assert_eq!(fill(&mut w, 4, 40, at(42)), 12);
        w.limited(3, SHUT, at(43));
        assert_eq!(w.size, LEAST);
    }

    #[test]
    fn after_a_restart_as_many_as_came_back() {
        let (mut w, t0) = (Window::default(), Instant::now());
        assert!(w.admit(30, RAMP_TIME, t0).is_err());
        assert_eq!(fill(&mut w, 28, 40, t0), 30);
    }

    #[test]
    fn the_pace_is_said_only_when_something_holds_it_back() {
        let full = Full::new("this Mac has no memory for more", READ_AGAIN);
        assert_eq!(pace(18, 40, &full).as_deref(), Some("18 of 40 at once: this Mac has no memory for more."));
        assert_eq!(pace(40, 40, &full), None);
        assert_eq!(pace(3, 40, &Full { why: None, after: READ_AGAIN }), None);
    }
}
