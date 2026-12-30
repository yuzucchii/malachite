//! Watches, goals, nudges and the coordinator's subscriptions (docs/specs/autonomy.md §2-§3, §8.1).
//!
//! * **One mechanism.** A goal (`/goal`), a timed check-in (`/nudge`), the owner's custom watches and the coordinator's
//!   subscriptions are all a [`Watch`]: *when this happens to that agent, do this*. They are stored as the settings
//!   `watch.<id>` (JSON) and loaded at the first use; nothing runs in sub-zero.
//! * **The evaluator** ([`eval`]) is one `core.signals` loop plus a tick: it computes the agent events of §2.1 and §8.1
//!   (idle after a 3 s settle, silent, waiting for the owner, failed, out of credit, online, offline, finished) and
//!   fires the matching watches within the storm limits of §2.4. Its clock is the usage clock (`crate::usage::now`),
//!   so the tests move it the same way.
//! * **Nudges cost no tokens.** A nudge is a daemon template ([`mlc_protocol::watch::text`]) posted in the agent's room
//!   as @chordinator and delivered with [`Core::deliver`] (quiesce, holds and dispatch claims apply). The coordinator
//!   LLM is woken only by its subscriptions, merged into one digest message per 20 s ([`DIGEST_WINDOW_MS`]).
//! * **Automatic subscriptions** (§8.1): when the coordinator hands work out (`assign_task`, a child it spawned,
//!   `goal_set`) it is told when that agent finishes, fails, runs out of credit or waits 10 minutes for the owner,
//!   until the task or goal ends ([`auto_subscribe`]).

mod eval;

use crate::core::{Core, RpcResult};
use crate::routing::at_name;
use mlc_agent::{AgentCtx, CoordinatorAction};
use mlc_protocol::watch::{
    self as w, auto_subscriptions, setting_key, subscription_line, text, Watch, WatchDo, WatchId, WatchKind, WatchOn, WatchState, WatchTie,
    DIGEST_WINDOW_MS, MAX_ACTIVE_PER_CATEGORY, MIN_NUDGE_MINUTES, NEXT_ID_KEY, SETTING_PREFIX,
};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};

pub(crate) use eval::start;

// ─────────────────────────────── state ───────────────────────────────

/// Why a watch is paused, as stored in [`WatchState::Paused`]. The first three end on their own.
pub(crate) const CAPPED_WHY: &str = "20 nudges this hour";
const CREDIT_WHY: &str = "out of credit";
const FAILED_WHY: &str = "the agent failed";
const OWNER_PAUSED_WHY: &str = "paused by the owner";

/// The service of one daemon (tests run several in one process: one per `Core`).
#[derive(Default)]
pub(crate) struct Svc {
    inner: Mutex<Inner>,
    wake: tokio::sync::Notify,
}

#[derive(Default)]
struct Inner {
    loaded: bool,
    watches: BTreeMap<WatchId, Watch>,
    /// What the evaluator knows of each agent.
    track: HashMap<AgentId, eval::Track>,
    /// Nudges sent to each agent in the last hour (all watches together, §2.4).
    sent: HashMap<AgentId, VecDeque<Millis>>,
    /// Watches that came due while their agent was busy or cooling down: fired at its next idle moment (one each).
    owed: HashSet<WatchId>,
    /// The coordinator's events waiting for the digest, per project.
    digests: HashMap<CategoryId, Digest>,
}

#[derive(Default)]
struct Digest {
    since: Millis,
    flush_at: Millis,
    lines: Vec<String>,
}

static SERVICES: LazyLock<Mutex<HashMap<usize, Arc<Svc>>>> = LazyLock::new(Default::default);

fn key(core: &Core) -> usize { core as *const Core as usize }

fn svc(core: &Core) -> Arc<Svc> { SERVICES.lock().entry(key(core)).or_default().clone() }

/// The service's state, loaded from the store at the first use.
fn inner<'a>(core: &Core, s: &'a Svc) -> parking_lot::MutexGuard<'a, Inner> {
    let mut g = s.inner.lock();
    if !g.loaded {
        g.loaded = true;
        load(core, &mut g);
    }
    g
}

fn now(core: &Core) -> Millis { crate::usage::now(core) }

// ─────────────────────────────── the store ───────────────────────────────

