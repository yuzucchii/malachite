//! Holds (docs/specs/usage.md §4): an agent waits for a limit's reset or for the owner, instead of failing.
//!
//! * A provider's limit holds the **account** (every agent on that login or key): the setting
//!   `usage.hold.<provider>.<account>`, mirrored on each agent's `AgentMeta.hold`. A dollar cap (and `Other`) holds
//!   one agent.
//! * A held agent's deliveries are **parked** ([`park`]): queued on its hold (at most 64), with their routing kept in
//!   `usage.parked.<agent>` so a restart loses nothing, and one notice in the room. The dispatch claim stays, so
//!   nothing else hands the message over meanwhile.
//! * At the **resume** (the reset passed, or the owner's `ResumeHold`) an agent whose work the hold stopped is told
//!   to continue (`usage.continue.<agent>` remembers it), then its parked messages are delivered in order. An agent
//!   that is offline then (the online cap turned it off while it waited) gets both when it comes online
//!   ([`came_online`]), and one that its workflow has wait (`crate::workflow::stands`) when its workflow has it go on.
//!   **Cancel** ends the hold without either: the parked messages stay in the room.
//! * What nobody waits for any more is taken back while the hold stays: a request that was reported as given up
//!   ([`withdraw`]), and after `ClearRoom` the stopped work and the erased messages ([`conversation_cleared`]).
//! * A hold that comes back within 30 minutes of resuming by itself is a re-hold; after
//!   [`usage::MAX_AUTO_REHOLDS`] the account waits for the owner.

use super::{Inner, Key, account_now, account_of, agent_exists, caps, inner, now, publish_agent, wake};
use crate::agents::text_message;
use crate::core::{Core, RpcResult};
use crate::routing::at_name;
use mlc_agent::AgentCommand;
use mlc_protocol::mention::{MentionRole, MentionedAgent};
use mlc_protocol::usage::{self, HoldReason, UsageHold};
use mlc_protocol::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// A hold placed again this soon after its account resumed by itself is a re-hold.
const REHOLD_WINDOW_MS: u64 = 30 * 60 * 1000;

/// Why a hold ends, for what its rooms are told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ended {
    /// Its reset passed.
    Reset,
    /// The provider reset the limit before the time it had named (`until`).
    Early { until: Option<u64> },
    Owner,
}

impl Ended {
    /// What an agent that continues is told. It begins with the notice every reader knows
    /// ([`usage::is_continue_notice`]).
    fn notice(self, now: u64, offset: &impl Fn(u64) -> i64) -> String {
        match self {
            Ended::Reset => usage::RESUMED_NOTICE.into(),
            Ended::Owner => usage::RESUMED_BY_OWNER_NOTICE.into(),
            Ended::Early { until: Some(t) } if t > now => format!("{} It was reset early: the wait was until {}.", usage::RESUMED_NOTICE, clock_text(t, now, offset)),
            Ended::Early { .. } => format!("{} It was reset early.", usage::RESUMED_NOTICE),
        }
    }
}

const PARKED_PREFIX: &str = "usage.parked.";
const OWED_PREFIX: &str = "usage.continue.";

fn parked_key(agent: AgentId) -> String { format!("{PARKED_PREFIX}{agent}") }
fn owed_key(agent: AgentId) -> String { format!("{OWED_PREFIX}{agent}") }

/// How a parked message is handed over at the resume: what `send_delivery` was given.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Parked {
    pub message: MessageId,
    pub text: String,
    pub role: MentionRole,
    #[serde(default)]
    pub mentioned: Vec<MentionedAgent>,
    #[serde(default)]
    pub memory: Vec<MemoryId>,
}

/// The setting `usage.parked.<agent>`.
#[derive(Serialize, Deserialize)]
struct ParkedSetting {
    agent: AgentId,
    items: Vec<Parked>,
    /// The messages of a hold that ended while the agent was offline, in order: handed over when it comes online.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    later: Vec<MessageId>,
}

/// A hold of a whole account (a provider's limit, a pause near it), as opposed to one agent's.
pub(super) fn is_account_hold(h: &UsageHold) -> bool { matches!(h.reason, HoldReason::LimitReached | HoldReason::PauseOnWarning) }

// ───────────────────────────────── the store ─────────────────────────────────

/// Read the holds, parked messages and owed continues back (once, at the first use).
pub(super) fn load(core: &Core, g: &mut Inner) {
    let rows = |prefix: &str| {
        core.store.list_settings(prefix).unwrap_or_else(|e| {
            tracing::warn!("usage: the settings {prefix}* could not be read: {e}");
            Vec::new()
        })
    };
    for (key, v) in rows(usage::settings::HOLD_PREFIX) {
        match serde_json::from_value::<UsageHold>(v) {
            Ok(h) => {
                g.accounts.insert((h.provider.clone(), h.account.clone()), h);
            }
            Err(e) => tracing::warn!("usage: the hold {key} is unreadable and is ignored: {e}"),
        }
    }
    for (key, v) in rows(PARKED_PREFIX) {
        match serde_json::from_value::<ParkedSetting>(v) {
            Ok(p) => {
                if !p.later.is_empty() {
                    g.later.insert(p.agent, p.later);
                }
                g.parked.insert(p.agent, p.items);
            }
            Err(e) => tracing::warn!("usage: {key} is unreadable; those messages are handed over as they were posted: {e}"),
        }
    }
    for (_, v) in rows(OWED_PREFIX) {
        if let Ok(agent) = serde_json::from_value::<AgentId>(v) {
            g.owed.insert(agent);
        }
    }
    match core.store.list_agents(None) {
        Ok(agents) => {
            for a in agents {
                if let Some(h) = crate::tuning::load_meta(core, a.id).hold {
                    g.agents.insert(a.id, h);
                }
            }
        }
        Err(e) => tracing::warn!("usage: the agents' holds could not be read: {e}"),
    }
}

