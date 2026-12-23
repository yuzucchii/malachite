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
//!   and the room's own agents are skipped. A message whose `@words` name no
//!   agent at all (`@types/node`, `@here`, a typo) is not addressed: each is
//!   `Unknown`, and the rule routes the text as written.
//! * **Chordinator + workers** in one message: the workers get it as
//!   `Addressed` (they execute), `@chordinator` as `Coordinator` (it only
//!   coordinates) — but only if a worker actually got it; with every named
//!   worker offline, it is `Addressed` and sees them as "also mentioned".
//!   Each agent gets a message **at most once**, whatever the
//!   path (mention, rule, "Bring online", the Chordinator's `assign_task`):
//!   [`Dispatched`] refuses a second delivery, so a hand-off to an agent the
//!   message already reached is refused. That is the "no double dispatch" rule.
//!   The ledger is released when a delivery can't be handed over (the actor is
//!   gone) and for inputs an actor drops when it stops before a turn took
//!   them (`AgentEnv::inputs_dropped`), so "Bring online" delivers them.
//! * **An agent in error** takes messages: the next turn is the retry, and if
//!   the cause is still there it fails again and says so. One whose actor is
//!   gone (its start failed, mlcd restarted since) is brought back for the
//!   message, which is kept until that works (`Core::revive`).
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
use mlc_protocol::lifecycle::Lifecycle;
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

    /// Forget that `message` reached `agent` (it was never handed over, or no
    /// turn took it).
    pub fn release(&self, message: MessageId, agent: AgentId) {
        if let Some(to) = self.inner.lock().0.get_mut(&message) {
            to.retain(|a| *a != agent);
        }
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
    // `/agent on` is refused for an agent that was let go: point at what works.
    if info.meta.fired.is_some() {
        return format!("{} was let go and did not get this message. Take it back with Rehire, or `mlc agent rehire {at}`.", info.spec.name);
    }
    match state {
        AgentState::Failed { error } => format!("{} stopped on an error ({error}) and did not get this message. Retry with `/agent on {at}`.", info.spec.name),
        _ => format!("{} is offline and did not get this message. Bring it online with `/agent on {at}`.", info.spec.name),
    }
}

/// The text an agent is handed: the body without the mention tokens, or the
/// text as written when no mention named an agent (or nothing else is left).
fn body_of(text: &str, parsed: &mention::Parsed, addressed: bool) -> String {
    if addressed && !parsed.body.trim().is_empty() { parsed.body.clone() } else { text.trim().to_string() }
}

/// What a mention outcome says when the delivery could not be handed over.
fn missed(info: &AgentInfo, lifecycle: Lifecycle) -> MentionOutcome {
    let lifecycle = if lifecycle.is_online() { Lifecycle::Offline } else { lifecycle };
    MentionOutcome::Offline { agent: info.id, name: info.spec.name.clone(), lifecycle }
}

