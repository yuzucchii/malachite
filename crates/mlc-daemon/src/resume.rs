//! Turns a daemon restart cut short continue by themselves.
//!
//! On a graceful stop the daemon notes which agents were mid-turn (thinking, running a tool, waiting on the owner) in
//! the `restart.cut_short` setting; after a crash the agents whose streaming messages were left open count the same.
//! Once the agents are back, each of them is told, as the system in its own room, to continue where it stopped. A
//! restart then costs a pause, not a stalled agent nobody resumes.
//!
//! What an agent was told in the system's name (this "continue", a workflow's report, a merge that waits) is kept as
//! `agent.<id>.told`: a chat agent's conversation is rebuilt from its room, where such a message looks like any
//! notice for people ([`notices`]), and the workflow engine reads there whether its report was taken ([`taken_at`]).
//! What a chat agent was asked, and whether it finished it, is kept as `agent.<id>.asks` ([`save_requests`]), and what
//! waits behind its running turn as `agent.<id>.waiting` ([`save_waiting`]): after a crash its agent does that too.
//! Requests that were reported as not done are kept as `agent.<id>.withdrawn` ([`withdraw_request`]).

use crate::core::Core;
use mlc_protocol::usage::CUT_SHORT_NOTICE as CONTINUE;
use mlc_protocol::{AgentId, AgentState, Author, Event, Message, MessageId, MessageStatus, Millis, Part, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

const KEY: &str = "restart.cut_short";
/// System messages remembered per agent (older ones have left the part of the room a conversation is rebuilt from).
const MAX_NOTICES: usize = 200;

fn mid_turn(s: &AgentState) -> bool {
    matches!(s, AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. })
}

/// An agent that worked when the stop began.
pub(crate) struct Working {
    agent: AgentId,
    /// A message waited that no turn had taken: it is dropped with the actor.
    queued: bool,
}

fn write_note(core: &Core, ids: &[AgentId]) {
    let stored = if ids.is_empty() {
        core.store.delete_setting(KEY).map(|_| ())
    } else {
        serde_json::to_value(ids).map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(KEY, &v))
    };
    if let Err(e) = stored {
        tracing::warn!("restart: could not note {} agent(s) mid-turn: {e}", ids.len());
    }
}

/// Before the agents are stopped (and after the last message was handed out): remember the ones at work. Also one whose
/// turn has only begun, so that its state still reads idle, and one with a message waiting.
pub(crate) fn note(core: &Core) -> Vec<Working> {
    let working: Vec<Working> = core
        .agents
        .read()
        .values()
        .filter(|rt| rt.handle.is_alive() && (rt.handle.has_pending_input() || mid_turn(&rt.handle.info().state)))
        .map(|rt| Working { agent: rt.handle.id(), queued: rt.handle.queued() })
        .collect();
    write_note(core, &working.iter().map(|w| w.agent).collect::<Vec<_>>());
    working
}

/// The agents have stopped: a turn that came to its own end meanwhile was not cut short, and asking its agent to
/// continue would be a request for nothing.
pub(crate) fn note_cut(core: &Core, working: &[Working]) {
    let cut: Vec<AgentId> = working
        .iter()
        .filter(|w| {
            let ended = core.agent_info(w.agent).and_then(|i| core.history(i.room, None, 20)).is_ok_and(|msgs| {
                msgs.iter().rev().find(|m| m.author == Author::Agent(w.agent)).is_some_and(|m| m.status == MessageStatus::Complete)
            });
            w.queued || !ended
        })
        .map(|w| w.agent)
        .collect();
    write_note(core, &cut);
}

// ───────────────────────────────── what agents were told ─────────────────────────────────

/// Each change of a list is read, changed and written in one step.
static NOTICES: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// A system message the agent was given, or is owed.
#[derive(Serialize, Deserialize)]
struct Notice {
    message: MessageId,
    /// When a turn of the agent first had it in its conversation; 0: it is owed.
    ms: Millis,
    /// The model got the text the room shows. Not so for the output of a scheduled command, which is handed over with
    /// a warning about its source: it does not come back into the conversation without it.
    #[serde(default)]
    as_shown: bool,
}

fn notices_key(agent: AgentId) -> String { format!("agent.{agent}.told") }