fn load(core: &Core, g: &mut Inner) {
    let rows = core.store.list_settings(SETTING_PREFIX).unwrap_or_else(|e| {
        tracing::warn!("watches: the settings {SETTING_PREFIX}* could not be read: {e}");
        Vec::new()
    });
    for (k, v) in rows {
        if k == NEXT_ID_KEY || k[SETTING_PREFIX.len()..].parse::<u64>().is_err() {
            continue;
        }
        match serde_json::from_value::<Watch>(v) {
            Ok(w) => {
                g.watches.insert(w.id, w);
            }
            Err(e) => tracing::warn!("watches: {k} is unreadable and is ignored: {e}"),
        }
    }
    // Watches of agents that are gone (removed while mlcd was down).
    let gone: Vec<WatchId> = g.watches.values().filter(|w| core.store.get_agent(w.agent).ok().flatten().is_none()).map(|w| w.id).collect();
    for id in gone {
        g.watches.remove(&id);
        let _ = core.store.delete_setting(&setting_key(id));
    }
}

fn next_id(core: &Core, g: &Inner) -> WatchId {
    let stored = core.store.get_setting(NEXT_ID_KEY).ok().flatten().and_then(|v| v.as_u64()).unwrap_or(1);
    let id = stored.max(g.watches.keys().next_back().map_or(1, |k| k.0 + 1));
    if let Err(e) = core.store.set_setting(NEXT_ID_KEY, &serde_json::json!(id + 1)) {
        tracing::warn!("watches: the id counter could not be saved: {e}");
    }
    WatchId(id)
}

/// Store and announce a watch (added or changed).
fn save(core: &Core, w: &Watch) {
    match serde_json::to_value(w) {
        Ok(v) => {
            if let Err(e) = core.store.set_setting(&setting_key(w.id), &v) {
                tracing::warn!("watches: #{} could not be saved: {e}", w.id);
            }
        }
        Err(e) => tracing::warn!("watches: #{} could not be written: {e}", w.id),
    }
    core.publish(Event::WatchChanged(w.clone()));
}

/// Remove a watch from the store and say so.
fn drop_stored(core: &Core, w: &Watch) {
    if let Err(e) = core.store.delete_setting(&setting_key(w.id)) {
        tracing::warn!("watches: #{} could not be removed: {e}", w.id);
    }
    core.publish(Event::WatchRemoved { id: w.id, category: w.category });
}

// ─────────────────────────────── effects ───────────────────────────────

/// What a decision taken under the lock does to the outside world, done after the lock is released.
enum Effect {
    Save(Watch),
    Remove(Watch),
    /// Post `text` in the agent's room as @chordinator and deliver it (a nudge).
    Nudge { agent: AgentId, text: String, watch: Option<WatchId> },
    /// Tell the owner (a notice in the agent's room).
    Owner { agent: AgentId, text: String },
    /// A note in the agent's room that is not delivered (a coordinator-made watch is announced, §3.3).
    Note { agent: AgentId, text: String },
    /// Wake the coordinator of a project with its digest.
    Digest { category: CategoryId, text: String },
    Fired { watch: WatchId, agent: AgentId, category: CategoryId, what: String },
}

fn apply(core: &Core, effects: Vec<Effect>) {
    for e in effects {
        match e {
            Effect::Save(w) => save(core, &w),
            Effect::Remove(w) => drop_stored(core, &w),
            Effect::Nudge { agent, text, watch } => {
                if !nudge(core, agent, &text) {
                    tracing::info!("watches: the nudge of watch {watch:?} did not reach agent {agent:?} (offline or quiesced)");
                }
            }
            Effect::Owner { agent, text } | Effect::Note { agent, text } => {
                if let Ok(info) = core.agent_info(agent) {
                    core.publish(Event::MessageCreated(crate::agents::text_message(info.category, info.room, Author::System, &text)));
                }
            }
            Effect::Digest { category, text } => wake_coordinator(core, category, &text),
            Effect::Fired { watch, agent, category, what } => core.publish(Event::WatchFired { id: watch, agent, category, what }),
        }
    }
}

/// The project's @chordinator, if it has one.
fn coordinator_of(core: &Core, category: CategoryId) -> Option<AgentInfo> {
    let id = crate::chordinator::marked(core, category)?;
    core.agent_info(id).ok().filter(|a| a.category == category)
}

/// Post `text` in the agent's room as @chordinator (or the system, when the project has none) and deliver it.
/// `false`: it did not reach the agent (offline, quiesced).
fn nudge(core: &Core, agent: AgentId, text: &str) -> bool {
    let Ok(info) = core.agent_info(agent) else { return false };
    let author = coordinator_of(core, info.category).map_or(Author::System, |c| Author::Agent(c.id));
    let msg = crate::agents::text_message(info.category, info.room, author, text);
    core.publish(Event::MessageCreated(msg.clone()));
    core.deliver(&info, &msg, text, mlc_protocol::mention::MentionRole::Routed, Vec::new(), Vec::new())
}

