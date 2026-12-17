//! Posting a message (docs/specs/agentic-ui.md, Parts 2–3): mentions, the
//! routing rule for messages that name no agent, and delivery to inboxes.
//!
//! * **The message is always kept.** It is stored and broadcast first;
//!   whatever happens to its mentions is reported per name
//!   ([`MentionOutcome`]) and for the rule ([`RouteOutcome`]).
//! * **Mentions** (`@name`, parsed by `mlc_protocol::mention`): each named
//!   agent of the project gets a [`Delivery`] (the text without the mention
//!   tokens plus `mentioned_by`). Offline or error → `Offline` (the UI offers
//!   "Bring online" = `AgentOn { deliver }`); no such agent → `Unknown` with an
//!   inline error. A message that names agents goes only to them: the rule
//!   and the room's own agents are skipped.
//! * **Chordinator + workers** in one message: the workers get it as
//!   `Addressed` (they execute), `@chordinator` as `Coordinator` (it only
//!   coordinates). Each agent gets a message **at most once**, whatever the
//!   path (mention, rule, "Bring online", the Chordinator's `assign_task`):
//!   [`Dispatched`] refuses a second delivery, so a hand-off to an agent the
//!   message already reached is refused. That is the "no double dispatch" rule.
//! * **The rule** for a message that names no agent, in order:
//!   1. `routing.toml` names a default agent for the channel → that agent;
//!   2. agents live in the room → them (an agent's room is its conversation);
//!   3. the text looks like a request (the pure heuristic
//!      `RoutingConfig::looks_like_request`) → the project's `@chordinator`;
//!   4. otherwise it stays chat.
//!
//!   `routing.toml` is read on every post (a small file, so edits apply at
//!   once). If it can't be parsed, steps 1 and 3 are skipped and the reason
//!   is shown (`Unavailable`).
//! * Nothing here reads project files, the code index or embeddings: routing
//!   looks at the message text, the agent list and `routing.toml` only.

use crate::agents::text_message;
use crate::core::{Core, RpcResult};
use crate::lifecycle::{is_builtin, is_builtin_name};
use mlc_agent::AgentCommand;
use mlc_protocol::mention::{self, Delivery, MentionOutcome, MentionRole, MentionedAgent, MentionedBy, PostResult};
use mlc_protocol::routing::{RouteDecision, RouteInput, RouteOutcome, RoutingConfig};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

/// Messages remembered by [`Dispatched`] (oldest forgotten first).
const DISPATCH_MEMORY: usize = 4096;

/// Agents each message reached, and the messages oldest first.
type Ledger = (HashMap<MessageId, Vec<AgentId>>, VecDeque<MessageId>);

/// Which agents each recent message reached: a message reaches an agent at
/// most once, whatever the path.
#[derive(Default)]
pub(crate) struct Dispatched {
    inner: Mutex<Ledger>,
}

impl Dispatched {
    /// Record that `message` reaches `agent`; false if it already did.
    pub fn claim(&self, message: MessageId, agent: AgentId) -> bool {
        let mut g = self.inner.lock();
        let (map, order) = &mut *g;
        let to = map.entry(message).or_insert_with(|| {
            order.push_back(message);
            Vec::new()
        });
        if to.contains(&agent) {
            return false;
        }
        to.push(agent);
        while order.len() > DISPATCH_MEMORY {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
        true
    }

    /// Has `message` reached `agent`?
    pub fn has(&self, message: MessageId, agent: AgentId) -> bool {
        self.inner.lock().0.get(&message).is_some_and(|v| v.contains(&agent))
    }
}

/// `@handle` of an agent.
pub(crate) fn at_name(name: &str) -> String { format!("@{}", mention::handle(name)) }

/// `$MLC_HOME/routing.toml` of this daemon.
pub(crate) fn routing_file_in(cfg: &crate::config::DaemonConfig) -> PathBuf { cfg.data_dir.join("routing.toml") }

/// [`routing_file_in`] of the running daemon.
pub(crate) fn routing_file(core: &Core) -> PathBuf { routing_file_in(&core.cfg) }

/// The routing rule (defaults when the file is missing).
pub(crate) fn routing_config(core: &Core) -> Result<RoutingConfig, String> {
    let path = routing_file(core);
    match std::fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).map_err(|e| format!("{} can't be read: {}", path.display(), e.message())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RoutingConfig::default()),
        Err(e) => Err(format!("{} can't be read: {e}", path.display())),
    }
}