/// Write what memory says about `agent`: its hold (on `AgentMeta`), its parked messages (and those kept for when
/// it comes online), its owed continue.
fn persist(core: &Core, agent: AgentId) {
    let _io = core.usage.io.lock();
    let exists = agent_exists(core, agent);
    if exists {
        crate::tuning::update_meta(core, agent, |m| m.hold = core.usage.inner.lock().agents.get(&agent).cloned());
    }
    let (items, later, owed) = {
        let g = core.usage.inner.lock();
        (g.parked.get(&agent).cloned().unwrap_or_default(), g.later.get(&agent).cloned().unwrap_or_default(), g.owed.contains(&agent))
    };
    let parked = if exists && !(items.is_empty() && later.is_empty()) {
        serde_json::to_value(ParkedSetting { agent, items, later })
            .map_err(mlc_store::StoreError::from)
            .and_then(|v| core.store.set_setting(&parked_key(agent), &v))
    } else {
        core.store.delete_setting(&parked_key(agent)).map(|_| ())
    };
    let owed = if owed && exists {
        core.store.set_setting(&owed_key(agent), &serde_json::json!(agent))
    } else {
        core.store.delete_setting(&owed_key(agent)).map(|_| ())
    };
    if let Err(e) = parked.and(owed) {
        tracing::warn!("usage: the hold of agent {agent} could not be stored: {e}");
    }
}

/// The agent's work stopped at a hold: tell it to continue at the resume.
pub(super) fn set_owed(core: &Core, agent: AgentId) {
    if !inner(core).owed.insert(agent) {
        return;
    }
    if let Err(e) = core.store.set_setting(&owed_key(agent), &serde_json::json!(agent)) {
        tracing::warn!("usage: could not remember that agent {agent} is to continue: {e}");
    }
}

/// A held agent's step was refused. A chat-loop agent keeps its input in its transcript and is told to continue at
/// the resume. An external agent's session (the `claude` CLI) is refused before it is sent anything, so the message
/// its turn was for is handed over again instead, ahead of what was parked after it.
pub(super) fn refused(core: &Core, agent: AgentId) {
    let input = core.agent_rt(agent).and_then(|rt| {
        let external = matches!(core.backend(&rt.handle.info().spec.provider), Some(mlc_llm::Backend::Agent(_)));
        external.then(|| rt.handle.current_input()).flatten()
    });
    let Some(message) = input else { return set_owed(core, agent) };
    let queued = {
        let mut g = inner(core);
        match g.agents.get_mut(&agent) {
            Some(h) if h.queued.contains(&message) => true,
            Some(h) if h.queued.len() < usage::MAX_QUEUED => {
                h.queued.insert(0, message);
                true
            }
            _ => false,
        }
    };
    if queued {
        persist(core, agent);
        publish_agent(core, agent);
    } else {
        set_owed(core, agent);
    }
}

/// The agent's work stopped at a hold and goes on when it ends: how long that is from now (`None`: until the owner).
pub(crate) fn goes_on(core: &Core, agent: AgentId) -> Option<Option<Duration>> {
    let now = now(core);
    let g = inner(core);
    let hold = g.agents.get(&agent).filter(|_| g.owed.contains(&agent))?;
    Some(hold.until_ms.filter(|_| hold.auto_resumes()).map(|t| Duration::from_millis(t.saturating_sub(now))))
}

/// Nobody waits for `messages` any more: the hold of `agent` does not hand them over when it ends, and (`idle`: it has
/// nothing else to go on with) it is not told to go on. The hold itself stays. False: none of it waited.
pub(crate) fn withdraw(core: &Core, agent: AgentId, messages: &[MessageId], idle: bool) -> bool {
    let changed = {
        let mut g = inner(core);
        let mut changed = idle && g.owed.remove(&agent);
        let mut drop_from = |list: &mut Vec<MessageId>| {
            let before = list.len();
            list.retain(|m| !messages.contains(m));
            changed |= list.len() != before;
        };
        if let Some(h) = g.agents.get_mut(&agent) {
            drop_from(&mut h.queued);
        }
        if let Some(l) = g.later.get_mut(&agent) {
            drop_from(l);
        }
        if g.later.get(&agent).is_some_and(Vec::is_empty) {
            g.later.remove(&agent);
        }
        if let Some(p) = g.parked.get_mut(&agent) {
            p.retain(|p| !messages.contains(&p.message));
        }
        changed
    };
    if changed {
        for m in messages {
            core.dispatched.release(*m, agent);
        }
        persist(core, agent);
        publish_agent(core, agent);
    }
    changed
}

/// The conversation of `agent` was cleared: the turn a hold stopped is gone with it, and so are the messages that were
/// erased. What waits in another room is still handed over.
pub(crate) fn conversation_cleared(core: &Core, agent: AgentId) {
    let waiting: Vec<MessageId> = {
        let g = inner(core);
        g.agents.get(&agent).map(|h| h.queued.as_slice()).into_iter().chain(g.later.get(&agent).map(Vec::as_slice)).flatten().copied().collect()
    };
    let erased: Vec<MessageId> = waiting.into_iter().filter(|m| core.live_message(*m).is_none() && matches!(core.store.get_message(*m), Ok(None))).collect();
    withdraw(core, agent, &erased, true);
}

/// Nothing stopped after all: no continue at the resume.
pub(super) fn clear_owed(core: &Core, agent: AgentId) {
    let was = inner(core).owed.remove(&agent);
    if was && let Err(e) = core.store.delete_setting(&owed_key(agent)) {
        tracing::debug!("usage: forget that agent {agent} is to continue: {e}");
    }
}