/// Hand the coordinator its digest: posted in its room by the system and delivered.
fn wake_coordinator(core: &Core, category: CategoryId, text: &str) {
    let Some(info) = coordinator_of(core, category) else {
        tracing::debug!("watches: no @chordinator in {category} for the digest");
        return;
    };
    let msg = crate::agents::text_message(category, info.room, Author::System, text);
    core.publish(Event::MessageCreated(msg.clone()));
    if !core.deliver(&info, &msg, text, mlc_protocol::mention::MentionRole::Routed, Vec::new(), Vec::new()) {
        tracing::info!("watches: the digest did not reach @chordinator of {category} (offline or quiesced)");
    }
}

/// Queue a line for the coordinator's next digest (§8.1): merged with what comes within [`DIGEST_WINDOW_MS`].
fn queue_digest(g: &mut Inner, category: CategoryId, line: String, now: Millis) {
    let d = g.digests.entry(category).or_default();
    if d.lines.is_empty() {
        d.since = now;
        d.flush_at = now + DIGEST_WINDOW_MS;
    }
    if !d.lines.contains(&line) {
        d.lines.push(line);
    }
}

/// "1:40 am": the digest's "Since …".
fn clock_time(ms: Millis) -> String {
    let z = mlc_protocol::when::local(ms);
    mlc_protocol::when::time_of_day(z.hour().max(0) as u32, z.minute().max(0) as u32)
}

// ─────────────────────────────── queries ───────────────────────────────

/// The agent's live goal.
fn goal_of(g: &Inner, agent: AgentId) -> Option<&Watch> { g.watches.values().find(|w| w.agent == agent && w.kind == WatchKind::Goal && w.state.is_live()) }

fn goal_any(g: &Inner, agent: AgentId) -> Option<WatchId> { g.watches.values().find(|w| w.agent == agent && w.kind == WatchKind::Goal).map(|w| w.id) }

fn nudge_of(g: &Inner, agent: AgentId) -> Option<WatchId> { g.watches.values().find(|w| w.agent == agent && w.kind == WatchKind::Nudge).map(|w| w.id) }

fn active_in(g: &Inner, category: CategoryId) -> usize { g.watches.values().filter(|w| w.category == category && w.state.is_live()).count() }

/// The agent's active goal text (`AgentEnv::active_goal`: `goal_done` is offered only then).
pub(crate) fn active_goal(core: &Core, agent: AgentId) -> Option<String> {
    let s = svc(core);
    let g = inner(core, &s);
    g.watches.values().find(|w| w.agent == agent && w.kind == WatchKind::Goal && w.state.is_active()).and_then(|w| w.goal.clone())
}

// ─────────────────────────────── making watches ───────────────────────────────

/// Who asks: the owner (RPC, slash, CLI) or the coordinator (its tools; the 5-minute floor, announced in the room).
#[derive(Clone, Copy)]
enum By {
    Owner,
    Coordinator(AgentId),
}

impl By {
    fn author(self) -> Author {
        match self {
            By::Owner => Author::Human,
            By::Coordinator(c) => Author::Agent(c),
        }
    }
    fn coordinator(self) -> bool { matches!(self, By::Coordinator(_)) }
}

fn blank(id: WatchId, kind: WatchKind, agent: &AgentInfo, on: WatchOn, action: WatchDo, by: By, now: Millis) -> Watch {
    Watch {
        id,
        kind,
        agent: agent.id,
        category: agent.category,
        on,
        action,
        goal: None,
        until_ms: None,
        made_by: by.author(),
        created_ms: now,
        fires: 0,
        last_fired_ms: None,
        next_ms: None,
        stalls: 0,
        state: WatchState::Active,
        by_coordinator: by.coordinator(),
        tied_to: None,
        waited_on: Vec::new(),
    }
}

fn not_the_coordinator(agent: &AgentInfo) -> RpcResult<()> {
    if crate::lifecycle::is_builtin(agent) {
        return Err(RpcError::bad_request("@chordinator coordinates; goals, nudges and watches are for the other agents"));
    }
    Ok(())
}

/// `until <when>` → an instant in the future.
fn parse_until(until: Option<&str>, now_ms: Millis) -> RpcResult<Option<Millis>> {
    let Some(t) = until.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    match mlc_protocol::when::parse_local(t, now_ms).map_err(|e| RpcError::bad_request(e.0))? {
        mlc_protocol::when::When::Once { at_ms } if at_ms > 0 => Ok(Some(at_ms as Millis)),
        _ => Err(RpcError::bad_request(format!("`until` needs one moment, like \"tomorrow at 6pm\" or \"in 3 hours\", not \"{t}\""))),
    }
}