/// Until December 2026 this list was kept under the key of the words that wait for an agent that is off
/// (`mlc_protocol::skills::notices_setting_key`), and each of the two threw the other's entries away. What is still there
/// goes where it belongs. Before the agents are back.
pub(crate) fn split_notices(core: &Core) {
    let rows = core.store.list_settings_of("agent.", ".notices").unwrap_or_else(|e| {
        tracing::warn!("read what agents were told: {e}");
        Vec::new()
    });
    for (key, value) in rows {
        let (Some(agent), serde_json::Value::Array(items)) = (key.strip_suffix(".notices"), value) else { continue };
        let (told, waiting): (Vec<_>, Vec<_>) = items.into_iter().partition(|i| i.is_object());
        if told.is_empty() {
            continue;
        }
        let to = format!("{agent}.told");
        let moved = core.store.get_setting(&to).and_then(|have| match have {
            Some(_) => Ok(()), // moved already
            None => core.store.set_setting(&to, &told.into()),
        });
        let left = moved.and_then(|()| if waiting.is_empty() { core.store.delete_setting(&key).map(|_| ()) } else { core.store.set_setting(&key, &waiting.into()) });
        if let Err(e) = left {
            tracing::warn!("move what {agent} was told: {e}");
        }
    }
}

fn read_notices(core: &Core, agent: AgentId) -> Vec<Notice> {
    core.store.get_setting(&notices_key(agent)).ok().flatten().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

fn write_notices(core: &Core, agent: AgentId, mut all: Vec<Notice>) {
    let old = all.len().saturating_sub(MAX_NOTICES);
    all.drain(..old);
    let stored = serde_json::to_value(&all).map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(&notices_key(agent), &v));
    if let Err(e) = stored {
        tracing::warn!("agent {agent:?}: could not remember what it was told: {e}");
    }
}

/// `agent` has to read the system message `message` of its room (posted in these words) and has not yet. Whoever says
/// this hands it over too; a conversation that is built from the room before that has it already.
pub(crate) fn owe(core: &Core, agent: AgentId, message: MessageId) {
    let _one = NOTICES.lock();
    let mut all = read_notices(core, agent);
    if all.iter().all(|n| n.message != message) {
        all.push(Notice { message, ms: 0, as_shown: true });
        write_notices(core, agent, all);
    }
}

/// A turn of `agent` begins on the system message `message`, handed over as `text`.
pub(crate) fn notice_taken(core: &Core, agent: AgentId, message: MessageId, text: &str) {
    let as_shown = core.store.get_message(message).ok().flatten().is_some_and(|m| m.text() == text);
    let _one = NOTICES.lock();
    let mut all = read_notices(core, agent);
    all.retain(|n| n.message != message);
    all.push(Notice { message, ms: now_ms(), as_shown });
    write_notices(core, agent, all);
}

/// The system messages that belong into the conversation of `agent`, which is being built from its room for the turn
/// that begins: those it was given in the words the room shows, and from now on also those it is owed. (One that is in
/// its mailbox already gets a turn of its own.)
pub(crate) fn notices(core: &Core, agent: AgentId) -> Vec<MessageId> {
    let _one = NOTICES.lock();
    let mut all = read_notices(core, agent);
    let mut read = false;
    for n in all.iter_mut().filter(|n| n.ms == 0 && !core.dispatched.has(n.message, agent)) {
        n.ms = now_ms();
        read = true;
    }
    let told = all.iter().filter(|n| n.as_shown && n.ms > 0).map(|n| n.message).collect();
    if read {
        write_notices(core, agent, all);
    }
    told
}

/// Since when `agent` has had the system message `message` in its conversation.
pub(crate) fn taken_at(core: &Core, agent: AgentId, message: MessageId) -> Option<Millis> {
    read_notices(core, agent).iter().find(|n| n.message == message && n.ms > 0).map(|n| n.ms)
}

fn requests_key(agent: AgentId) -> String { format!("agent.{agent}.asks") }

/// What `agent` was asked and what became of it, as its loop writes it down (`mlc-agent` `asks.rs`): a request that is
/// cut brings its files again when it goes on.
pub(crate) fn save_requests(core: &Core, agent: AgentId, requests: String) {
    if let Err(e) = core.store.set_setting(&requests_key(agent), &serde_json::Value::String(requests)) {
        tracing::warn!("agent {agent:?}: could not remember what it was asked: {e}");
    }
}

pub(crate) fn load_requests(core: &Core, agent: AgentId) -> Option<String> {
    core.store.get_setting(&requests_key(agent)).ok().flatten()?.as_str().map(str::to_string)
}

fn waiting_key(agent: AgentId) -> String { format!("agent.{agent}.waiting") }

/// The messages behind the running turn of `agent`, as its loop writes them down (`None`: nothing waits).
pub(crate) fn save_waiting(core: &Core, agent: AgentId, waiting: Option<String>) {
    let stored = match waiting {
        Some(w) => core.store.set_setting(&waiting_key(agent), &serde_json::Value::String(w)),
        None => core.store.delete_setting(&waiting_key(agent)).map(|_| ()),
    };
    if let Err(e) = stored {
        tracing::warn!("agent {agent:?}: could not remember what waits for it: {e}");
    }
}