/// The agent was removed: nothing of it is kept.
pub(super) fn forget(core: &Core, agent: AgentId) {
    let had = {
        let mut g = inner(core);
        g.seen.remove(&agent);
        g.unpriced.remove(&agent);
        g.resuming.remove(&agent);
        let held = g.agents.remove(&agent).is_some();
        let parked = g.parked.remove(&agent).is_some() | g.later.remove(&agent).is_some();
        held | parked | g.owed.remove(&agent)
    };
    if had {
        for key in [parked_key(agent), owed_key(agent)] {
            if let Err(e) = core.store.delete_setting(&key) {
                tracing::debug!("forget {key}: {e}");
            }
        }
    }
}

// ───────────────────────────────── placing holds ─────────────────────────────────

/// Hold a whole account until `until` (none: until the owner resumes it), and every agent on it. `also`: an agent
/// that must be held with it whatever its account looks like (the one whose turn hit the limit).
pub(super) async fn hold_account(core: &Arc<Core>, key: Key, reason: HoldReason, until: Option<u64>, window: Option<String>, also: Option<AgentId>) {
    let now = now(core);
    let hold = {
        let mut g = inner(core);
        let rehold = g.resumed.get(&key).filter(|(t, _)| now.saturating_sub(*t) < REHOLD_WINDOW_MS).map(|(_, n)| n.saturating_add(1));
        let h = match g.accounts.get(&key) {
            Some(old) => {
                let mut h = old.clone();
                // A limit is stronger than a pause near it, and the later reset wins.
                if reason == HoldReason::LimitReached {
                    h.reason = reason;
                }
                // The window named is the one whose reset is waited for: a 5-hour limit met while the week is used up
                // changes nothing.
                if window.is_some() && (h.window.is_none() || until.is_some_and(|b| old.until_ms.is_none_or(|a| b >= a))) {
                    h.window = window;
                }
                h.until_ms = match (old.until_ms, until) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => b.or(a),
                };
                h
            }
            None => {
                let mut h = UsageHold::new(key.0.clone(), key.1.clone(), reason, now);
                h.until_ms = until;
                h.window = window;
                h.rehold_count = rehold.unwrap_or(0);
                if h.until_ms.is_some() && !h.auto_resumes() {
                    h.note = Some(format!(
                        "It was held again {} times right after the reset, so it waits for you: resume it when the limit has room.",
                        h.rehold_count
                    ));
                }
                h
            }
        };
        g.accounts.insert(key.clone(), h.clone());
        h
    };
    store_account(core, &key, &hold);
    let infos = core.list_agents(None).unwrap_or_default();
    for info in infos {
        let on_account = info.spec.provider == key.0 && account_of(core, &key.0, info.spec.tuning.key.as_deref()).await == key.1;
        if on_account || also == Some(info.id) {
            mirror(core, info.id, &hold);
        }
    }
    wake(core);
}

fn store_account(core: &Core, key: &Key, hold: &UsageHold) {
    match serde_json::to_value(hold) {
        Ok(v) => {
            if let Err(e) = core.store.set_setting(&usage::settings::hold(&key.0, &key.1), &v) {
                tracing::warn!("usage: the hold of {} could not be stored (it ends if mlcd restarts): {e}", key.0);
            }
        }
        Err(e) => tracing::warn!("usage: the hold of {} could not be written: {e}", key.0),
    }
}

/// The window the account waits for has room again, but `window` is at its limit: it waits for that one's reset.
pub(super) fn wait_for(core: &Core, key: &Key, window: String, until: Option<u64>) {
    let (hold, agents) = {
        let mut g = inner(core);
        let Some(h) = g.accounts.get_mut(key) else { return };
        if h.window.as_deref() == Some(window.as_str()) && h.until_ms == until {
            return;
        }
        h.window = Some(window);
        h.until_ms = until;
        h.reason = HoldReason::LimitReached;
        let hold = h.clone();
        let agents: Vec<AgentId> = g.agents.iter().filter(|(_, h)| is_account_hold(h) && h.provider == key.0 && h.account == key.1).map(|(a, _)| *a).collect();
        (hold, agents)
    };
    store_account(core, key, &hold);
    for a in agents {
        mirror(core, a, &hold);
    }
    wake(core);
}

/// Put an account's hold on one of its agents (keeping what is already parked). A cap hold stays: it needs the owner.
pub(super) fn mirror(core: &Core, agent: AgentId, hold: &UsageHold) {
    let changed = {
        let mut g = inner(core);
        match g.agents.get_mut(&agent) {
            Some(h) if h.reason == HoldReason::SpendCap => false,
            Some(h) => {
                let new = UsageHold { queued: h.queued.clone(), ..hold.clone() };
                let changed = *h != new;
                *h = new;
                changed
            }
            None => {
                g.agents.insert(agent, UsageHold { queued: Vec::new(), ..hold.clone() });
                true
            }
        }
    };
    if changed {
        persist(core, agent);
        publish_agent(core, agent);
    }
}

/// Hold one agent (a cap, `Other`). False when it already had exactly this hold.
pub(super) fn hold_agent(core: &Core, agent: AgentId, hold: UsageHold) -> bool {
    {
        let mut g = inner(core);
        let old = g.agents.get(&agent);
        if old.is_some_and(|h| h.reason == hold.reason && h.until_ms == hold.until_ms && h.note == hold.note) {
            return false;
        }
        let queued = old.map(|h| h.queued.clone()).unwrap_or_default();
        g.agents.insert(agent, UsageHold { queued, ..hold });
    }
    persist(core, agent);
    publish_agent(core, agent);
    wake(core);
    true
}

// ───────────────────────────────── the gate ─────────────────────────────────