impl Core {
    /// Can `info` (in `state`) take a delivery now? Online agents can, and those in error (module docs), unless they
    /// were let go.
    pub(crate) fn can_take(&self, info: &AgentInfo, state: &AgentState) -> bool {
        state.lifecycle().is_online() || (matches!(state, AgentState::Failed { .. }) && info.meta.fired.is_none())
    }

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
    pub(crate) fn post_human(&self, room: Room, text: &str, attachments: Vec<Part>, notices: bool) -> RpcResult<PostResult> {
        // Every human send (SendMessage, PostMessage) starts here: while mlcd waits to restart for an update,
        // nothing new may begin, and the message is not stored either so the sender can simply retry.
        crate::quiesce::refuse_if_quiesced(self)?;
        if text.trim().is_empty() && attachments.is_empty() {
            return Err(RpcError::bad_request("message text is empty"));
        }
        let category = self.room_category(room)?;
        let mut message = text_message(category, room, Author::Human, text);
        if text.trim().is_empty() {
            message.parts.clear();
        }
        message.parts.extend(attachments);
        self.publish(Event::MessageCreated(message.clone()));
        let (mentions, route) = self.route_message(&message);
        // The owner speaks to these agents: what they were told no to is forgotten (skills spec §7.2).
        for o in &mentions {
            if let MentionOutcome::Routed { agent, .. } = o {
                self.clear_denials(*agent);
            }
        }
        if let RouteOutcome::DefaultAgent { agent, .. } | RouteOutcome::Chordinator { agent } = &route {
            self.clear_denials(*agent);
        }
        if notices {
            let mut lines: Vec<String> = mentions
                .iter()
                .filter_map(|o| match o {
                    MentionOutcome::Routed { .. } => None,
                    MentionOutcome::Offline { agent, .. } => {
                        let info = self.agent_info(*agent).ok()?;
                        Some(not_online_reason(&info, &self.effective_state(&info)))
                    }
                    MentionOutcome::Unknown { error, .. } => Some(match &route {
                        RouteOutcome::DefaultAgent { name, .. } => format!("{error} The message went to {name}, as one that names no agent."),
                        RouteOutcome::Chordinator { .. } => format!("{error} The message went to @chordinator, as one that names no agent."),
                        _ => format!("{error} The message was kept."),
                    }),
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
        let agents = match self.list_agents(Some(msg.category)) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("list agents: {e}");
                Vec::new()
            }
        };
        let names = parsed.names();
        if names.is_empty() {
            let body = body_of(&text, &parsed, false);
            return (Vec::new(), self.apply_rule(msg, &body, &body, &agents));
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
        // `@types/node`, `@here`, a typo: no `@word` names an agent, so the
        // message is not addressed. Each gets its inline error and the rule
        // routes the text as written (the room's own agent still gets it).
        if resolved.iter().all(|(_, r)| r.is_err()) {
            let outcomes = resolved
                .into_iter()
                .filter_map(|(name, r)| r.err().map(|error| MentionOutcome::Unknown { name: name.to_string(), error }))
                .collect();
            // Whether it is a request is judged without the `@words`
            // (`@here fix it` is one).
            return (outcomes, self.apply_rule(msg, &body_of(&text, &parsed, true), &body_of(&text, &parsed, false), &agents));
        }
        let body = body_of(&text, &parsed, true);
        let mut mentioned: Vec<MentionedAgent> = Vec::new();
        for info in resolved.iter().filter_map(|(_, r)| r.as_ref().ok()) {
            if !mentioned.iter().any(|m| m.id == info.id) {
                mentioned.push(MentionedAgent { id: info.id, name: info.spec.name.clone() });
            }
        }
        let mut outcomes = Vec::new();
        // (index of its outcome, agent) for every agent that can take it now.
        let mut targets: Vec<(usize, AgentInfo)> = Vec::new();
        for (name, r) in resolved {
            let info = match r {
                Ok(info) => info,
                Err(error) => {
                    outcomes.push(MentionOutcome::Unknown { name: name.to_string(), error });
                    continue;
                }
            };
            let state = self.effective_state(&info);
            if !self.can_take(&info, &state) {
                outcomes.push(MentionOutcome::Offline { agent: info.id, name: info.spec.name.clone(), lifecycle: state.lifecycle() });
                continue;
            }
            outcomes.push(MentionOutcome::Routed { agent: info.id, name: info.spec.name.clone() });
            targets.push((outcomes.len() - 1, info));
        }
        // Claim every target before anything is sent, so a coordinator's
        // hand-off can never race ahead of a worker's own delivery; workers
        // are sent theirs first. A delivery that can't be handed over (the
        // actor just stopped) is released and reads as offline.
        targets.retain(|(_, info)| self.dispatched.claim(msg.id, info.id));
        let (coordinators, workers): (Vec<_>, Vec<_>) = targets.into_iter().partition(|(_, info)| is_builtin(info));
        let mut reached: Vec<MentionedAgent> = Vec::new();
        for (i, info) in workers {
            if self.send_delivery(&info, msg, &body, MentionRole::Addressed, mentioned.clone(), Vec::new()) {
                reached.push(MentionedAgent { id: info.id, name: info.spec.name.clone() });
            } else {
                self.dispatched.release(msg.id, info.id);
                outcomes[i] = missed(&info, self.effective_state(&info).lifecycle());
            }
        }
        // `@chordinator` only coordinates when a worker actually has the
        // message; it is told about those workers only.
        for (i, info) in coordinators {
            let (role, named) = if reached.is_empty() {
                (MentionRole::Addressed, mentioned.clone())
            } else {
                let mut named = vec![MentionedAgent { id: info.id, name: info.spec.name.clone() }];
                named.extend(reached.iter().cloned());
                (MentionRole::Coordinator, named)
            };
            if !self.send_delivery(&info, msg, &body, role, named, Vec::new()) {
                self.dispatched.release(msg.id, info.id);
                outcomes[i] = missed(&info, self.effective_state(&info).lifecycle());
            }
        }
        (outcomes, RouteOutcome::Addressed)
    }

    /// The rule for a message that names no agent (module docs): `judged`
    /// decides whether it is a request, `body` is what the agent gets.
    fn apply_rule(&self, msg: &Message, judged: &str, body: &str, agents: &[AgentInfo]) -> RouteOutcome {
        let project = self.category(msg.category).map(|c| c.name).unwrap_or_default();
        let channel = self.channel(msg.room.channel).map(|c| c.name).unwrap_or_default();
        let cfg = routing_config(self);
        let input = RouteInput { project: &project, channel: &channel, text: judged };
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
            if !self.can_take(info, &state) || !self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new()) {
                return RouteOutcome::Unavailable { reason: not_online_reason(info, &self.effective_state(info)) };
            }
            return RouteOutcome::DefaultAgent { agent: info.id, name: info.spec.name.clone() };
        }
        // 2. The agents living in the room.
        let residents: Vec<&AgentInfo> = agents.iter().filter(|a| a.room == msg.room).collect();
        if !residents.is_empty() {
            let mut first = None;
            let mut reasons = Vec::new();
            for info in residents {
                let state = self.effective_state(info);
                if self.can_take(info, &state) && self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new()) {
                    first.get_or_insert((info.id, info.spec.name.clone()));
                } else {
                    reasons.push(not_online_reason(info, &self.effective_state(info)));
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
                if !self.can_take(info, &state) || !self.deliver(info, msg, body, MentionRole::Routed, Vec::new(), Vec::new()) {
                    return RouteOutcome::Unavailable { reason: not_online_reason(info, &self.effective_state(info)) };
                }
                RouteOutcome::Chordinator { agent: info.id }
            }
        }
    }