/// A nudge's timetable: repeating, at least [`MIN_NUDGE_MINUTES`] apart. Answers the text to store.
fn check_timetable(every: &str, now_ms: Millis) -> RpcResult<String> {
    use mlc_protocol::when::When;
    let t = every.trim();
    let w = mlc_protocol::when::parse_local(t, now_ms).map_err(|e| RpcError::bad_request(e.0))?;
    let gap = match &w {
        When::Every(_) => w.every_minutes().unwrap_or(0),
        When::Calendar { cron } => {
            let e = mlc_protocol::cron::CronExpr::parse(cron).map_err(|e| RpcError::bad_request(e.0))?;
            e.next_fire_local(now_ms).and_then(|a| e.next_fire_local(a).map(|b| (b - a) as i64 / 60_000)).unwrap_or(i64::MAX)
        }
        When::Once { .. } => return Err(RpcError::bad_request("a nudge repeats: say how often, like \"every 10 minutes\" or \"every weekday at 9:30\"")),
    };
    if gap < i64::from(MIN_NUDGE_MINUTES) {
        return Err(RpcError::bad_request(format!("nudges are at least {MIN_NUDGE_MINUTES} minutes apart")));
    }
    Ok(t.to_string())
}

/// Room for one more live watch in the project?
fn check_room(g: &Inner, category: CategoryId, replacing: bool) -> RpcResult<()> {
    if !replacing && active_in(g, category) >= MAX_ACTIVE_PER_CATEGORY {
        return Err(RpcError::new(ErrorCode::Conflict, format!("this project already has {MAX_ACTIVE_PER_CATEGORY} watches; remove some first (/goals, /nudges)")));
    }
    Ok(())
}

/// Set (or replace) the agent's goal: stored, delivered at once as @chordinator, the agent turned on if offline.
async fn set_goal(core: &Arc<Core>, agent: &AgentInfo, goal_text: &str, until: Option<&str>, by: By) -> RpcResult<Watch> {
    not_the_coordinator(agent)?;
    let goal_text = goal_text.trim().trim_end_matches('.').trim();
    if goal_text.is_empty() {
        return Err(RpcError::bad_request("say what the goal is: /goal @agent <what must be true when it is done>"));
    }
    let now = now(core);
    let until_ms = parse_until(until, now)?;
    let s = svc(core);
    let (watch, effects) = {
        let mut g = inner(core, &s);
        let old = goal_any(&g, agent.id);
        check_room(&g, agent.category, old.is_some())?;
        let mut effects = Vec::new();
        if let Some(old) = old.and_then(|id| g.watches.remove(&id)) {
            g.owed.remove(&old.id);
            effects.extend(end_ties(&mut g, old.id));
            effects.push(Effect::Remove(old));
        }
        let mut w = blank(next_id(core, &g), WatchKind::Goal, agent, WatchOn::AgentIdle, WatchDo::Nudge { text: None }, by, now);
        w.goal = Some(goal_text.to_string());
        w.until_ms = until_ms;
        g.watches.insert(w.id, w.clone());
        effects.push(Effect::Save(w.clone()));
        (w, effects)
    };
    apply(core, effects);
    if !core.effective_state(agent).lifecycle().is_online()
        && let Err(e) = core.agent_on(&AgentRef::Id { id: agent.id }, None).await
    {
        tracing::warn!("watches: @{} could not be turned on for its goal: {}", agent.spec.name, e.message);
    }
    let info = core.agent_info(agent.id)?;
    nudge(core, info.id, &text::goal_set(goal_text));
    if let By::Coordinator(c) = by {
        auto_subscribe_as(core, c, &info, WatchTie::Goal { watch: watch.id });
    }
    Ok(watch)
}

/// End the agent's goal ("cleared by the owner"). `false`: it had none.
fn clear_goal(core: &Core, agent: AgentId, why: &str) -> bool {
    let s = svc(core);
    let effects = {
        let mut g = inner(core, &s);
        let Some(id) = g.watches.values().find(|w| w.agent == agent && w.kind == WatchKind::Goal && w.state.is_live()).map(|w| w.id) else { return false };
        g.owed.remove(&id);
        let mut effects = Vec::new();
        if let Some(w) = g.watches.get_mut(&id) {
            w.state = WatchState::Ended { why: why.to_string() };
            effects.push(Effect::Save(w.clone()));
        }
        effects.extend(end_ties(&mut g, id));
        effects
    };
    apply(core, effects);
    true
}