enum Parking {
    Queued(UsageHold, bool),
    Already,
    Full,
}

/// Asked by `send_delivery` (after the quiesce check): is `info` held? Then the delivery is parked for the resume and
/// the answer is true (handed over, as far as the caller is concerned: the dispatch claim stays). The first parked
/// message of a hold gets one notice in its room.
#[allow(clippy::too_many_arguments)]
pub(crate) fn park(core: &Core, info: &AgentInfo, msg: &Message, text: &str, role: &MentionRole, mentioned: &[MentionedAgent], memory: &[MemoryId]) -> bool {
    let account_wide = {
        let g = inner(core);
        if g.agents.contains_key(&info.id) {
            false
        } else if g.accounts.keys().any(|(p, _)| *p == info.spec.provider) {
            true
        } else {
            return false;
        }
    };
    // Its account may be held while the hold has not reached it yet (a new agent).
    let account = account_wide.then(|| account_now(core, &info.spec.provider, info.spec.tuning.key.as_deref()));
    let parking = {
        let mut g = inner(core);
        let mut hold = match g.agents.get(&info.id) {
            Some(h) => h.clone(),
            None => match account.and_then(|a| g.accounts.get(&(info.spec.provider.clone(), a))) {
                Some(h) => UsageHold { queued: Vec::new(), ..h.clone() },
                None => return false,
            },
        };
        if hold.queued.contains(&msg.id) {
            Parking::Already
        } else if !hold.queue(msg.id) {
            Parking::Full
        } else {
            let first = hold.queued.len() == 1;
            g.agents.insert(info.id, hold.clone());
            let items = g.parked.entry(info.id).or_default();
            items.retain(|p| p.message != msg.id);
            items.push(Parked { message: msg.id, text: text.to_string(), role: role.clone(), mentioned: mentioned.to_vec(), memory: memory.to_vec() });
            Parking::Queued(hold, first)
        }
    };
    match parking {
        Parking::Already => {}
        Parking::Full => {
            // Not queued: nothing claims it, so "Bring online" can still hand it over later.
            core.dispatched.release(msg.id, info.id);
            post(
                core,
                msg.category,
                msg.room,
                &format!(
                    "{} already has {} messages waiting, the most it keeps: this one is not queued and will not reach it when it resumes (it stays here).",
                    at_name(&info.spec.name),
                    usage::MAX_QUEUED
                ),
            );
        }
        Parking::Queued(hold, first) => {
            persist(core, info.id);
            publish_agent(core, info.id);
            if first {
                let then = if hold.reason == HoldReason::SpendCap {
                    "Messages to it wait until it is resumed."
                } else {
                    "Messages to it wait and are handed over in order when it resumes."
                };
                post(core, msg.category, msg.room, &format!("{} {then}", describe(&info.spec.name, &hold, now(core))));
            }
        }
    }
    true
}

// ───────────────────────────────── resuming and cancelling ─────────────────────────────────

/// End an account's hold; answers the agents that carried it (to resume or cancel). `owner`: the owner ended it
/// (no re-hold count; a pause near the limit is not placed again before the window resets).
pub(super) fn end_account(core: &Core, key: &Key, owner: bool) -> Vec<AgentId> {
    let now = now(core);
    let agents = {
        let mut g = inner(core);
        if let Some(h) = g.accounts.remove(key) {
            if owner {
                g.resumed.remove(key);
                if h.reason == HoldReason::PauseOnWarning
                    && let Some(t) = h.until_ms
                {
                    g.dismissed.insert(key.clone(), t);
                }
            } else {
                g.resumed.insert(key.clone(), (now, h.rehold_count));
            }
        }
        let mut agents: Vec<(u64, AgentId)> =
            g.agents.iter().filter(|(_, h)| is_account_hold(h) && h.provider == key.0 && h.account == key.1).map(|(a, h)| (h.since_ms, *a)).collect();
        agents.sort();
        agents.into_iter().map(|(_, a)| a).collect()
    };
    if let Err(e) = core.store.delete_setting(&usage::settings::hold(&key.0, &key.1)) {
        tracing::warn!("usage: the ended hold of {} could not be removed from the store: {e}", key.0);
    }
    agents
}

/// Resume `agents` one after the other, [`usage::RESUME_STAGGER_MS`] apart: many agents waking at the reset at
/// once would hit the limit again.
pub(super) fn spawn_resumes(core: &Arc<Core>, agents: Vec<AgentId>, why: Ended) {
    let agents: Vec<AgentId> = {
        let mut g = inner(core);
        agents.into_iter().filter(|a| g.resuming.insert(*a)).collect()
    };
    if agents.is_empty() {
        return;
    }
    // Their account has no hold any more. Should mlcd restart before the last one's turn comes, its own hold must be due,
    // not wait for a reset that is days away.
    for a in &agents {
        let changed = {
            let now = now(core);
            let mut g = inner(core);
            g.agents.get_mut(a).filter(|h| is_account_hold(h) && !h.is_due(now)).map(|h| {
                h.until_ms = Some(now.saturating_sub(usage::RESUME_SLACK_MS));
                h.rehold_count = 0;
            })
        };
        if changed.is_some() {
            persist(core, *a);
        }
    }
    let core = core.clone();
    tokio::spawn(async move {
        // Those with nothing to go on with (off, or idle when the hold came) ask no model: their holds end at once, and
        // nobody waits for them.
        let (wakes, rest): (Vec<AgentId>, Vec<AgentId>) = agents.into_iter().partition(|a| wakes(&core, *a));
        let one = |agent: AgentId| {
            resume_agent(&core, agent, why);
            inner(&core).resuming.remove(&agent);
        };
        rest.into_iter().for_each(one);
        for (i, agent) in wakes.into_iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(usage::RESUME_STAGGER_MS)).await;
            }
            one(agent);
        }
    });
}

