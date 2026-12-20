//! Turns a daemon restart cut short continue by themselves.
//!
//! On a graceful stop the daemon notes which agents were mid-turn (thinking, running a tool, waiting on the owner) in
//! the `restart.cut_short` setting; after a crash the agents whose streaming messages were left open count the same.
//! Once the agents are back, each of them is told, as the system in its own room, to continue where it stopped. A
//! restart then costs a pause, not a stalled agent nobody resumes.

use crate::core::Core;
use mlc_protocol::{AgentId, AgentState, Author, Event, Message};
use std::collections::BTreeSet;
use std::sync::Arc;

const KEY: &str = "restart.cut_short";

/// What a cut-short agent is told when it is back.
pub(crate) const CONTINUE: &str = "Malachite restarted while you were working, so your last turn was cut short. \
Continue where you stopped; do not repeat finished steps. A command that was waiting for the owner's approval was \
cancelled: ask again if you still need it.";

fn mid_turn(s: &AgentState) -> bool {
    matches!(s, AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. })
}

/// Before the agents are stopped: remember the ones mid-turn.
pub(crate) fn note(core: &Core) {
    let ids: Vec<AgentId> = core.list_agents(None).unwrap_or_default().into_iter().filter(|a| mid_turn(&a.state)).map(|a| a.id).collect();
    if ids.is_empty() {
        return;
    }
    match serde_json::to_value(&ids) {
        Ok(v) => {
            if let Err(e) = core.store.set_setting(KEY, &v) {
                tracing::warn!("restart: could not note {} agent(s) mid-turn: {e}", ids.len());
            }
        }
        Err(e) => tracing::warn!("restart: {e}"),
    }
}

/// After the agents are restored: tell each cut-short one (noted at the stop, or the author of a message a crash left
/// streaming) to continue. Agents that are gone, stopped, finished or failed are left alone.
pub(crate) fn continue_cut_short(core: &Arc<Core>, interrupted: &[Message]) {
    let mut ids: BTreeSet<AgentId> = core
        .store
        .get_setting(KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<Vec<AgentId>>(v).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let _ = core.store.delete_setting(KEY);
    ids.extend(interrupted.iter().filter_map(|m| match m.author {
        Author::Agent(id) => Some(id),
        _ => None,
    }));
    for id in ids {
        let Ok(info) = core.agent_info(id) else { continue };
        if !matches!(info.state, AgentState::Idle) || core.agent_rt(id).is_none() {
            continue;
        }
        let msg = crate::agents::text_message(info.category, info.room, Author::System, CONTINUE);
        core.publish(Event::MessageCreated(msg.clone()));
        let reached = core.deliver(&info, &msg, CONTINUE, mlc_protocol::mention::MentionRole::Routed, Vec::new(), Vec::new());
        tracing::info!("restart: {} told to continue its cut-short turn (reached: {reached})", info.spec.name);
    }
}