/// Set (or replace) the agent's timed check-in.
fn set_nudge(core: &Core, agent: &AgentInfo, every: Option<&str>, message: Option<&str>, by: By) -> RpcResult<Watch> {
    not_the_coordinator(agent)?;
    let now = now(core);
    let default = format!("every {} minutes", w::DEFAULT_NUDGE_MINUTES);
    let when = check_timetable(every.map(str::trim).filter(|e| !e.is_empty()).unwrap_or(&default), now)?;
    let s = svc(core);
    let (watch, effects) = {
        let mut g = inner(core, &s);
        let old = nudge_of(&g, agent.id);
        check_room(&g, agent.category, old.is_some())?;
        let mut effects = Vec::new();
        if let Some(old) = old.and_then(|id| g.watches.remove(&id)) {
            g.owed.remove(&old.id);
            effects.push(Effect::Remove(old));
        }
        let text = message.map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
        let mut w = blank(next_id(core, &g), WatchKind::Nudge, agent, WatchOn::Timetable { when }, WatchDo::Nudge { text }, by, now);
        w.next_ms = eval::next_time(&w, now);
        g.watches.insert(w.id, w.clone());
        effects.push(Effect::Save(w.clone()));
        if by.coordinator() {
            effects.push(Effect::Note { agent: agent.id, text: text::announced(&format!("will check in with {} {}.", at_name(&agent.spec.name), w.on.describe())) });
        }
        (w, effects)
    };
    apply(core, effects);
    Ok(watch)
}

/// Remove the agent's timed check-in. `false`: it had none.
fn nudge_off(core: &Core, agent: AgentId) -> bool {
    let s = svc(core);
    let removed = {
        let mut g = inner(core, &s);
        let Some(id) = nudge_of(&g, agent) else { return false };
        g.owed.remove(&id);
        g.watches.remove(&id)
    };
    if let Some(w) = removed {
        drop_stored(core, &w);
    }
    true
}

/// A general watch (`WatchAdd`, `mlc watch add`, the coordinator's `watch_add`).
fn add_watch(core: &Core, agent: &AgentInfo, on: WatchOn, action: WatchDo, kind: WatchKind, until: Option<&str>, by: By) -> RpcResult<Watch> {
    not_the_coordinator(agent)?;
    let now = now(core);
    let until_ms = parse_until(until, now)?;
    let on = match on {
        WatchOn::Timetable { when } => WatchOn::Timetable { when: check_timetable(&when, now)? },
        WatchOn::AgentSilent { minutes } if minutes < w::SILENT_MIN_MINUTES => {
            return Err(RpcError::bad_request(format!("silence is watched from {} minutes up", w::SILENT_MIN_MINUTES)));
        }
        other => other,
    };
    if kind == WatchKind::Subscription && !matches!(action, WatchDo::TellCoordinator { .. }) {
        return Err(RpcError::bad_request("a subscription tells the coordinator"));
    }
    if kind == WatchKind::Subscription && !on.is_event() {
        return Err(RpcError::bad_request("subscribe to an event (finished, failed, idle, …), not a timetable"));
    }
    let s = svc(core);
    let (watch, effects) = {
        let mut g = inner(core, &s);
        // The coordinator subscribing again to the same thing gets the one it has.
        if kind == WatchKind::Subscription
            && let Some(same) = g.watches.values().find(|w| w.kind == kind && w.agent == agent.id && w.on == on && w.state.is_live() && w.tied_to.is_none())
        {
            return Ok(same.clone());
        }
        check_room(&g, agent.category, false)?;
        let mut w = blank(next_id(core, &g), kind, agent, on, action, by, now);
        w.until_ms = until_ms;
        w.next_ms = eval::next_time(&w, now);
        g.watches.insert(w.id, w.clone());
        let mut effects = vec![Effect::Save(w.clone())];
        if by.coordinator() {
            effects.push(Effect::Note { agent: agent.id, text: text::announced(&format!("is told when {} {}.", at_name(&agent.spec.name), w.on.describe())) });
        }
        (w, effects)
    };
    apply(core, effects);
    Ok(watch)
}

/// The automatic subscriptions of §8.1: the coordinator `coordinator` handed work to `agent`. Task-tied ones replace
/// the agent's earlier task-tied ones (a new task); goal-tied ones end with the goal.
fn auto_subscribe_as(core: &Core, coordinator: AgentId, agent: &AgentInfo, tie: WatchTie) {
    if agent.id == coordinator || crate::lifecycle::is_builtin(agent) {
        return;
    }
    let now = now(core);
    let s = svc(core);
    let effects = {
        let mut g = inner(core, &s);
        let mut effects = Vec::new();
        let same_kind = |t: &Option<WatchTie>| {
            matches!((t, &tie), (Some(WatchTie::Task { .. }), WatchTie::Task { .. }) | (Some(WatchTie::Goal { .. }), WatchTie::Goal { .. }))
        };
        let old: Vec<WatchId> = g.watches.values().filter(|w| w.agent == agent.id && w.kind == WatchKind::Subscription && same_kind(&w.tied_to)).map(|w| w.id).collect();
        for id in old {
            if let Some(w) = g.watches.remove(&id) {
                effects.push(Effect::Remove(w));
            }
        }
        for on in auto_subscriptions() {
            let mut w = blank(next_id(core, &g), WatchKind::Subscription, agent, on, WatchDo::TellCoordinator { text: String::new() }, By::Coordinator(coordinator), now);
            w.tied_to = Some(tie.clone());
            g.watches.insert(w.id, w.clone());
            effects.push(Effect::Save(w));
        }
        effects
    };
    apply(core, effects);
}