/// Ending the agent's hold starts a turn: it runs, and is owed a "continue" or has messages waiting.
fn wakes(core: &Core, agent: AgentId) -> bool {
    let on = takes(core, agent).is_some();
    let g = inner(core);
    on && (g.owed.contains(&agent) || g.later.contains_key(&agent) || g.agents.get(&agent).is_some_and(|h| !h.queued.is_empty()))
}

/// The agent's actor runs and may start a turn now (not while mlcd is quiesced, or its workflow has it wait).
fn takes(core: &Core, agent: AgentId) -> Option<Arc<crate::core::AgentRt>> {
    let rt = core.agent_rt(agent).filter(|rt| rt.handle.is_alive() && !crate::workflow::stands(core, agent))?;
    let info = core.agent_info(agent).ok()?;
    (!crate::quiesce::is_quiesced(core) && core.can_take(&info, &info.state)).then_some(rt)
}

/// Clear the agent's hold; tell it to continue when its work stopped there; deliver what was parked, in order.
/// While quiesced (or shutting down) nothing happens: the hold stays and the timer comes back to it. An agent that is
/// offline keeps both for when it comes online ([`came_online`]), and the room is told so.
fn resume_agent(core: &Core, agent: AgentId, why: Ended) {
    if core.is_shutting_down() || crate::quiesce::is_quiesced(core) {
        return;
    }
    let rt = takes(core, agent);
    let (hold, parked, later, owed) = {
        let mut g = inner(core);
        let Some(h) = g.agents.remove(&agent) else { return };
        let owed = g.owed.contains(&agent);
        if rt.is_some() {
            g.owed.remove(&agent);
            // Older than this hold's: what an earlier hold kept while the agent was offline.
            let later = g.later.remove(&agent).unwrap_or_default();
            (h, g.parked.remove(&agent).unwrap_or_default(), later, owed)
        } else {
            if !h.queued.is_empty() {
                let kept = g.later.entry(agent).or_default();
                kept.retain(|m| !h.queued.contains(m));
                kept.extend(h.queued.iter().copied());
            }
            (h, Vec::new(), Vec::new(), owed)
        }
    };
    persist(core, agent);
    let Ok(info) = core.agent_info(agent) else { return };
    core.publish_meta(agent);
    let Some(rt) = rt else {
        // In error, with its actor gone: the messages bring it back.
        if !hold.queued.is_empty() && core.can_take(&info, &core.effective_state(&info)) {
            return core.revive(agent, info.room);
        }
        if owed || !hold.queued.is_empty() {
            post(core, info.category, info.room, &later_notice(&info.spec.name, why, owed, hold.queued.len(), crate::workflow::stands(core, agent)));
            tracing::info!(agent = %agent, queued = hold.queued.len(), owed, "usage: hold ended while the agent cannot go on; kept for when it can");
        }
        return;
    };
    if owed || !hold.queued.is_empty() || !later.is_empty() {
        let text = why.notice(now(core), &local_offset_secs);
        let notice = post(core, info.category, info.room, &text);
        if owed && !core.send_with_fork_context(&rt, text, |text| AgentCommand::UserMessage { text, author: Author::System, message: Some(notice.id) }) {
            // It stopped meanwhile: it continues when it comes online.
            set_owed(core, agent);
        }
    }
    for id in later.iter().chain(hold.queued.iter().filter(|m| !later.contains(m))) {
        redeliver(core, &info, *id, parked.iter().find(|p| p.message == *id));
    }
    tracing::info!(agent = %agent, queued = hold.queued.len(), owed, "usage: hold ended, the agent continues");
}

/// What the room is told when a hold ends while its agent is offline, or (`stands`) its workflow has it wait.
fn later_notice(name: &str, why: Ended, owed: bool, queued: usize, stands: bool) -> String {
    let head = match why {
        Ended::Owner => "Resumed",
        Ended::Reset => "The limit reset",
        Ended::Early { .. } => "The limit was reset early",
    };
    let messages = match queued {
        0 => String::new(),
        1 => "the message that came meanwhile".to_string(),
        n => format!("the {n} messages that came meanwhile"),
    };
    let (is, when) = if stands { ("waits for its turn in its workflow", "when that comes") } else { ("is offline", "when it is brought online") };
    let then = match (owed, queued) {
        (true, 0) => format!("it continues {when}."),
        (true, _) => format!("it continues, and gets {messages}, {when}."),
        (false, 1) => format!("{messages} is handed over {when}."),
        (false, _) => format!("{messages} are handed over {when}."),
    };
    format!("{head}, but {} {is}: {then}", at_name(name))
}

/// An agent came online (the owner's or the Chordinator's "on", a restart, mlcd's start), or its workflow has it go on: the continue and the
/// messages a hold kept for it while it was offline are handed over now, the continue first. Nothing while it is
/// still held (the resume does it).
pub(crate) fn came_online(core: &Core, agent: AgentId) {
    {
        let g = inner(core);
        let waiting = g.owed.contains(&agent) || g.later.contains_key(&agent);
        if !waiting || g.agents.contains_key(&agent) || g.resuming.contains(&agent) {
            return;
        }
    }
    let Some(rt) = takes(core, agent) else { return };
    let Ok(info) = core.agent_info(agent) else { return };
    let (owed, later, parked) = {
        let mut g = inner(core);
        if g.agents.contains_key(&agent) {
            return;
        }
        (g.owed.remove(&agent), g.later.remove(&agent).unwrap_or_default(), g.parked.remove(&agent).unwrap_or_default())
    };
    persist(core, agent);
    if owed {
        let notice = post(core, info.category, info.room, usage::CONTINUED_ONLINE_NOTICE);
        if !core.send_with_fork_context(&rt, usage::CONTINUED_ONLINE_NOTICE.to_string(), |text| AgentCommand::UserMessage { text, author: Author::System, message: Some(notice.id) }) {
            set_owed(core, agent);
        }
    }
    for id in &later {
        redeliver(core, &info, *id, parked.iter().find(|p| p.message == *id));
    }
    tracing::info!(agent = %agent, queued = later.len(), owed, "usage: the agent came online and continues after its hold");
}