/// Why an agent can't take a message now, with the command that fixes it.
fn not_online_reason(info: &AgentInfo, state: &AgentState) -> String {
    let at = at_name(&info.spec.name);
    match state {
        AgentState::Failed { error } => format!("{} stopped on an error ({error}). Retry with `/agent on {at}`.", info.spec.name),
        _ => format!("{} is offline and did not get this message. Bring it online with `/agent on {at}`.", info.spec.name),
    }
}

impl Core {
    /// How people name a room: `#general`, or `#forum › post title`.
    pub(crate) fn room_label(&self, room: Room) -> Option<String> {
        let ch = self.channel(room.channel).ok()?;
        match room.thread {
            None => Some(format!("#{}", ch.name)),
            Some(t) => {
                let title = self.store.get_thread(t).ok().flatten().map(|t| t.title).unwrap_or_else(|| "a post".into());
                Some(format!("#{} › {title}", ch.name))
            }
        }
    }

    /// Post as the human (`PostMessage`, and `SendMessage` with `notices`):
    /// keep the message, then route it (see the module docs). With `notices`,
    /// mentions and routes that reached nobody also get a system notice in the
    /// room (old clients don't show the outcomes).
    pub(crate) fn post_human(&self, room: Room, text: &str, notices: bool) -> RpcResult<PostResult> {
        if text.trim().is_empty() {
            return Err(RpcError::bad_request("message text is empty"));
        }
        let category = self.room_category(room)?;
        let message = text_message(category, room, Author::Human, text);
        self.publish(Event::MessageCreated(message.clone()));
        let (mentions, route) = self.route_message(&message);
        if notices {
            let mut lines: Vec<String> = mentions
                .iter()
                .filter_map(|o| match o {
                    MentionOutcome::Routed { .. } => None,
                    MentionOutcome::Offline { agent, .. } => {
                        let info = self.agent_info(*agent).ok()?;
                        Some(not_online_reason(&info, &self.effective_state(&info)))
                    }
                    MentionOutcome::Unknown { error, .. } => Some(format!("{error} The message was kept.")),
                })
                .collect();
            if let RouteOutcome::Unavailable { reason } = &route {
                lines.extend(reason.lines().map(str::to_string));
            }
            for line in lines {
                self.publish(Event::MessageCreated(text_message(category, room, Author::System, &line)));
            }
        }
        Ok(PostResult { message, mentions, route })
    }