    /// Deliver `msg` to an online agent, at most once per agent (false if it
    /// already had it or is not running; then the ledger is left as it was).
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
        if self.send_delivery(info, msg, text, role, mentioned, memory) {
            return true;
        }
        self.dispatched.release(msg.id, info.id);
        false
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
        // The one funnel into an agent's mailbox for mentions, the routing rule, "Bring online", scheduled runs
        // and the Chordinator's hand-offs: while quiesced no turn may be started. `false` reads as "not handed
        // over", so callers release the dispatch claim and a later delivery is possible after `Resume`.
        if crate::quiesce::is_quiesced(self) {
            return false;
        }
        // Nor while mlcd stops: the turn would be cut, or start after the agents to be continued were noted.
        if self.is_shutting_down() {
            return false;
        }
        let Some(rt) = self.agent_rt(info.id).filter(|rt| rt.handle.is_alive()) else {
            // In error without an actor: what somebody says to it brings it back. What the system says does not.
            let failed = self.agent_info(info.id).is_ok_and(|i| self.can_take(&i, &self.effective_state(&i)));
            if !failed || msg.author == Author::System {
                return false;
            }
            crate::usage::keep(self, info.id, msg, text, &role, &mentioned, &memory);
            self.revive(info.id, msg.room);
            return true;
        };
        // Then holds (docs/specs/usage.md §4): a held agent's delivery waits on its hold and is handed over, in order,
        // when it resumes. `true`: the dispatch claim stays, so nothing else hands it over meanwhile.
        if crate::usage::park(self, info, msg, text, &role, &mentioned, &memory) {
            return true;
        }
        // `/skill:command args` of a loaded skill becomes the instruction to run it (skills spec §9.2).
        let mut text = crate::skills::expand_invocation(self, info, msg, text);
        // Files another agent sent: where they are.
        for note in msg.parts.iter().filter_map(|p| if let Part::FilesSent { sent } = p { Some(sent.note()) } else { None }) {
            text = format!("{}\n\n{note}", text.trim_end()).trim_start().to_string();
        }
        if let Some(aside) = crate::workflow::aside(self, info.id, msg) {
            text = format!("{text}\n\n{aside}");
        }
        let mentioned_by = MentionedBy { author: msg.author, message: msg.id, room: msg.room, mentioned, role, memory };
        let attachments = msg.parts.iter().flat_map(Part::files).cloned().collect();
        let room_label = self.room_label(msg.room);
        // A forked copy's first delivery carries its fork context (crate::fork).
        self.send_with_fork_context(&rt, text, |text| AgentCommand::Deliver {
            delivery: Delivery { text, mentioned_by, attachments },
            room_label,
        })
    }

    /// "Bring online" (`AgentOn { deliver }`): hand an existing message to an
    /// agent that just came online, as the mention (or rule) would have.
    pub(crate) fn deliver_existing(&self, info: &AgentInfo, msg: &Message) -> bool {
        let text = msg.text();
        let parsed = mention::parse(&text);
        let agents = self.list_agents(Some(msg.category)).unwrap_or_default();
        let mut mentioned: Vec<MentionedAgent> = Vec::new();
        for name in parsed.names() {
            if let [a] = agents.iter().filter(|a| mention::matches(&a.spec.name, name)).collect::<Vec<_>>().as_slice()
                && !mentioned.iter().any(|m| m.id == a.id)
            {
                mentioned.push(MentionedAgent { id: a.id, name: a.spec.name.clone() });
            }
        }
        let body = body_of(&text, &parsed, !mentioned.is_empty());
        let named = mentioned.iter().any(|m| m.id == info.id);
        // Workers the message actually reached (as `route_message` counts them).
        let reached: Vec<MentionedAgent> =
            mentioned.iter().filter(|m| m.id != info.id && !is_builtin_name(&m.name) && self.dispatched.has(msg.id, m.id)).cloned().collect();
        let (role, mentioned) = match (named, is_builtin(info) && !reached.is_empty()) {
            (true, true) => {
                let mut me = vec![MentionedAgent { id: info.id, name: info.spec.name.clone() }];
                me.extend(reached);
                (MentionRole::Coordinator, me)
            }
            (true, false) => (MentionRole::Addressed, mentioned),
            (false, _) => (MentionRole::Routed, mentioned),
        };
        self.deliver(info, msg, &body, role, mentioned, Vec::new())
    }

    /// Post `text` in an agent's own room as the human and hand it to that
    /// agent only (a spawn's initial prompt).
    pub(crate) fn post_to_agent(&self, info: &AgentInfo, text: &str) -> RpcResult<Message> {
        crate::quiesce::refuse_if_quiesced(self)?;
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
        // Released (never handed over): it can reach that agent again.
        d.release(m, a);
        assert!(!d.has(m, a) && d.has(m, b));
        assert!(d.claim(m, a));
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