/// Keep `msg` for an agent that cannot take it now (it is off, its actor is gone, mlcd is quiesced) until it can
/// ([`came_online`]).
pub(crate) fn keep(core: &Core, agent: AgentId, msg: &Message, text: &str, role: &MentionRole, mentioned: &[MentionedAgent], memory: &[MemoryId]) {
    {
        let mut g = inner(core);
        let later = g.later.entry(agent).or_default();
        if later.contains(&msg.id) {
            return;
        }
        later.push(msg.id);
        g.parked.entry(agent).or_default().push(Parked { message: msg.id, text: text.to_string(), role: role.clone(), mentioned: mentioned.to_vec(), memory: memory.to_vec() });
    }
    persist(core, agent);
}

/// `Resume` after a quiesce: what was kept meanwhile for agents that run is handed over.
pub(crate) fn resume_quiesced(core: &Core) {
    let waiting: Vec<AgentId> = inner(core).later.keys().copied().collect();
    waiting.into_iter().for_each(|a| came_online(core, a));
}

/// Hand a parked message over again, the way it first came.
fn redeliver(core: &Core, info: &AgentInfo, id: MessageId, parked: Option<&Parked>) {
    let Some(msg) = core.live_message(id).or_else(|| core.store.get_message(id).ok().flatten()) else {
        tracing::debug!("usage: parked message {id} is gone");
        return;
    };
    core.dispatched.release(id, info.id);
    let handed = match parked {
        Some(p) => core.deliver(info, &msg, &p.text, p.role.clone(), p.mentioned.clone(), p.memory.clone()),
        // Its routing was lost: as "Bring online" would hand it over (a scheduled run's output keeps its warning).
        None if msg.author == Author::System => {
            let text = format!("{}\n\n{}", crate::schedules::UNTRUSTED_NOTE, msg.text());
            core.deliver(info, &msg, &text, MentionRole::Routed, Vec::new(), Vec::new())
        }
        None => core.deliver_existing(info, &msg),
    };
    if !handed {
        tracing::info!(agent = %info.id, message = %id, "usage: a parked message was not handed over (the agent is offline); it stays in the room");
    }
}

/// End the agent's hold without continuing: its parked messages (and those an earlier hold kept for when it comes
/// online) stay in the room, undelivered. Answers which these are.
fn cancel_agent(core: &Core, agent: AgentId) -> Vec<MessageId> {
    let (hold, mut dropped) = {
        let mut g = inner(core);
        let Some(h) = g.agents.remove(&agent) else { return Vec::new() };
        g.owed.remove(&agent);
        g.parked.remove(&agent);
        (h, g.later.remove(&agent).unwrap_or_default())
    };
    persist(core, agent);
    dropped.retain(|m| !hold.queued.contains(m));
    dropped.extend(hold.queued.iter().copied());
    for m in &dropped {
        core.dispatched.release(*m, agent);
    }
    let Ok(info) = core.agent_info(agent) else { return dropped };
    core.publish_meta(agent);
    let text = match dropped.len() {
        0 => return dropped,
        1 => "Hold ended without continuing: the message that came meanwhile was not handed over (it stays here).".to_string(),
        n => format!("Hold ended without continuing: the {n} messages that came meanwhile were not handed over (they stay here)."),
    };
    post(core, info.category, info.room, &text);
    dropped
}

/// `ResumeHold`: end the named holds now and continue. A provider that still refuses holds again.
pub(super) async fn resume_request(core: &Arc<Core>, agent: Option<AgentId>, provider: Option<ProviderId>) -> RpcResult<()> {
    // Quiesce wins: no turn may start while mlcd waits to restart.
    crate::quiesce::refuse_if_quiesced(core)?;
    let (accounts, agents) = targets(core, agent, provider, true).await?;
    let mut list = Vec::new();
    for key in &accounts {
        list.extend(end_account(core, key, true));
    }
    for a in agents {
        if !list.contains(&a) {
            list.push(a);
        }
    }
    spawn_resumes(core, list, Ended::Owner);
    Ok(())
}

/// `CancelHold`: end the named holds without continuing.
pub(super) async fn cancel_request(core: &Arc<Core>, agent: Option<AgentId>, provider: Option<ProviderId>) -> RpcResult<()> {
    let (accounts, agents) = targets(core, agent, provider, false).await?;
    let mut list = Vec::new();
    for key in &accounts {
        list.extend(end_account(core, key, true));
    }
    for a in agents {
        if !list.contains(&a) {
            list.push(a);
        }
    }
    for a in list {
        let dropped = cancel_agent(core, a);
        crate::spawn::pause_cancelled(core, a, &dropped);
    }
    Ok(())
}

