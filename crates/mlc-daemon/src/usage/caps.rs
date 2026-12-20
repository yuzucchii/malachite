//! Dollar caps (docs/specs/usage.md §1, §4): per agent, per swarm (a spawn tree: its root and everything the root
//! spawned, together), and a default for every API-metered agent without its own. Reaching one stops the agent with a
//! cap hold and no reset time ("Stopped at its $5.00 cap: $5.03 spent"); raising the cap and resuming continues.
//! Subscriptions have no dollars and no caps, unless their sessions ran on an API key and booked dollars (Claude Code
//! with an Anthropic key).

use super::{API_KEY_ACCOUNT, account_of, holds, inner, is_subscription, now, pays_per_token};
use crate::core::{Core, RpcResult};
use mlc_protocol::usage::{self, CapScope, HoldReason, SpendCaps, UsageHold};
use mlc_protocol::*;
use std::collections::HashMap;
use std::sync::Arc;

/// Steps followed up a spawn tree (a parent loop in damaged data must not hang the check).
const MAX_DEPTH: usize = 64;

/// The refusal of a cap of nothing.
pub(crate) const ZERO_CAP: &str = "A $0.00 cap would stop the agent before its first step: give an amount, or remove the cap.";

/// The caps (read once; `SetSpendCap` replaces them).
pub(super) fn caps(core: &Core) -> SpendCaps {
    if let Some(c) = &inner(core).caps {
        return c.clone();
    }
    let c = SpendCaps::from_setting(core.store.get_setting(usage::settings::CAPS).ok().flatten().as_ref());
    inner(core).caps = Some(c.clone());
    c
}

/// The root of `agent`'s spawn tree.
fn root_of(parents: &HashMap<AgentId, Option<AgentId>>, agent: AgentId) -> AgentId {
    let mut at = agent;
    for _ in 0..MAX_DEPTH {
        match parents.get(&at).copied().flatten() {
            Some(p) if parents.contains_key(&p) => at = p,
            _ => break,
        }
    }
    at
}

fn swarm_notice(cap: u64, spent: u64) -> String {
    format!("Stopped at its swarm's {} cap: {} spent", usage::format_usd(cap), usage::format_usd(spent))
}

/// The cap `agent` has reached, if any: the note, and the agents it stops (the agent, or its whole swarm).
fn breach(core: &Core, agent: AgentId) -> Option<(String, Vec<AgentId>)> {
    let caps = caps(core);
    if caps.is_empty() {
        return None;
    }
    let infos = core.list_agents(None).ok()?;
    let me = infos.iter().find(|i| i.id == agent)?;
    if !pays_per_token(me) {
        return None;
    }
    let spent = me.meta.spend.micro_usd;
    if let Some(cap) = caps.agent_cap(&agent)
        && spent >= cap
    {
        return Some((usage::cap_notice(cap, spent), vec![agent]));
    }
    if caps.swarms.is_empty() {
        return None;
    }
    let parents: HashMap<AgentId, Option<AgentId>> = infos.iter().map(|i| (i.id, i.meta.parent)).collect();
    let root = root_of(&parents, agent);
    let cap = *caps.swarms.get(&root)?;
    let members: Vec<&AgentInfo> = infos.iter().filter(|i| root_of(&parents, i.id) == root).collect();
    let spent = members.iter().map(|i| i.meta.spend.micro_usd).fold(0u64, u64::saturating_add);
    (spent >= cap).then(|| (swarm_notice(cap, spent), members.iter().filter(|i| pays_per_token(i)).map(|i| i.id).collect()))
}

/// The cap `agent` is still over ("Stopped at its $5.00 cap: $5.03 spent"), if any.
pub(super) fn over(core: &Core, agent: AgentId) -> Option<String> { breach(core, agent).map(|(note, _)| note) }

/// Stop `agent` (and its swarm, for a swarm cap) when it has reached a cap; answers the note. Each agent stopped
/// gets one notice in its room.
pub(super) async fn enforce(core: &Arc<Core>, agent: AgentId) -> Option<String> {
    let (note, members) = breach(core, agent)?;
    let now = now(core);
    for id in members {
        // Already stopped at its cap: the hold keeps the note it stopped with.
        if inner(core).agents.get(&id).is_some_and(|h| h.reason == HoldReason::SpendCap) {
            continue;
        }
        let Ok(info) = core.agent_info(id) else { continue };
        // A subscription provider's agent pays per token only on an API key.
        let account = if is_subscription(&info.spec.provider) {
            API_KEY_ACCOUNT.to_string()
        } else {
            account_of(core, &info.spec.provider, info.spec.tuning.key.as_deref()).await
        };
        let mut hold = UsageHold::new(info.spec.provider.clone(), account, HoldReason::SpendCap, now);
        hold.note = Some(note.clone());
        let line = holds::describe(&info.spec.name, &hold, now);
        if holds::hold_agent(core, id, hold) {
            holds::post(core, info.category, info.room, &line);
        }
    }
    Some(note)
}

/// `SetSpendCap`. A swarm cap is kept under the tree's root (naming any agent of the tree sets it). A cap below what
/// is already spent stops those agents now; raising a cap does not resume anyone (Resume does).
pub(super) async fn set(core: &Arc<Core>, scope: CapScope, micro_usd: Option<u64>) -> RpcResult<()> {
    if micro_usd == Some(0) {
        // `mlc usage cap set` and Settings → Usage refuse it too; a client that sends it anyway gets the same answer.
        return Err(RpcError::bad_request(ZERO_CAP));
    }
    let scope = match scope {
        CapScope::Default => CapScope::Default,
        CapScope::Agent(a) => {
            core.agent_info(a)?;
            CapScope::Agent(a)
        }
        CapScope::Swarm(a) => {
            core.agent_info(a)?;
            let infos = core.list_agents(None)?;
            let parents: HashMap<AgentId, Option<AgentId>> = infos.iter().map(|i| (i.id, i.meta.parent)).collect();
            CapScope::Swarm(root_of(&parents, a))
        }
    };
    let mut caps = caps(core);
    caps.set(&scope, micro_usd);
    let value = serde_json::to_value(&caps).map_err(|e| RpcError::internal(format!("the caps could not be written: {e}")))?;
    core.store.set_setting(usage::settings::CAPS, &value)?;
    inner(core).caps = Some(caps);
    // Removing a cap can bring a lower one into force (the default, the swarm's).
    let agents = core.list_agents(None)?;
    for a in agents.iter().filter(|a| pays_per_token(a) && a.meta.hold.is_none()) {
        enforce(core, a.id).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_of_a_spawn_tree_is_followed_up_and_a_loop_does_not_hang() {
        let (a, b, c, x) = (AgentId::new(), AgentId::new(), AgentId::new(), AgentId::new());
        let parents: HashMap<AgentId, Option<AgentId>> = [(a, None), (b, Some(a)), (c, Some(b)), (x, Some(AgentId::new()))].into_iter().collect();
        assert_eq!(root_of(&parents, c), a);
        assert_eq!(root_of(&parents, a), a);
        // A parent that is gone: the agent is its own root.
        assert_eq!(root_of(&parents, x), x);
        let looped: HashMap<AgentId, Option<AgentId>> = [(a, Some(b)), (b, Some(a))].into_iter().collect();
        let r = root_of(&looped, a);
        assert!(r == a || r == b);
    }

    #[test]
    fn a_swarm_stops_with_its_total() {
        assert_eq!(swarm_notice(20_000_000, 20_100_000), "Stopped at its swarm's $20.00 cap: $20.10 spent");
    }
}