pub(crate) fn load_waiting(core: &Core, agent: AgentId) -> Option<String> {
    core.store.get_setting(&waiting_key(agent)).ok().flatten()?.as_str().map(str::to_string)
}

/// After a crash: a message waited for `agent` that no turn has taken since, or it was between two answers.
fn left_waiting(core: &Core, agent: AgentId) -> bool {
    #[derive(Deserialize)]
    struct Waits {
        message: MessageId,
    }
    if load_requests(core, agent).is_some_and(|r| mlc_agent::was_going_on(&r)) {
        return true;
    }
    let Some(waiting) = load_waiting(core, agent).and_then(|w| serde_json::from_str::<Vec<Waits>>(&w).ok()) else { return false };
    let taken = load_requests(core, agent).and_then(|r| serde_json::from_str::<Vec<serde_json::Value>>(&r).ok()).unwrap_or_default();
    waiting.iter().any(|w| !taken.iter().any(|a| a.get("message") == Some(&serde_json::json!(w.message))))
}

fn withdrawn_key(agent: AgentId) -> String { format!("agent.{agent}.withdrawn") }

fn withdrawn(core: &Core, agent: AgentId) -> Vec<MessageId> {
    core.store.get_setting(&withdrawn_key(agent)).ok().flatten().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

/// Whoever sent `agent` the request `message` was told that it is not done: `agent` does not go on with it. It asks
/// before each turn ([`is_withdrawn`]), so it does not matter whether it runs now.
pub(crate) fn withdraw_request(core: &Core, agent: AgentId, message: MessageId) {
    let _one = NOTICES.lock();
    let mut all = withdrawn(core, agent);
    if all.contains(&message) {
        return;
    }
    all.push(message);
    let old = all.len().saturating_sub(MAX_NOTICES);
    all.drain(..old);
    let stored = serde_json::to_value(&all).map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(&withdrawn_key(agent), &v));
    if let Err(e) = stored {
        tracing::warn!("agent {agent:?}: could not take back a request (it may still be done): {e}");
    }
}

pub(crate) fn is_withdrawn(core: &Core, agent: AgentId, message: MessageId) -> bool { withdrawn(core, agent).contains(&message) }

/// Would `agent`, which makes media, have anything to do if it were told to go on?
pub(crate) fn has_unfinished(core: &Core, agent: AgentId) -> bool {
    load_requests(core, agent).is_none_or(|r| mlc_agent::has_unfinished(&r, &withdrawn(core, agent)))
}

/// The conversation of `agent` was cleared.
pub(crate) fn forget_requests(core: &Core, agent: AgentId) {
    save_waiting(core, agent, None);
    for key in [requests_key(agent), withdrawn_key(agent)] {
        if let Err(e) = core.store.delete_setting(&key) {
            tracing::debug!("forget what agent {agent:?} was asked: {e}");
        }
    }
}

/// The agent is gone.
pub(crate) fn forget(core: &Core, agent: AgentId) {
    forget_requests(core, agent);
    if let Err(e) = core.store.delete_setting(&notices_key(agent)) {
        tracing::debug!("forget what agent {agent:?} was told: {e}");
    }
}

/// The summary of the `finish_task` this message ran, when it had succeeded: the task was committed and over, and only
/// the words of the end were missing when mlcd went away.
pub(crate) fn finished_in(m: &Message) -> Option<String> {
    let ok = |id: &str| m.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id, is_error: false, .. } if call_id == id));
    m.parts.iter().rev().find_map(|p| match p {
        Part::ToolCall { call_id, name, input } if name.ends_with("finish_task") && ok(call_id) => Some(input.get("summary")?.as_str()?.to_string()),
        _ => None,
    })
}