/// The holds a `ResumeHold` / `CancelHold` names: accounts (with every agent on them) and agents' own holds.
/// * `agent`: its hold. An account's hold is the account's: it ends for every agent on it (the agent alone would be
///   held again by its next message).
/// * `provider`: every hold of that provider. Neither: every hold.
///
/// Resuming leaves out an agent still over its cap (named, it is an error that says to raise the cap first).
async fn targets(core: &Arc<Core>, agent: Option<AgentId>, provider: Option<ProviderId>, resuming: bool) -> RpcResult<(Vec<Key>, Vec<AgentId>)> {
    if let Some(a) = agent {
        let info = core.agent_info(a)?;
        let own = inner(core).agents.get(&a).cloned();
        return match own {
            Some(h) if is_account_hold(&h) => Ok((vec![(h.provider.clone(), h.account.clone())], vec![a])),
            Some(h) => {
                if resuming
                    && h.reason == HoldReason::SpendCap
                    && let Some(still) = caps::over(core, a)
                {
                    return Err(RpcError::bad_request(format!(
                        "{} is still over its cap ({still}): raise the cap first, then resume it",
                        at_name(&info.spec.name)
                    )));
                }
                Ok((Vec::new(), vec![a]))
            }
            None => {
                let account = account_of(core, &info.spec.provider, info.spec.tuning.key.as_deref()).await;
                let key = (info.spec.provider.clone(), account);
                let held = inner(core).accounts.contains_key(&key);
                Ok((if held { vec![key] } else { Vec::new() }, Vec::new()))
            }
        };
    }
    let wanted = |p: &ProviderId| provider.as_ref().is_none_or(|q| q == p);
    let (accounts, own) = {
        let g = inner(core);
        let accounts: Vec<Key> = g.accounts.keys().filter(|k| wanted(&k.0)).cloned().collect();
        let own: Vec<(AgentId, UsageHold)> = g.agents.iter().filter(|(_, h)| wanted(&h.provider)).map(|(a, h)| (*a, h.clone())).collect();
        (accounts, own)
    };
    let mut agents = Vec::new();
    for (a, h) in own {
        if is_account_hold(&h) && accounts.contains(&(h.provider.clone(), h.account.clone())) {
            continue;
        }
        if resuming && h.reason == HoldReason::SpendCap && caps::over(core, a).is_some() {
            continue;
        }
        agents.push(a);
    }
    Ok((accounts, agents))
}

// ───────────────────────────────── words ─────────────────────────────────

/// A system notice in a room.
pub(super) fn post(core: &Core, category: CategoryId, room: Room, text: &str) -> Message {
    let msg = text_message(category, room, Author::System, text);
    core.publish(Event::MessageCreated(msg.clone()));
    msg
}

/// Who a person pays for a provider, in usage words (as the agent's own notice and the app say it): "Claude" (Claude
/// Code), "ChatGPT" (the ChatGPT sign-in), else the provider's own name.
fn payer_name(provider: &ProviderId) -> String {
    match provider {
        ProviderId::ClaudeCode => "Claude".into(),
        ProviderId::OpenAi => "ChatGPT".into(),
        other => other.display_name(),
    }
}

/// "Claude's", "Fireworks'".
fn possessive(name: &str) -> String { if name.ends_with('s') { format!("{name}'") } else { format!("{name}'s") } }

/// "Claude's 5-hour limit", "ChatGPT's limit".
fn limit_name(h: &UsageHold) -> String {
    let who = possessive(&payer_name(&h.provider));
    match h.window.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => format!("{who} {w} limit"),
        None => format!("{who} limit"),
    }
}

/// When it resumes by itself: "at 2:00 pm" today, "Fri 2:00 pm" within six days, "Dec 26, 2:00 pm" later (the
/// reset's local time, as the agent's notice and the app show it), "in about a minute" once the reset passed (mlcd
/// resumes a minute after it). `None`: it does not resume by itself.
fn resumes(h: &UsageHold, now: u64, offset: &impl Fn(u64) -> i64) -> Option<String> {
    let t = h.until_ms.filter(|_| h.auto_resumes())?;
    if t <= now {
        return Some("in about a minute".into());
    }
    let clock = clock_text(t, now, offset);
    Some(if day(t, offset(t)) == day(now, offset(now)) { format!("at {clock}") } else { clock })
}

/// "; it resumes by itself at 2:00 pm." or what the owner has to do.
fn when(h: &UsageHold, now: u64, offset: &impl Fn(u64) -> i64) -> String {
    match (resumes(h, now, offset), &h.note) {
        (Some(r), _) => format!("; it resumes by itself {r}."),
        (None, Some(note)) => format!(". {note}"),
        (None, None) => "; resume it when the limit has room.".into(),
    }
}

/// One line for the room about a held agent.
pub(super) fn describe(name: &str, h: &UsageHold, now: u64) -> String { describe_in(name, h, now, &local_offset_secs) }

fn describe_in(name: &str, h: &UsageHold, now: u64, offset: &impl Fn(u64) -> i64) -> String {
    let who = at_name(name);
    match h.reason {
        HoldReason::SpendCap => format!("{who}: {}. Raise its cap, then resume it.", h.note.as_deref().unwrap_or("Stopped at its spending cap")),
        HoldReason::PauseOnWarning => format!("{who} is paused near {} (pause on warning){}", limit_name(h), when(h, now, offset)),
        HoldReason::LimitReached => format!("{who} is waiting for {}{}", limit_name(h), when(h, now, offset)),
        HoldReason::Other => match (&h.note, resumes(h, now, offset)) {
            (Some(note), Some(r)) => format!("{who} is paused: {note}; it goes on by itself {r}."),
            _ => format!("{who} is on hold{}", when(h, now, offset)),
        },
    }
}

/// What a turn of a held agent ends with ("Paused: Claude's 5-hour limit. Resumes at 2:00 pm.").
pub(super) fn refusal(h: &UsageHold, now: u64) -> String { refusal_in(h, now, &local_offset_secs) }