    /// Route a stored message: its mentions, else the rule.
    pub(crate) fn route_message(&self, msg: &Message) -> (Vec<MentionOutcome>, RouteOutcome) {
        let text = msg.text();
        let parsed = mention::parse(&text);
        let body = if parsed.body.trim().is_empty() { text.trim().to_string() } else { parsed.body.clone() };
        let agents = match self.list_agents(Some(msg.category)) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("list agents: {e}");
                Vec::new()
            }
        };
        let names = parsed.names();
        if names.is_empty() {
            return (Vec::new(), self.apply_rule(msg, &body, &agents));
        }
        let project = self.category(msg.category).map(|c| c.name).unwrap_or_default();
        let resolved: Vec<(&str, Result<AgentInfo, String>)> = names
            .iter()
            .map(|name| {
                let hits: Vec<&AgentInfo> = agents.iter().filter(|a| mention::matches(&a.spec.name, name)).collect();
                let r = match hits.as_slice() {
                    [one] => Ok((*one).clone()),
                    [] => Err(format!("No agent called {} in {project}.", at_name(name))),
                    many => Err(format!(
                        "{} agents in {project} are called {}; rename one so mentions can tell them apart.",
                        many.len(),
                        at_name(name)
                    )),
                };
                (*name, r)
            })
            .collect();
        let mut mentioned: Vec<MentionedAgent> = Vec::new();
        for info in resolved.iter().filter_map(|(_, r)| r.as_ref().ok()) {
            if !mentioned.iter().any(|m| m.id == info.id) {
                mentioned.push(MentionedAgent { id: info.id, name: info.spec.name.clone() });
            }
        }
        let workers = mentioned.iter().any(|m| !is_builtin_name(&m.name));
        let mut outcomes = Vec::new();
        let mut targets: Vec<(AgentInfo, MentionRole)> = Vec::new();
        for (name, r) in resolved {
            let info = match r {
                Ok(info) => info,
                Err(error) => {
                    outcomes.push(MentionOutcome::Unknown { name: name.to_string(), error });
                    continue;
                }
            };
            let lifecycle = self.effective_state(&info).lifecycle();
            if !lifecycle.is_online() {
                outcomes.push(MentionOutcome::Offline { agent: info.id, name: info.spec.name.clone(), lifecycle });
                continue;
            }
            outcomes.push(MentionOutcome::Routed { agent: info.id, name: info.spec.name.clone() });
            let role = if is_builtin(&info) && workers { MentionRole::Coordinator } else { MentionRole::Addressed };
            targets.push((info, role));
        }
        // Claim every target before anything is sent, so a coordinator's
        // hand-off can never race ahead of a worker's own delivery; workers
        // are sent theirs first.
        targets.retain(|(info, _)| self.dispatched.claim(msg.id, info.id));
        targets.sort_by_key(|(info, _)| is_builtin(info));
        for (info, role) in targets {
            self.send_delivery(&info, msg, &body, role, mentioned.clone(), Vec::new());
        }
        (outcomes, RouteOutcome::Addressed)
    }

    /// The rule for a message that names no agent (module docs).
    fn apply_rule(&self, msg: &Message, body: &str, agents: &[AgentInfo]) -> RouteOutcome {
        let project = self.category(msg.category).map(|c| c.name).unwrap_or_default();
        let channel = self.channel(msg.room.channel).map(|c| c.name).unwrap_or_default();
        let cfg = routing_config(self);
        let input = RouteInput { project: &project, channel: &channel, text: body };
        let decision = cfg.as_ref().map(|c| c.route(input));
        // 1. The channel's default agent (routing.toml).
        if let Ok(RouteDecision::DefaultAgent { agent }) = &decision {
            let hits: Vec<&AgentInfo> = agents.iter().filter(|a| mention::matches(&a.spec.name, agent)).collect();
            let [info] = hits.as_slice() else {
                return RouteOutcome::Unavailable {
                    reason: format!(
                        "routing.toml makes {} the default agent of #{channel}, but {} {} agents with that name.",
                        at_name(agent),
                        project,
                        if hits.is_empty() { "has no" } else { "has several" }
                    ),
                };
            };
            let state = self.effective_state(info);
            if !state.lifecycle().is_online() {
                return RouteOutcome::Unavailable { reason: not_online_reason(info, &state) };
            }
            self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new());
            return RouteOutcome::DefaultAgent { agent: info.id, name: info.spec.name.clone() };
        }
        // 2. The agents living in the room.
        let residents: Vec<&AgentInfo> = agents.iter().filter(|a| a.room == msg.room).collect();
        if !residents.is_empty() {
            let mut first = None;
            let mut reasons = Vec::new();
            for info in residents {
                let state = self.effective_state(info);
                if state.lifecycle().is_online() {
                    self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new());
                    first.get_or_insert((info.id, info.spec.name.clone()));
                } else {
                    reasons.push(not_online_reason(info, &state));
                }
            }
            return match first {
                Some((agent, name)) => RouteOutcome::DefaultAgent { agent, name },
                None => RouteOutcome::Unavailable { reason: reasons.join("\n") },
            };
        }
        // 3. A request → the Chordinator; 4. else chat.
        match decision {
            Err(e) => RouteOutcome::Unavailable { reason: format!("{e}. Messages that name no agent stay chat until it is fixed.") },
            Ok(RouteDecision::Chat) | Ok(RouteDecision::DefaultAgent { .. }) => RouteOutcome::Chat,
            Ok(RouteDecision::Chordinator) => {
                let Some(info) = agents.iter().find(|a| is_builtin(a)) else {
                    return RouteOutcome::Unavailable { reason: format!("{project} has no @chordinator yet; the message stays chat.") };
                };
                let state = self.effective_state(info);
                if !state.lifecycle().is_online() {
                    return RouteOutcome::Unavailable { reason: not_online_reason(info, &state) };
                }
                self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new());
                RouteOutcome::Chordinator { agent: info.id }
            }
        }
    }

    /// Deliver `msg` to an online agent, at most once per agent (false if it
    /// already had it or is not running).
    pub(crate) fn deliver(
        &self,
        info: &AgentInfo,
        msg: &Message,
        text: &str,
        role: MentionRole,
        mentioned: Vec<MentionedAgent>,
        memory: Vec<MemoryId>,
    ) -> bool {
        if !self.dispatched.claim(msg.id, info.id) {
            tracing::debug!("message {:?} already reached agent {:?}; not delivered again", msg.id, info.id);
            return false;
        }
        self.send_delivery(info, msg, text, role, mentioned, memory)
    }

    /// Put a [`Delivery`] in an agent's mailbox (no dispatch check).
    fn send_delivery(
        &self,
        info: &AgentInfo,
        msg: &Message,
        text: &str,
        role: MentionRole,
        mentioned: Vec<MentionedAgent>,
        memory: Vec<MemoryId>,
    ) -> bool {
        let Some(rt) = self.agent_rt(info.id).filter(|rt| rt.handle.is_alive()) else { return false };
        let delivery = Delivery {
            text: text.to_string(),
            mentioned_by: MentionedBy { author: msg.author, message: msg.id, room: msg.room, mentioned, role, memory },
            attachments: Vec::new(),
        };
        rt.handle.send(AgentCommand::Deliver { delivery, room_label: self.room_label(msg.room) })
    }

    /// "Bring online" (`AgentOn { deliver }`): hand an existing message to an
    /// agent that just came online, as the mention (or rule) would have.
    pub(crate) fn deliver_existing(&self, info: &AgentInfo, msg: &Message) -> bool {
        let text = msg.text();
        let parsed = mention::parse(&text);
        let body = if parsed.body.trim().is_empty() { text.trim().to_string() } else { parsed.body.clone() };
        let agents = self.list_agents(Some(msg.category)).unwrap_or_default();
        let mut mentioned: Vec<MentionedAgent> = Vec::new();
        for name in parsed.names() {
            if let [a] = agents.iter().filter(|a| mention::matches(&a.spec.name, name)).collect::<Vec<_>>().as_slice()
                && !mentioned.iter().any(|m| m.id == a.id)
            {
                mentioned.push(MentionedAgent { id: a.id, name: a.spec.name.clone() });
            }
        }
        let named = mentioned.iter().any(|m| m.id == info.id);
        let workers = mentioned.iter().any(|m| !is_builtin_name(&m.name));
        let role = match (named, is_builtin(info) && workers) {
            (true, true) => MentionRole::Coordinator,
            (true, false) => MentionRole::Addressed,
            (false, _) => MentionRole::Routed,
        };
        self.deliver(info, msg, &body, role, mentioned, Vec::new())
    }

    /// Post `text` in an agent's own room as the human and hand it to that
    /// agent only (a spawn's initial prompt).
    pub(crate) fn post_to_agent(&self, info: &AgentInfo, text: &str) -> RpcResult<Message> {
        let msg = text_message(info.category, info.room, Author::Human, text);
        self.publish(Event::MessageCreated(msg.clone()));
        let me = vec![MentionedAgent { id: info.id, name: info.spec.name.clone() }];
        self.deliver(info, &msg, text, MentionRole::Addressed, me, Vec::new());
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_reaches_an_agent_once() {
        let d = Dispatched::default();
        let (m, a, b) = (MessageId::new(), AgentId::new(), AgentId::new());
        assert!(d.claim(m, a));
        assert!(!d.claim(m, a));
        assert!(d.claim(m, b));
        assert!(d.has(m, a) && d.has(m, b) && !d.has(MessageId::new(), a));
    }

    #[test]
    fn old_messages_are_forgotten() {
        let d = Dispatched::default();
        let first = MessageId::new();
        let a = AgentId::new();
        assert!(d.claim(first, a));
        for _ in 0..DISPATCH_MEMORY {
            d.claim(MessageId::new(), a);
        }
        assert!(!d.has(first, a));
        assert_eq!(d.inner.lock().1.len(), DISPATCH_MEMORY);
    }
}