/// The coordinator of `agent`'s project handed it work (`assign_task`): subscribe it until the task ends.
pub(crate) fn auto_subscribe(core: &Core, coordinator: AgentId, agent: &AgentInfo, task: &str) {
    let task: String = task.trim().chars().take(120).collect();
    auto_subscribe_as(core, coordinator, agent, WatchTie::Task { task });
}

/// The subscriptions tied to a goal end with it.
fn end_ties(g: &mut Inner, goal: WatchId) -> Vec<Effect> {
    let ids: Vec<WatchId> = g.watches.values().filter(|w| w.tied_to == Some(WatchTie::Goal { watch: goal })).map(|w| w.id).collect();
    ids.into_iter().filter_map(|id| g.watches.remove(&id)).map(Effect::Remove).collect()
}

/// `goal_done{evidence}`: the agent's goal is Met. Posts "**Goal met.** …" in its room and tells the owner (and the
/// coordinator, when it set the goal).
pub(crate) fn goal_done(core: &Core, ctx: &AgentCtx, evidence: &str) -> Result<String, String> {
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Err("say what is now true and the check that shows it".into());
    }
    let now = now(core);
    let s = svc(core);
    let effects = {
        let mut g = inner(core, &s);
        let Some(id) = goal_of(&g, ctx.agent).map(|w| w.id) else {
            return Err("you have no open goal; when a task is done, use finish_task".into());
        };
        g.owed.remove(&id);
        let mut effects = Vec::new();
        let w = g.watches.get_mut(&id).expect("found");
        w.state = WatchState::Met { evidence: evidence.to_string() };
        let goal = w.goal.clone().unwrap_or_default();
        let told = w.by_coordinator;
        let category = w.category;
        effects.push(Effect::Save(w.clone()));
        effects.extend(end_ties(&mut g, id));
        if told {
            queue_digest(&mut g, category, format!("@{} met its goal '{}': {}", ctx.name, clip(&goal, 80), clip(evidence, 160)), now);
        }
        effects
    };
    apply(core, effects);
    let msg = crate::agents::text_message(ctx.category, ctx.room, Author::Agent(ctx.agent), &text::goal_met(evidence));
    core.publish(Event::MessageCreated(msg));
    s.wake.notify_one();
    Ok("Goal marked as met; the owner is told. End your turn now.".into())
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>().trim_end()) }
}

/// Forget a removed agent's watches (and the subscriptions about it). Called from `Core::forget_agent` and on
/// `AgentRemoved`.
pub(crate) fn forget(core: &Core, agent: AgentId) {
    let s = svc(core);
    let gone: Vec<Watch> = {
        let mut g = inner(core, &s);
        g.track.remove(&agent);
        g.sent.remove(&agent);
        let ids: Vec<WatchId> = g.watches.values().filter(|w| w.agent == agent).map(|w| w.id).collect();
        ids.iter().for_each(|id| {
            g.owed.remove(id);
        });
        ids.into_iter().filter_map(|id| g.watches.remove(&id)).collect()
    };
    for w in gone {
        drop_stored(core, &w);
    }
}

// ─────────────────────────────── requests ───────────────────────────────

fn resolve(core: &Core, agent: &AgentRef) -> RpcResult<AgentInfo> { core.resolve_agent(agent) }

fn get(core: &Core, id: WatchId) -> RpcResult<Watch> {
    let s = svc(core);
    let g = inner(core, &s);
    g.watches.get(&id).cloned().ok_or_else(|| RpcError::not_found(format!("watch #{id}")))
}

fn set_state(core: &Core, id: WatchId, state: WatchState) -> RpcResult<Watch> {
    let s = svc(core);
    let w = {
        let mut g = inner(core, &s);
        let w = g.watches.get_mut(&id).ok_or_else(|| RpcError::not_found(format!("watch #{id}")))?;
        if !w.state.is_live() {
            return Err(RpcError::new(ErrorCode::Conflict, format!("watch #{id} is over ({}); set it again", w.state.word())));
        }
        if state.is_active() {
            w.stalls = 0;
        }
        w.state = state;
        let w = w.clone();
        g.owed.remove(&id);
        w
    };
    save(core, &w);
    s.wake.notify_one();
    Ok(w)
}