fn refusal_in(h: &UsageHold, now: u64, offset: &impl Fn(u64) -> i64) -> String {
    let head = match h.reason {
        HoldReason::SpendCap => return h.note.clone().unwrap_or_else(|| "Stopped at its spending cap".into()),
        HoldReason::PauseOnWarning => format!("Paused near {} (pause on warning)", limit_name(h)),
        HoldReason::LimitReached => format!("Paused: {}", limit_name(h)),
        HoldReason::Other => "Paused".to_string(),
    };
    match resumes(h, now, offset) {
        Some(r) => format!("{head}. Resumes {r}."),
        None => format!("{head}. It waits for you to resume it."),
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

fn secs(ms: u64) -> i64 { i64::try_from(ms / 1000).unwrap_or(i64::MAX / 2) }

fn day(ms: u64, offset: i64) -> i64 { secs(ms).saturating_add(offset).div_euclid(86_400) }

/// "2:00 pm" today, "Fri 2:00 pm" within six days, else "Dec 26, 2:00 pm".
fn clock_text(at: u64, now: u64, offset: &impl Fn(u64) -> i64) -> String {
    let off = offset(at);
    let t = mlc_protocol::cron::CivilTime::from_unix(secs(at), off);
    let (hour, half) = match t.hour {
        0 => (12, "am"),
        h @ 1..=11 => (h, "am"),
        12 => (12, "pm"),
        h => (h - 12, "pm"),
    };
    let time = format!("{hour}:{:02} {half}", t.minute);
    match day(at, off) - day(now, offset(now)) {
        0 => time,
        -6..=6 => format!("{} {time}", WEEKDAYS[t.weekday as usize % 7]),
        _ => format!("{} {}, {time}", MONTHS[(t.month as usize + 11) % 12], t.day),
    }
}

/// Seconds east of UTC on this Mac at `at_ms` (0, UTC, when the zone cannot be read).
fn local_offset_secs(at_ms: u64) -> i64 {
    let t = secs(at_ms) as libc::time_t;
    // SAFETY: a zeroed `tm` is a valid value; `localtime_r` writes only into it and both pointers outlive the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok { tm.tm_gmtoff as i64 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3_600_000;
    /// Thu 2026-12-17 10:00 UTC.
    const NOW: u64 = 1_797_501_600_000;

    fn utc(_: u64) -> i64 { 0 }

    fn hold(reason: HoldReason, until: Option<u64>) -> UsageHold {
        let mut h = UsageHold::new(ProviderId::ClaudeCode, usage::SUBSCRIPTION, reason, NOW);
        h.until_ms = until;
        h
    }

    #[test]
    fn a_held_agent_is_described_with_the_limit_and_when_it_resumes() {
        let mut h = hold(HoldReason::LimitReached, Some(NOW + 4 * H));
        h.window = Some("5-hour".into());
        assert_eq!(describe_in("Alice", &h, NOW, &utc), "@alice is waiting for Claude's 5-hour limit; it resumes by itself at 2:00 pm.");
        assert_eq!(refusal_in(&h, NOW, &utc), "Paused: Claude's 5-hour limit. Resumes at 2:00 pm.");
        h.rehold_count = usage::MAX_AUTO_REHOLDS;
        h.note = Some("It was held again 3 times right after the reset, so it waits for you.".into());
        assert!(describe_in("Alice", &h, NOW, &utc).ends_with("limit. It was held again 3 times right after the reset, so it waits for you."));
        assert_eq!(refusal_in(&h, NOW, &utc), "Paused: Claude's 5-hour limit. It waits for you to resume it.");
        let mut cap = hold(HoldReason::SpendCap, None);
        cap.note = Some(usage::cap_notice(5_000_000, 5_030_000));
        assert_eq!(describe("Bob", &cap, NOW), "@bob: Stopped at its $5.00 cap: $5.03 spent. Raise its cap, then resume it.");
        assert_eq!(refusal(&cap, NOW), "Stopped at its $5.00 cap: $5.03 spent");
        // Who is paid, as the agent's notice and the app name them.
        let mut gpt = hold(HoldReason::PauseOnWarning, Some(NOW + 2 * H + 90_000));
        gpt.provider = ProviderId::OpenAi;
        gpt.window = Some("weekly".into());
        assert_eq!(refusal_in(&gpt, NOW, &utc), "Paused near ChatGPT's weekly limit (pause on warning). Resumes at 12:01 pm.");
        let mut other = hold(HoldReason::LimitReached, Some(NOW + 3 * H));
        other.provider = ProviderId::Custom("Fireworks".into());
        other.window = Some("  ".into());
        assert_eq!(refusal_in(&other, NOW, &utc), "Paused: Fireworks' limit. Resumes at 1:00 pm.");
    }

    #[test]
    fn a_reset_on_another_day_names_the_day() {
        let at = |until: u64| refusal_in(&hold(HoldReason::LimitReached, Some(until)), NOW, &utc);
        assert_eq!(at(NOW + 24 * H), "Paused: Claude's limit. Resumes Fri 10:00 am.");
        assert_eq!(at(NOW + 14 * H), "Paused: Claude's limit. Resumes Fri 12:00 am.");
        assert_eq!(at(NOW + 9 * 24 * H), "Paused: Claude's limit. Resumes Dec 26, 10:00 am.");
        // The reset passed: mlcd resumes it within the minute.
        assert_eq!(at(NOW - 1_000), "Paused: Claude's limit. Resumes in about a minute.");
        let mut h = hold(HoldReason::LimitReached, Some(NOW + 24 * H));
        h.window = Some("weekly".into());
        assert_eq!(describe_in("Alice", &h, NOW, &utc), "@alice is waiting for Claude's weekly limit; it resumes by itself Fri 10:00 am.");
        // The local zone is the Mac's: west of UTC the same reset is earlier in the day.
        let new_york = |_: u64| -5 * 3600;
        assert_eq!(refusal_in(&hold(HoldReason::LimitReached, Some(NOW + 4 * H)), NOW, &new_york), "Paused: Claude's limit. Resumes at 9:00 am.");
    }
}