/// After the agents are restored: tell each cut-short one (noted at the stop, or the author of a message a crash left
/// streaming) to continue. Agents that are gone, stopped, finished or failed are left alone. For one that had just
/// finished its task the end is said now, as its actor would have (a parent or a workflow waits for it).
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
    // Its turn had ended and the next one not begun, or the crash came before a word of it was shown.
    ids.extend(core.agents.read().keys().copied().filter(|a| left_waiting(core, *a)).collect::<Vec<_>>());
    // Those that had just finished their task, whether their turn was cut or had ended a moment before.
    let online: Vec<AgentId> = core.agents.read().keys().copied().collect();
    for id in online.into_iter().chain(ids.iter().copied()).collect::<BTreeSet<_>>() {
        let Ok(info) = core.agent_info(id) else { continue };
        let msgs = core.history(info.room, None, 20).unwrap_or_default();
        let Some(m) = msgs.iter().rev().find(|m| m.author == Author::Agent(id)) else { continue };
        let Some(summary) = finished_in(m) else { continue };
        // Its end was said before, and somebody deleted that message: not a second time.
        if !ids.remove(&id) && !crate::spawn::owes_finish(core, id, m.created_ms) {
            continue;
        }
        crate::spawn::watch(core);
        core.publish(Event::MessageCreated(crate::agents::text_message(info.category, info.room, Author::Agent(id), &crate::spawn::finish_text(&summary))));
        tracing::info!("restart: {} had finished its task", info.spec.name);
    }
    crate::spawn::restore_requests(core, &ids);
    let mut told = BTreeSet::new();
    for id in ids {
        let Ok(info) = core.agent_info(id) else { continue };
        if !matches!(info.state, AgentState::Idle) || core.agent_rt(id).is_none() {
            continue;
        }
        // Its workflow has it go on, one after the other and while there is room.
        if crate::workflow::room::works(core, &info) {
            continue;
        }
        let text = format!("{CONTINUE}{}", crate::spawn::still_open(core, id));
        let msg = crate::agents::text_message(info.category, info.room, Author::System, &text);
        core.publish(Event::MessageCreated(msg.clone()));
        let reached = core.deliver(&info, &msg, &text, mlc_protocol::mention::MentionRole::Routed, Vec::new(), Vec::new());
        tracing::info!("restart: {} told to continue its cut-short turn (reached: {reached})", info.spec.name);
        if reached {
            told.insert(id);
        }
    }
    crate::spawn::resume_requests(core, &told);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{CategoryId, ChannelId, Room};
    use serde_json::json;

    /// What an agent was told and what waits for it are two lists: neither takes the other away, and a list from the time
    /// when they shared a key is divided at the start.
    #[tokio::test]
    async fn what_was_told_and_what_waits_do_not_erase_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let store = mlc_store::Store::open(dir.path().join("t.db")).unwrap();
        let auth = mlc_auth::AuthManager::new(vec![], std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
        let core = Core::new(crate::config::DaemonConfig::with_data_dir(dir.path().join("data")), store, mlc_policy::Policy::new(), auth, Default::default());
        let (ann, bob) = (AgentId::new(), AgentId::new());
        let (first, second) = (MessageId::new(), MessageId::new());

        notice_taken(&core, ann, first, "continue");
        crate::skills::notices_push(&core, ann, "the owner took it back");
        notice_taken(&core, ann, second, "a report");
        assert!(taken_at(&core, ann, first).is_some() && taken_at(&core, ann, second).is_some());
        assert_eq!(crate::skills::notices_take(&core, ann), ["the owner took it back"]);
        assert!(taken_at(&core, ann, first).is_some());

        let shared = mlc_protocol::skills::notices_setting_key(bob);
        core.store.set_setting(&shared, &json!([{"message": first, "ms": 5, "as_shown": true}, "it waits"])).unwrap();
        split_notices(&core);
        assert_eq!(taken_at(&core, bob, first), Some(5));
        assert_eq!(core.store.get_setting(&shared).unwrap(), Some(json!(["it waits"])));
        core.store.set_setting(&shared, &json!([{"message": first, "ms": 5}])).unwrap();
        split_notices(&core);
        assert_eq!((core.store.get_setting(&shared).unwrap(), taken_at(&core, bob, first)), (None, Some(5)));
    }

    #[test]
    fn a_finish_counts_only_when_the_tool_had_succeeded() {
        let call = |id: &str, name: &str, summary: &str| Part::ToolCall { call_id: id.into(), name: name.into(), input: json!({"summary": summary}) };
        let result = |id: &str, is_error: bool| Part::ToolResult { call_id: id.into(), output: "x".into(), is_error };
        let of = |parts: Vec<Part>| {
            let mut m = crate::agents::text_message(CategoryId::nil(), Room::channel(ChannelId::nil()), Author::Agent(AgentId::new()), "");
            m.parts = parts;
            finished_in(&m)
        };
        assert_eq!(of(vec![call("a", "write_file", "no"), result("a", false), call("b", "finish_task", "Done."), result("b", false)]).as_deref(), Some("Done."));
        // Refused (the commit failed), or cut while it ran: the task goes on.
        assert_eq!(of(vec![call("b", "finish_task", "Done."), result("b", true)]), None);
        assert_eq!(of(vec![call("b", "finish_task", "Done.")]), None);
        assert_eq!(of(vec![call("a", "write_file", "no"), result("a", false)]), None);
    }
}