fn remove(core: &Core, id: WatchId) -> RpcResult<Watch> {
    let s = svc(core);
    let (w, effects) = {
        let mut g = inner(core, &s);
        let w = g.watches.remove(&id).ok_or_else(|| RpcError::not_found(format!("watch #{id}")))?;
        g.owed.remove(&id);
        let effects = if w.kind == WatchKind::Goal { end_ties(&mut g, id) } else { Vec::new() };
        (w, effects)
    };
    drop_stored(core, &w);
    apply(core, effects);
    Ok(w)
}

fn list(core: &Core, category: Option<CategoryId>, agent: Option<AgentId>) -> Vec<Watch> {
    let s = svc(core);
    let g = inner(core, &s);
    g.watches.values().filter(|w| category.is_none_or(|c| w.category == c) && agent.is_none_or(|a| w.agent == a)).cloned().collect()
}

/// `WatchAdd`, `WatchList`, `WatchRemove`, `WatchPause`, `WatchResume`, `GoalSet`, `GoalClear`, `NudgeSet`, `NudgeOff`.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    Ok(match req {
        Request::WatchAdd { agent, on, action, kind, goal, until } => {
            let agent = resolve(core, &agent)?;
            match kind {
                WatchKind::Goal => {
                    let goal = goal.ok_or_else(|| RpcError::bad_request("a goal needs its text"))?;
                    Response::Watch(set_goal(core, &agent, &goal, until.as_deref(), By::Owner).await?)
                }
                WatchKind::Nudge => {
                    let WatchOn::Timetable { when } = on else { return Err(RpcError::bad_request("a nudge runs on a timetable, like \"every 10 minutes\"")) };
                    let text = match action {
                        WatchDo::Nudge { text } => text,
                        _ => None,
                    };
                    Response::Watch(set_nudge(core, &agent, Some(&when), text.as_deref(), By::Owner)?)
                }
                kind => Response::Watch(add_watch(core, &agent, on, action, kind, until.as_deref(), By::Owner)?),
            }
        }
        Request::WatchList { category, agent } => {
            let agent = match agent {
                Some(a) => Some(resolve(core, &a)?.id),
                None => None,
            };
            Response::Watches(list(core, category, agent))
        }
        Request::WatchRemove { id } => {
            remove(core, id)?;
            Response::Ok
        }
        Request::WatchPause { id } => Response::Watch(set_state(core, id, WatchState::Paused { why: OWNER_PAUSED_WHY.into() })?),
        Request::WatchResume { id } => {
            get(core, id)?;
            Response::Watch(set_state(core, id, WatchState::Active)?)
        }
        Request::GoalSet { agent, text, until } => {
            let agent = resolve(core, &agent)?;
            Response::Watch(set_goal(core, &agent, &text, until.as_deref(), By::Owner).await?)
        }
        Request::GoalClear { agent } => {
            let agent = resolve(core, &agent)?;
            clear_goal(core, agent.id, text::CLEARED);
            Response::Ok
        }
        Request::NudgeSet { agent, every, message } => {
            let agent = resolve(core, &agent)?;
            Response::Watch(set_nudge(core, &agent, every.as_deref(), message.as_deref(), By::Owner)?)
        }
        Request::NudgeOff { agent } => {
            let agent = resolve(core, &agent)?;
            nudge_off(core, agent.id);
            Response::Ok
        }
        _ => return Err(RpcError::new(ErrorCode::Unavailable, "not a watch request")),
    })
}

// ─────────────────────────────── the coordinator's tools ───────────────────────────────

/// The coordinator's `goal_set`, `goal_clear`, `nudge_set`, `nudge_off`, `watch_list`, `nudge_agent`, `watch_add` and
/// `watch_rm` (from `chordinator::coordinate`, which checked it is the built-in one). No owner approval: they only send
/// messages, and coordinator-made watches have the 5-minute floor.
pub(crate) async fn coordinate(core: &Arc<Core>, ctx: &AgentCtx, action: CoordinatorAction) -> Result<String, String> {
    let cat = ctx.category;
    let by = By::Coordinator(ctx.agent);
    let agent = |name: &str| -> Result<AgentInfo, String> {
        let r = AgentRef::Name { category: cat, name: name.trim().trim_start_matches('@').to_string() };
        core.resolve_agent(&r).map_err(|e| e.message)
    };
    match action {
        CoordinatorAction::GoalSet { agent: a, goal, until } => {
            let a = agent(&a)?;
            let w = set_goal(core, &a, &goal, until.as_deref(), by).await.map_err(|e| e.message)?;
            let until = w.until_ms.map(|u| format!(" It ends {}.", mlc_protocol::when::at_local(u, now(core)))).unwrap_or_default();
            Ok(format!(
                "Goal #{} set for {}: it has the goal and is nudged each time it stops before it is met.{until} You are told when it finishes a step, fails, runs out of credit or waits 10 min for the owner.",
                w.id,
                at_name(&a.spec.name)
            ))
        }
        CoordinatorAction::GoalClear { agent: a } => {
            let a = agent(&a)?;
            Ok(if clear_goal(core, a.id, "cleared by @chordinator") { format!("{}'s goal is cleared.", at_name(&a.spec.name)) } else { format!("{} had no goal.", at_name(&a.spec.name)) })
        }
        CoordinatorAction::NudgeSet { agent: a, every, message } => {
            let a = agent(&a)?;
            let w = set_nudge(core, &a, Some(&every), message.as_deref(), by).map_err(|e| e.message)?;
            Ok(format!("Nudge #{}: {} is checked in with {}.", w.id, at_name(&a.spec.name), w.on.describe()))
        }
        CoordinatorAction::NudgeOff { agent: a } => {
            let a = agent(&a)?;
            Ok(if nudge_off(core, a.id) { format!("No more check-ins for {}.", at_name(&a.spec.name)) } else { format!("{} had no check-ins.", at_name(&a.spec.name)) })
        }
        CoordinatorAction::NudgeAgent { agent: a, text: t } => {
            let a = agent(&a)?;
            not_the_coordinator(&a).map_err(|e| e.message)?;
            eval::one_off(core, &a, &t)
        }
        CoordinatorAction::WatchAdd { agent: a, on, note } => {
            let a = agent(&a)?;
            let w = add_watch(core, &a, on, WatchDo::TellCoordinator { text: note.unwrap_or_default() }, WatchKind::Subscription, None, by).map_err(|e| e.message)?;
            Ok(format!("Watch #{}: you are told when {} {}.", w.id, at_name(&a.spec.name), w.on.describe()))
        }
        CoordinatorAction::WatchRemove { id } => {
            let w = get(core, WatchId(id)).map_err(|e| e.message)?;
            if w.category != cat {
                return Err(format!("watch #{id} is not in this project"));
            }
            if !w.by_coordinator {
                return Err(format!("watch #{id} was set by the owner; only the owner removes it"));
            }
            remove(core, w.id).map_err(|e| e.message)?;
            Ok(format!("Watch #{id} removed."))
        }
        CoordinatorAction::WatchList { agent: a } => {
            let only = match a {
                Some(a) => Some(agent(&a)?.id),
                None => None,
            };
            Ok(describe_list(core, cat, only))
        }
        other => Err(format!("not a watch tool: {other:?}")),
    }
}

/// `watch_list` in English: goals and check-ins, then the coordinator's subscriptions, one line per agent.
fn describe_list(core: &Core, category: CategoryId, only: Option<AgentId>) -> String {
    let now = now(core);
    let watches = list(core, Some(category), only);
    let name = |a: AgentId| core.agent_info(a).map(|i| i.spec.name).unwrap_or_else(|_| "a removed agent".into());
    let mut lines = Vec::new();
    for w in watches.iter().filter(|w| matches!(w.kind, WatchKind::Goal | WatchKind::Nudge | WatchKind::Custom)) {
        let busy = core.agent_info(w.agent).map(|i| core.effective_state(&i).lifecycle() == mlc_protocol::lifecycle::Lifecycle::Busy).unwrap_or(false);
        lines.push(format!("- #{} @{}: {}", w.id, name(w.agent), w.chip(now, busy)));
    }
    let mut subs: BTreeMap<String, (Vec<WatchOn>, Vec<String>)> = BTreeMap::new();
    for w in watches.iter().filter(|w| w.kind == WatchKind::Subscription && w.state.is_live()) {
        let e = subs.entry(name(w.agent)).or_default();
        if !e.0.contains(&w.on) {
            e.0.push(w.on.clone());
        }
        e.1.push(format!("#{}", w.id));
    }
    for (agent, (ons, ids)) in subs {
        lines.push(format!("- {} ({})", subscription_line(&agent, &ons), ids.join(", ")));
    }
    if lines.is_empty() { "No goals, check-ins or subscriptions here.".into() } else { lines.join("\n") }
}

/// Hooks for the daemon's integration tests: one evaluator pass now (after moving the usage clock).
#[doc(hidden)]
pub mod testing {
    use crate::DaemonHandle;

    /// Run one evaluator pass now (settles, timetables, silence, waiting, the digest, `until`).
    pub async fn tick(d: &DaemonHandle) { super::eval::pass(&d.core); }
}
