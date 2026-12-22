//! Client-side delivery queue ("outbox"): messages waiting for an agent,
//! owned by the [`AppStore`] and sent through the same request as
//! [`AppStore::post_message`], so it works the same on the daemon and the mock.
//!
//! * **Modes** ([`QueueMode`]): `Serial` is a barrier of its conversation,
//!   for the room's own agent (or just a post in a room without one);
//!   `Parallel` is one independent delivery per chosen agent; `Route` passes
//!   each completed reply to the next agent ("Previous step by …"); `ByAgent`
//!   is one explicitly chosen agent, independent of the conversation's order.
//! * **Pump.** Runs on queue edits, after source events and when a step
//!   answers; no polling. Paused conversations are skipped; a Serial job waits
//!   for everything before it in its conversation and holds back what follows;
//!   an agent gets the next job only when it is not busy, has no pending
//!   question and no queued step is already on its way to it.
//! * **Dispatch** = `PostMessage` into the target agent's own room (decision
//!   89: agents answer there). For explicitly chosen agents, `@handle` is put
//!   in front when the room has other agents or the text names agents, so the
//!   daemon's routing gives it exactly to the target. An offline target of such
//!   a job is brought online with the message (`AgentOn { deliver }`); an
//!   offline room agent pauses its Serial queue instead.
//! * **Replies** are matched from events: the first message of the target in
//!   its room created after the dispatch. It finishes the step (Route: the next
//!   agent gets the visible text of the reply, its mentions defused); a
//!   cancelled, failed or deleted step never triggers later work. Steps whose
//!   events may have been missed (an agent idle again without a reply, a
//!   reconnect) are checked against the room's history.
//! * **Failures** (the post was not delivered, the agent went offline before
//!   answering) drop the step and pause its conversation, with an error.
//!   A post that could not be sent keeps the job (paused) for a retry.
//! * Session only. Every change bumps [`AppStore::queue_revision`] and emits
//!   [`StoreEvent::QueueChanged`]; [`StoreState`] revisions are not touched.

use crate::state::{HISTORY_PAGE, StoreState};
use crate::store::{AppStore, StoreEvent};
use gpui::Context;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention;
use mlc_protocol::*;
use std::collections::{HashMap, HashSet};

/// Deliveries remembered per conversation ([`QueueSnapshot::recent`]).
pub const MAX_RECENT_DELIVERIES: usize = 4;

/// How a queued message is delivered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum QueueMode {
    /// A barrier within this conversation, targeting its current agent.
    #[default]
    Serial,
    /// One independent delivery per selected agent.
    Parallel,
    /// Pass each completed reply to the next selected agent.
    Route,
    /// A single explicitly chosen agent, independent of other agents.
    ByAgent,
}

/// A queued job's id (stable across route steps; local to this session).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QueueJobId(pub u64);

/// A queued message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueJob {
    pub id: QueueJobId,
    /// The draft as written (without any route hand-off).
    pub text: String,
    /// Sent with every step.
    pub attachments: Vec<AttachmentId>,
    /// Current destination first, followed by any later route steps.
    pub targets: Vec<AgentId>,
    /// A step is on its way or being answered (it can't be moved or removed).
    pub running: bool,
    pub mode: QueueMode,
}

/// A link to a finished reply of a non-Serial job, never a copy of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub agent: AgentId,
    /// The agent's room (where the reply is).
    pub room: Room,
    /// The reply.
    pub message: MessageId,
    pub failed: bool,
}

/// One conversation's queue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub paused: bool,
    pub jobs: Vec<QueueJob>,
    /// Newest first, at most [`MAX_RECENT_DELIVERIES`], one per agent.
    pub recent: Vec<Delivery>,
}

// ───────────────────────────── the queue (gpui-free) ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The post request is on its way.
    Posting,
    /// The target is being brought online with the message.
    Waking,
    /// Delivered: waiting for the reply to finish.
    Waiting,
    /// Reading the room's history (hand-off text, or a check after missed events).
    Settling,
}

/// The step on its way for an entry.
#[derive(Clone, Debug)]
struct Sent {
    /// Identifies the step in async answers (an entry has several over a route).
    token: u64,
    agent: Option<AgentId>,
    /// Where it was posted (the agent's room).
    room: Room,
    at_ms: Millis,
    phase: Phase,
    prompt: Option<MessageId>,
    reply: Option<MessageId>,
    /// The agent was seen busy after the dispatch.
    busy_seen: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    origin: Room,
    job: QueueJob,
    /// Route context appended to the next step (the previous reply).
    handoff: Option<String>,
    sent: Option<Sent>,
}

/// A step the pump decided to post.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Dispatch {
    pub token: u64,
    pub room: Room,
    pub text: String,
    pub attachments: Vec<AttachmentId>,
}

/// Work the store does for the queue.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum QueueTask {
    /// Show an error (toast).
    Report(String),
    /// Read the reply's text for a route hand-off.
    Handoff { token: u64, room: Room, reply: MessageId },
    /// Look for the reply in the room's history (events may have been missed).
    Verify { token: u64, room: Room },
}

/// What a posted step leads to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Posted {
    /// Wait for the reply (or nothing left to do).
    Wait,
    /// Bring the agent online with the posted message.
    Wake { agent: AgentId, prompt: MessageId },
    /// The step failed; report this.
    Failed(String),
}

/// Messages waiting for agents, per origin conversation (see the module docs).
#[derive(Debug, Default)]
pub(crate) struct DeliveryQueue {
    paused: HashSet<Room>,
    entries: Vec<Entry>,
    recent: HashMap<Room, Vec<Delivery>>,
    next: u64,
    revision: u64,
}

/// How a post reached the step's target.
enum Reach {
    Delivered,
    Offline,
    /// Someone else got it (the text named other agents, a routing rule).
    Elsewhere,
    Missed(String),
}

fn room_exists(state: &StoreState, room: Room) -> bool {
    state.channel(room.channel).is_some() && room.thread.is_none_or(|t| state.thread(room.channel, t).is_some())
}

fn at_name(state: &StoreState, agent: AgentId) -> String {
    match state.agents.get(&agent) {
        Some(a) => format!("@{}", mention::handle(&a.spec.name)),
        None => state.former_author(agent).map(|n| format!("@{}", mention::handle(n))).unwrap_or_else(|| "the agent".into()),
    }
}

fn display_name(state: &StoreState, agent: AgentId) -> String {
    state.agents.get(&agent).map(|a| a.spec.name.clone()).or_else(|| state.former_author(agent).map(str::to_string)).unwrap_or_else(|| "the previous agent".into())
}

/// `text` with the `@mentions` `defuse` picks made inert (a word joiner
/// after the `@`: same look, no longer a mention).
fn defuse_where(text: &str, defuse: impl Fn(&mention::Mention) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for m in mention::find(text).into_iter().filter(|m| defuse(m)) {
        out.push_str(&text[at..=m.span.start]);
        out.push('\u{2060}');
        at = m.span.start + 1;
    }
    out.push_str(&text[at..]);
    out
}

/// `text` with every `@mention` defused, so a quoted reply can't address agents.
pub(crate) fn defuse_mentions(text: &str) -> String { defuse_where(text, |_| true) }

/// `text` for the agent `name` only: other agents' mentions defused and
/// `@name` in front unless the text names it, so the daemon's routing (room
/// residents, a routing.toml default agent) gives it to exactly that agent.
pub(crate) fn address_to(text: &str, name: &str) -> String {
    let named = mention::find(text).iter().any(|m| mention::matches(name, &m.name));
    let out = defuse_where(text, |m| !mention::matches(name, &m.name));
    if named { out } else { format!("@{} {out}", mention::handle(name)) }
}

/// The route context the next step gets.
fn handoff_text(name: &str, reply: &str) -> String { format!("\n\nPrevious step by {name}:\n{}", defuse_mentions(reply)) }

/// Whether `agent` should not get a new step now.
fn agent_busy(state: &StoreState, agent: &AgentInfo) -> bool {
    agent.state.lifecycle() == Lifecycle::Busy || state.permissions.values().any(|p| p.agent == agent.id)
}

/// The finished reply `id` of `room` from the loaded history (not if it
/// streamed in while the room was loading: then its text may be partial).
fn loaded_text(state: &StoreState, room: Room, id: MessageId) -> Option<String> {
    let h = state.history(room)?;
    if h.is_stale(id) {
        return None;
    }
    h.messages.iter().rev().find(|m| m.id == id).filter(|m| m.status != MessageStatus::Streaming).map(Message::text)
}

fn reach(post: &PostResult, agent: AgentId, room: Room, state: &StoreState) -> Reach {
    if post.mentions.iter().any(|m| matches!(m, MentionOutcome::Routed { agent: a, .. } if *a == agent)) {
        return Reach::Delivered;
    }
    if let RouteOutcome::DefaultAgent { agent: a, .. } | RouteOutcome::Chordinator { agent: a } = &post.route
        && *a == agent
    {
        return Reach::Delivered;
    }
    if post.mentions.iter().any(|m| matches!(m, MentionOutcome::Offline { agent: a, .. } if *a == agent)) {
        return Reach::Offline;
    }
    let info = state.agents.get(&agent).filter(|a| a.room == room);
    if let Some(info) = info {
        let online = info.state.lifecycle().is_online();
        match &post.route {
            // A daemon without `PostMessage` (`SendMessage`) gives it to the
            // room's agent; the mock leaves it as chat when that one is offline.
            RouteOutcome::Chat if post.mentions.is_empty() => return if online { Reach::Delivered } else { Reach::Offline },
            RouteOutcome::Unavailable { .. } if !online => return Reach::Offline,
            _ => {}
        }
    }
    let elsewhere = post.mentions.iter().any(|m| matches!(m, MentionOutcome::Routed { .. }))
        || matches!(post.route, RouteOutcome::DefaultAgent { .. } | RouteOutcome::Chordinator { .. });
    if elsewhere {
        return Reach::Elsewhere;
    }
    Reach::Missed(match &post.route {
        RouteOutcome::Unavailable { reason } => reason.clone(),
        _ => "nobody took the message".into(),
    })
}

impl DeliveryQueue {
    pub(crate) fn revision(&self) -> u64 { self.revision }

    fn touch(&mut self) { self.revision = self.revision.wrapping_add(1); }

    pub(crate) fn count(&self) -> usize { self.entries.len() }

    pub(crate) fn is_paused(&self, room: Room) -> bool { self.paused.contains(&room) }

    pub(crate) fn snapshot(&self, room: Room) -> QueueSnapshot {
        QueueSnapshot {
            paused: self.paused.contains(&room),
            jobs: self.entries.iter().filter(|e| e.origin == room).map(|e| e.job.clone()).collect(),
            recent: self.recent.get(&room).cloned().unwrap_or_default(),
        }
    }

    /// Conversations with queued jobs or a pause, by (channel, thread).
    pub(crate) fn lanes(&self) -> Vec<(Room, QueueSnapshot)> {
        let mut rooms: Vec<Room> = self.paused.iter().copied().collect();
        for e in &self.entries {
            if !rooms.contains(&e.origin) {
                rooms.push(e.origin);
            }
        }
        rooms.sort_by_key(|r| (r.channel, r.thread));
        rooms.into_iter().map(|r| (r, self.snapshot(r))).collect()
    }

    pub(crate) fn latest(&self, room: Room) -> Option<&Delivery> { self.recent.get(&room)?.first() }

    fn index(&self, token: u64) -> Option<usize> { self.entries.iter().position(|e| e.sent.as_ref().is_some_and(|s| s.token == token)) }

    // ── edits ──

    /// Validate and queue a draft (Parallel: one job per target).
    pub(crate) fn enqueue(
        &mut self,
        state: &StoreState,
        room: Room,
        text: String,
        attachments: Vec<AttachmentId>,
        mode: QueueMode,
        mut targets: Vec<AgentId>,
    ) -> Result<Vec<QueueJobId>, String> {
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("Enter a message before adding it to the queue.".into());
        }
        let Some(category) = state.category_of_room(room).filter(|_| room_exists(state, room)) else {
            return Err(RpcError::not_found("room").to_string());
        };
        if room.thread.is_none() && state.channel(room.channel).is_some_and(|c| c.kind == ChannelKind::Forum) {
            return Err("Select a post to send a message.".into());
        }
        if mode == QueueMode::Serial {
            // Offline or not: an offline room agent pauses the queue when its turn comes.
            targets = state.agent_in_room(room).map(|a| vec![a.id]).unwrap_or_default();
        } else {
            let mut seen = HashSet::new();
            targets.retain(|id| seen.insert(*id));
            if targets.is_empty() || (mode == QueueMode::ByAgent && targets.len() != 1) {
                return Err("Choose an agent for this message.".into());
            }
            // Offline ones are brought online when their step goes.
            if !targets.iter().all(|id| state.agents.get(id).is_some_and(|a| a.category == category)) {
                return Err("Choose agents from this project.".into());
            }
        }
        let groups = if mode == QueueMode::Parallel { targets.into_iter().map(|t| vec![t]).collect() } else { vec![targets] };
        let mut ids = Vec::new();
        for targets in groups {
            self.next += 1;
            let id = QueueJobId(self.next);
            ids.push(id);
            self.entries.push(Entry {
                origin: room,
                job: QueueJob { id, text: text.clone(), attachments: attachments.clone(), targets, running: false, mode },
                handoff: None,
                sent: None,
            });
        }
        self.touch();
        Ok(ids)
    }

    /// Pausing stops dispatch, never a turn already running.
    pub(crate) fn pause(&mut self, state: &StoreState, room: Room, paused: bool) -> bool {
        let changed = if paused { state.category_of_room(room).is_some() && self.paused.insert(room) } else { self.paused.remove(&room) };
        if changed {
            self.touch();
        }
        changed
    }

    fn pending(&self, room: Room, id: QueueJobId) -> Option<usize> { self.entries.iter().position(|e| e.origin == room && e.job.id == id && !e.job.running) }

    /// Swap a waiting job with the previous / next waiting job of its conversation.
    pub(crate) fn move_job(&mut self, room: Room, id: QueueJobId, up: bool) -> bool {
        let Some(i) = self.pending(room, id) else { return false };
        let entries = &self.entries;
        let selectable = |j: &usize| entries[*j].origin == room && !entries[*j].job.running;
        let other = if up { (0..i).rev().find(selectable) } else { (i + 1..entries.len()).find(selectable) };
        let Some(j) = other else { return false };
        self.entries.swap(i, j);
        self.touch();
        true
    }

    /// Remove a waiting job; it comes back as queued (the original draft).
    pub(crate) fn take(&mut self, room: Room, id: QueueJobId) -> Option<QueueJob> {
        let i = self.pending(room, id)?;
        let e = self.entries.remove(i);
        self.touch();
        Some(e.job)
    }

    fn record(&mut self, origin: Room, d: Delivery) {
        let list = self.recent.entry(origin).or_default();
        list.retain(|x| x.agent != d.agent);
        list.insert(0, d);
        list.truncate(MAX_RECENT_DELIVERIES);
    }

    /// Drop a step that failed and pause its conversation.
    fn fail(&mut self, i: usize, why: &str) -> String {
        let e = self.entries.remove(i);
        self.paused.insert(e.origin);
        self.touch();
        format!("Queue paused: {}", why.trim_end_matches('.'))
    }

    // ── the pump ──

    /// Decide which steps go now (module docs). Returns them with errors to
    /// show (a Serial target found offline pauses its conversation).
    pub(crate) fn plan(&mut self, state: &StoreState, now: Millis) -> (Vec<Dispatch>, Vec<String>) {
        let mut out = Vec::new();
        let mut reports = Vec::new();
        if self.entries.is_empty() {
            return (out, reports);
        }
        let mut busy: HashSet<AgentId> = self.entries.iter().filter(|e| e.job.running).filter_map(|e| e.job.targets.first().copied()).collect();
        let mut occupied = HashSet::new();
        let mut barriers = HashSet::new();
        let mut changed = false;
        let mut i = 0;
        while i < self.entries.len() {
            let origin = self.entries[i].origin;
            if self.paused.contains(&origin) || barriers.contains(&origin) {
                i += 1;
                continue;
            }
            let mode = self.entries[i].job.mode;
            if mode == QueueMode::Serial {
                barriers.insert(origin);
                if occupied.contains(&origin) {
                    i += 1;
                    continue;
                }
            }
            occupied.insert(origin);
            if self.entries[i].job.running {
                i += 1;
                continue;
            }
            let target = self.entries[i].job.targets.first().copied();
            let (room, agent) = match target {
                Some(id) => {
                    let Some(agent) = state.agents.get(&id) else {
                        // Removed meanwhile.
                        self.entries.remove(i);
                        changed = true;
                        continue;
                    };
                    if busy.contains(&id) || agent_busy(state, agent) {
                        i += 1;
                        continue;
                    }
                    if mode == QueueMode::Serial && !agent.state.lifecycle().is_online() {
                        // Keep the draft: it goes once the agent is back and the queue resumes.
                        self.paused.insert(origin);
                        reports.push(format!("Queue paused: {} is {}", at_name(state, id), agent.state.lifecycle()));
                        changed = true;
                        i += 1;
                        continue;
                    }
                    busy.insert(id);
                    (agent.room, Some(agent))
                }
                None => {
                    if !room_exists(state, origin) {
                        self.entries.remove(i);
                        changed = true;
                        continue;
                    }
                    (origin, None)
                }
            };
            self.next += 1;
            let token = self.next;
            let e = &mut self.entries[i];
            let mut text = e.job.text.clone();
            if let Some(h) = &e.handoff {
                text.push_str(h);
            }
            if let Some(agent) = agent
                && mode != QueueMode::Serial
            {
                text = address_to(&text, &agent.spec.name);
            }
            e.job.running = true;
            e.sent = Some(Sent { token, agent: target, room, at_ms: now, phase: Phase::Posting, prompt: None, reply: None, busy_seen: false });
            out.push(Dispatch { token, room, text, attachments: e.job.attachments.clone() });
            changed = true;
            i += 1;
        }
        if changed {
            self.touch();
        }
        (out, reports)
    }

    /// The post request failed (nothing was posted): keep the job for a retry
    /// and pause its conversation.
    pub(crate) fn post_failed(&mut self, token: u64) {
        let Some(i) = self.index(token) else { return };
        let e = &mut self.entries[i];
        e.job.running = false;
        e.sent = None;
        self.paused.insert(e.origin);
        self.touch();
    }

    /// The step was posted; what now.
    pub(crate) fn posted(&mut self, token: u64, post: &PostResult, state: &StoreState) -> Posted {
        let Some(i) = self.index(token) else { return Posted::Wait };
        let e = &mut self.entries[i];
        let mode = e.job.mode;
        let sent = e.sent.as_mut().expect("indexed by its step");
        sent.prompt = Some(post.message.id);
        let Some(agent) = sent.agent else {
            // Only the human message was needed.
            self.entries.remove(i);
            self.touch();
            return Posted::Wait;
        };
        match reach(post, agent, sent.room, state) {
            Reach::Delivered => {
                if sent.phase == Phase::Posting {
                    sent.phase = Phase::Waiting;
                }
                Posted::Wait
            }
            Reach::Offline if mode != QueueMode::Serial => {
                sent.phase = Phase::Waking;
                Posted::Wake { agent, prompt: post.message.id }
            }
            Reach::Offline => Posted::Failed(self.fail(i, &format!("{} is offline and did not get the message", at_name(state, agent)))),
            Reach::Elsewhere if mode == QueueMode::Serial => {
                // The text named other agents: they have it, nothing to wait for.
                self.entries.remove(i);
                self.touch();
                Posted::Wait
            }
            Reach::Elsewhere => Posted::Failed(self.fail(i, &format!("{} did not get the message", at_name(state, agent)))),
            Reach::Missed(why) => Posted::Failed(self.fail(i, &format!("{} did not get the message: {why}", at_name(state, agent)))),
        }
    }

    /// The answer to bringing a step's target online with its message.
    pub(crate) fn woke(&mut self, token: u64, res: Result<AgentSwitch, String>, state: &StoreState) -> Option<String> {
        let i = self.index(token)?;
        let sent = self.entries[i].sent.as_mut().expect("indexed by its step");
        let agent = sent.agent?;
        let refused = match res {
            Ok(sw) => match sw.outcome {
                SwitchOutcome::Done { .. } | SwitchOutcome::Unchanged => None,
                SwitchOutcome::Refused { reason } | SwitchOutcome::NeedsConfirm { reason } => Some(reason),
            },
            Err(e) => Some(crate::agentic::error_text(&e).to_string()),
        };
        match refused {
            None => {
                if sent.phase == Phase::Waking {
                    sent.phase = Phase::Waiting;
                }
                None
            }
            Some(why) => Some(self.fail(i, &format!("{} could not be brought online: {why}", at_name(state, agent)))),
        }
    }

    /// The step's reply finished with `status`. `text`: its visible text when
    /// known (a route hand-off reads it from the history otherwise).
    fn finish(&mut self, i: usize, status: &MessageStatus, text: Option<String>, state: &StoreState) -> Vec<QueueTask> {
        let e = &self.entries[i];
        let origin = e.origin;
        let mode = e.job.mode;
        let more = e.job.targets.len() > 1;
        let sent = e.sent.clone().expect("a finished step was sent");
        if mode != QueueMode::Serial
            && let (Some(agent), Some(message)) = (sent.agent, sent.reply)
            && matches!(status, MessageStatus::Complete | MessageStatus::Failed { .. })
        {
            self.record(origin, Delivery { agent, room: sent.room, message, failed: *status != MessageStatus::Complete });
        }
        self.touch();
        if mode == QueueMode::Route
            && more
            && *status == MessageStatus::Complete
            && let (Some(agent), Some(reply)) = (sent.agent, sent.reply)
        {
            match text {
                Some(text) => self.advance(i, &display_name(state, agent), &text),
                None => {
                    if let Some(s) = self.entries[i].sent.as_mut() {
                        s.phase = Phase::Settling;
                    }
                    return vec![QueueTask::Handoff { token: sent.token, room: sent.room, reply }];
                }
            }
        } else {
            // A cancelled, deleted or failed step must not trigger later work.
            self.entries.remove(i);
        }
        Vec::new()
    }

    /// Hand the route on to its next agent.
    fn advance(&mut self, i: usize, name: &str, reply: &str) {
        let e = &mut self.entries[i];
        e.handoff = Some(handoff_text(name, reply));
        e.job.targets.remove(0);
        e.job.running = false;
        e.sent = None;
        self.touch();
    }

    /// The history page read for a route hand-off.
    pub(crate) fn handoff_fetched(&mut self, token: u64, reply: MessageId, page: Result<Vec<Message>, String>, state: &StoreState) -> Vec<QueueTask> {
        let Some(i) = self.index(token) else { return Vec::new() };
        let agent = self.entries[i].sent.as_ref().and_then(|s| s.agent);
        match page.map(|p| p.into_iter().find(|m| m.id == reply)) {
            Ok(Some(m)) => {
                self.advance(i, &display_name(state, agent.unwrap_or_else(AgentId::nil)), &m.text());
                Vec::new()
            }
            Ok(None) => vec![QueueTask::Report(self.fail(i, "the reply to hand on is gone"))],
            Err(e) => vec![QueueTask::Report(self.fail(i, &format!("can't read the reply to hand on: {}", crate::agentic::error_text(&e))))],
        }
    }

    /// The history page read to check a step (see [`QueueTask::Verify`]).
    pub(crate) fn verified(&mut self, token: u64, page: Result<Vec<Message>, String>, state: &StoreState) -> Vec<QueueTask> {
        let Some(i) = self.index(token) else { return Vec::new() };
        let Some(sent) = self.entries[i].sent.clone().filter(|s| s.phase == Phase::Settling) else { return Vec::new() };
        let Some(agent) = sent.agent else { return Vec::new() };
        let page = match page {
            Ok(p) => p,
            Err(e) => return vec![QueueTask::Report(self.fail(i, &format!("can't check {}'s reply: {}", at_name(state, agent), crate::agentic::error_text(&e))))],
        };
        let reply = match sent.reply {
            Some(id) => page.into_iter().find(|m| m.id == id),
            None => page.into_iter().find(|m| m.author == Author::Agent(agent) && m.created_ms >= sent.at_ms && Some(m.id) != sent.prompt),
        };
        let s = self.entries[i].sent.as_mut().expect("checked above");
        s.phase = Phase::Waiting;
        match reply {
            Some(m) => {
                s.reply = Some(m.id);
                if m.status == MessageStatus::Streaming {
                    return Vec::new();
                }
                let text = Some(m.text());
                self.finish(i, &m.status, text, state)
            }
            None if sent.reply.is_some() => vec![QueueTask::Report(self.fail(i, &format!("{}'s reply is gone", at_name(state, agent))))],
            None if state.agents.get(&agent).is_some_and(|a| agent_busy(state, a)) => {
                // Still working on it: the next idle state checks again.
                s.busy_seen = true;
                Vec::new()
            }
            None => vec![QueueTask::Report(self.fail(i, &format!("{} did not answer", at_name(state, agent))))],
        }
    }

    // ── events ──

    /// Follow a protocol event (already applied to `state`).
    pub(crate) fn observe(&mut self, ev: &Event, state: &StoreState) -> Vec<QueueTask> {
        if self.entries.is_empty() && self.recent.is_empty() && self.paused.is_empty() {
            return Vec::new();
        }
        match ev {
            Event::MessageCreated(m) => {
                let Author::Agent(agent) = m.author else { return Vec::new() };
                let Some(i) = self.entries.iter().position(|e| {
                    e.sent.as_ref().is_some_and(|s| {
                        s.agent == Some(agent) && s.room == m.room && s.reply.is_none() && s.phase != Phase::Settling && m.created_ms >= s.at_ms
                    })
                }) else {
                    return Vec::new();
                };
                if let Some(s) = self.entries[i].sent.as_mut() {
                    s.reply = Some(m.id);
                }
                if m.status != MessageStatus::Streaming {
                    return self.finish(i, &m.status, Some(m.text()), state);
                }
                Vec::new()
            }
            Event::MessageFinished { id, room, status, .. } => {
                let Some(i) = self.entries.iter().position(|e| e.sent.as_ref().is_some_and(|s| s.reply == Some(*id) && s.phase != Phase::Settling)) else {
                    return Vec::new();
                };
                let text = loaded_text(state, *room, *id);
                self.finish(i, status, text, state)
            }
            Event::MessageDeleted { id, .. } => {
                let n = self.entries.len();
                // A deleted reply or a prompt deleted before its turn: the step is over.
                self.entries.retain(|e| !e.sent.as_ref().is_some_and(|s| s.reply == Some(*id) || (s.reply.is_none() && s.prompt == Some(*id))));
                let mut changed = self.entries.len() != n;
                changed |= self.retain_recent(|_, d| d.message != *id);
                if changed {
                    self.touch();
                }
                Vec::new()
            }
            Event::RoomCleared { room, .. } => {
                let residents: HashSet<AgentId> = state.agents.values().filter(|a| a.room == *room).map(|a| a.id).collect();
                let n = self.entries.len();
                self.entries.retain(|e| e.origin != *room && !e.job.targets.iter().any(|t| residents.contains(t)));
                let mut changed = self.entries.len() != n;
                changed |= self.recent.remove(room).is_some();
                changed |= self.retain_recent(|_, d| d.room != *room);
                changed |= self.paused.remove(room);
                if changed {
                    self.touch();
                }
                Vec::new()
            }
            Event::AgentRemoved { id, .. } => {
                let n = self.entries.len();
                self.entries.retain(|e| !e.job.targets.contains(id));
                let changed = self.entries.len() != n;
                if self.retain_recent(|_, d| d.agent != *id) || changed {
                    self.touch();
                }
                Vec::new()
            }
            Event::AgentUpserted(a) => self.agent_changed(a, state),
            Event::ThreadDeleted { .. } | Event::ChannelDeleted { .. } | Event::CategoryDeleted { .. } => {
                self.prune(state);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn retain_recent(&mut self, mut keep: impl FnMut(Room, &Delivery) -> bool) -> bool {
        let mut changed = false;
        self.recent.retain(|origin, list| {
            let n = list.len();
            list.retain(|d| keep(*origin, d));
            changed |= list.len() != n;
            !list.is_empty()
        });
        changed
    }

    fn agent_changed(&mut self, a: &AgentInfo, state: &StoreState) -> Vec<QueueTask> {
        let lifecycle = a.state.lifecycle();
        let Some(i) = self.entries.iter().position(|e| e.job.running && e.sent.as_ref().is_some_and(|s| s.agent == Some(a.id))) else { return Vec::new() };
        let s = self.entries[i].sent.as_mut().expect("found by its step");
        if lifecycle == Lifecycle::Busy {
            s.busy_seen = true;
            return Vec::new();
        }
        if s.phase != Phase::Waiting || s.reply.is_some() {
            return Vec::new();
        }
        match lifecycle {
            Lifecycle::Offline | Lifecycle::Error => {
                let why = format!("{} went {lifecycle} before answering", at_name(state, a.id));
                vec![QueueTask::Report(self.fail(i, &why))]
            }
            _ if s.busy_seen => {
                // Idle again without a reply we saw: check the history.
                s.phase = Phase::Settling;
                vec![QueueTask::Verify { token: s.token, room: s.room }]
            }
            _ => Vec::new(),
        }
    }

    /// Forget conversations, rooms and agents that no longer exist.
    pub(crate) fn prune(&mut self, state: &StoreState) -> bool {
        let n = self.entries.len();
        self.entries.retain(|e| room_exists(state, e.origin) && e.job.targets.iter().all(|t| state.agents.contains_key(t)));
        let mut changed = self.entries.len() != n;
        let before = self.recent.len();
        self.recent.retain(|origin, _| room_exists(state, *origin));
        changed |= self.recent.len() != before;
        changed |= self.retain_recent(|_, d| room_exists(state, d.room));
        let before = self.paused.len();
        self.paused.retain(|r| room_exists(state, *r));
        changed |= self.paused.len() != before;
        if changed {
            self.touch();
        }
        changed
    }

    /// After a refetch (events may have been missed): check every delivered step.
    pub(crate) fn resync(&mut self) -> Vec<QueueTask> {
        let mut tasks = Vec::new();
        for e in &mut self.entries {
            if let Some(s) = e.sent.as_mut()
                && s.phase == Phase::Waiting
                && s.agent.is_some()
            {
                s.phase = Phase::Settling;
                tasks.push(QueueTask::Verify { token: s.token, room: s.room });
            }
        }
        tasks
    }
}

// ───────────────────────────── AppStore glue ─────────────────────────────

impl AppStore {
    /// Number of queued jobs (all conversations; running steps included).
    pub fn queue_count(&self) -> usize { self.outbox.count() }

    /// Conversations with queued jobs or a pause, by (channel, thread).
    pub fn active_queues(&self) -> Vec<(Room, QueueSnapshot)> { self.outbox.lanes() }

    /// The queue of one conversation (its jobs, pause and recent deliveries).
    pub fn queue(&self, room: Room) -> QueueSnapshot { self.outbox.snapshot(room) }

    /// Whether the queue of `room` is paused.
    pub fn is_queue_paused(&self, room: Room) -> bool { self.outbox.is_paused(room) }

    /// The newest finished delivery of a non-Serial job sent from `room`. Its
    /// reply is `state.message(d.room, d.message)` while `d.room` is watched
    /// ([`AppStore::watch_room`]); [`StoreState::room_preview`] otherwise.
    pub fn latest_delivery(&self, room: Room) -> Option<&Delivery> { self.outbox.latest(room) }

    /// Bumped on every queue change (memoize queue views on it).
    pub fn queue_revision(&self) -> u64 { self.outbox.revision() }

    /// Queue a message from the conversation `room` (see [`QueueMode`]). It
    /// goes at once when nothing is in its way. Errors are for the composer
    /// to show inline (nothing is queued then).
    pub fn enqueue(
        &mut self,
        room: Room,
        text: String,
        attachments: Vec<AttachmentId>,
        mode: QueueMode,
        targets: Vec<AgentId>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let before = self.outbox.revision();
        self.outbox.enqueue(&self.state, room, text, attachments, mode, targets)?;
        self.settle_queue(before, cx);
        Ok(())
    }

    /// Pause or resume the queue of `room` (a running turn goes on).
    pub fn pause_queue(&mut self, room: Room, paused: bool, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        self.outbox.pause(&self.state, room, paused);
        self.settle_queue(before, cx);
    }

    /// Move a waiting job before (`up`) or after the neighbouring waiting job of its conversation.
    pub fn move_job(&mut self, room: Room, id: QueueJobId, up: bool, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        self.outbox.move_job(room, id, up);
        self.settle_queue(before, cx);
    }

    /// Remove a waiting job and return its draft text (without route
    /// context) for the editor. `None` if it is running or unknown.
    pub fn remove_job(&mut self, room: Room, id: QueueJobId, cx: &mut Context<Self>) -> Option<String> { self.take_job(room, id, cx).map(|j| j.text) }

    /// Like [`Self::remove_job`], returning the whole job (attachments too).
    pub fn take_job(&mut self, room: Room, id: QueueJobId, cx: &mut Context<Self>) -> Option<QueueJob> {
        let before = self.outbox.revision();
        let job = self.outbox.take(room, id);
        self.settle_queue(before, cx);
        job
    }

    /// Follow a protocol event (applied to the state already).
    pub(crate) fn queue_observe(&mut self, ev: &Event, cx: &mut Context<Self>) {
        let tasks = self.outbox.observe(ev, &self.state);
        self.run_queue_tasks(tasks, cx);
    }

    /// Follow an event the store applied itself (an action's answer came
    /// before the source's event; following both is harmless).
    pub(crate) fn queue_follow(&mut self, ev: &Event, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        self.queue_observe(ev, cx);
        self.settle_queue(before, cx);
    }

    /// Forget queued work for rooms and agents that are gone.
    pub(crate) fn queue_prune(&mut self, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        self.outbox.prune(&self.state);
        self.settle_queue(before, cx);
    }

    /// After a refetch: forget what is gone and check delivered steps.
    pub(crate) fn queue_resync(&mut self, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        self.outbox.prune(&self.state);
        let tasks = self.outbox.resync();
        self.run_queue_tasks(tasks, cx);
        self.settle_queue(before, cx);
    }

    /// Run the pump, then notify (and emit [`StoreEvent::QueueChanged`]) if
    /// the queue changed since `before`.
    pub(crate) fn settle_queue(&mut self, before: u64, cx: &mut Context<Self>) {
        self.pump_queue(cx);
        if self.outbox.revision() != before {
            cx.emit(StoreEvent::QueueChanged);
            cx.notify();
        }
    }

    fn pump_queue(&mut self, cx: &mut Context<Self>) {
        if self.outbox.count() == 0 || !self.state.connection.is_connected() {
            return;
        }
        let (dispatches, reports) = self.outbox.plan(&self.state, now_ms());
        for r in reports {
            self.report_error(r, cx);
        }
        for d in dispatches {
            let token = d.token;
            let post = self.post_message(d.room, d.text, d.attachments, cx);
            cx.spawn(async move |this, cx| {
                let res = post.await;
                let _ = this.update(cx, |s, cx| s.queue_posted(token, res, cx));
            })
            .detach();
        }
    }

    fn queue_posted(&mut self, token: u64, res: Result<PostResult, String>, cx: &mut Context<Self>) {
        let before = self.outbox.revision();
        match res {
            // `post_message` reported the error.
            Err(_) => self.outbox.post_failed(token),
            Ok(post) => match self.outbox.posted(token, &post, &self.state) {
                Posted::Wait => {}
                Posted::Failed(e) => self.report_error(e, cx),
                Posted::Wake { agent, prompt } => {
                    let on = self.agent_on(AgentRef::Id { id: agent }, Some(prompt), cx);
                    cx.spawn(async move |this, cx| {
                        let res = on.await;
                        let _ = this.update(cx, |s, cx| {
                            let before = s.outbox.revision();
                            if let Some(e) = s.outbox.woke(token, res, &s.state) {
                                s.report_error(e, cx);
                            }
                            s.settle_queue(before, cx);
                        });
                    })
                    .detach();
                }
            },
        }
        self.settle_queue(before, cx);
    }

    fn run_queue_tasks(&mut self, tasks: Vec<QueueTask>, cx: &mut Context<Self>) {
        for task in tasks {
            match task {
                QueueTask::Report(e) => self.report_error(e, cx),
                QueueTask::Handoff { token, room, reply } => {
                    let page = self.source.call(Request::History { room, before: None, limit: HISTORY_PAGE });
                    cx.spawn(async move |this, cx| {
                        let res = match page.await {
                            Ok(Response::Messages(m)) => Ok(m),
                            Ok(other) => Err(format!("unexpected response: {other:?}")),
                            Err(e) => Err(e),
                        };
                        let _ = this.update(cx, |s, cx| {
                            let before = s.outbox.revision();
                            let tasks = s.outbox.handoff_fetched(token, reply, res, &s.state);
                            s.run_queue_tasks(tasks, cx);
                            s.settle_queue(before, cx);
                        });
                    })
                    .detach();
                }
                QueueTask::Verify { token, room } => {
                    let page = self.source.call(Request::History { room, before: None, limit: HISTORY_PAGE });
                    cx.spawn(async move |this, cx| {
                        let res = match page.await {
                            Ok(Response::Messages(m)) => Ok(m),
                            Ok(other) => Err(format!("unexpected response: {other:?}")),
                            Err(e) => Err(e),
                        };
                        let _ = this.update(cx, |s, cx| {
                            let before = s.outbox.revision();
                            let tasks = s.outbox.verified(token, res, &s.state);
                            s.run_queue_tasks(tasks, cx);
                            s.settle_queue(before, cx);
                        });
                    })
                    .detach();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn agent(category: CategoryId, room: Room, name: &str, state: AgentState) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category,
            room,
            spec: AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "echo".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state,
            branch: "agent/x".into(),
            workdir: PathBuf::from("/tmp/w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 1,
            meta: Default::default(),
        }
    }

    fn channel(category: CategoryId, name: &str, kind: ChannelKind) -> Channel {
        Channel { id: ChannelId::new(), category, name: name.into(), kind, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None }
    }

    /// A project with two agent channels (`a`, `b`), an agentless one and a forum.
    struct World {
        state: StoreState,
        a: AgentInfo,
        b: AgentInfo,
        plain: Room,
        forum: ChannelId,
    }

    fn world() -> World {
        let mut state = StoreState::new();
        let cat = Category { id: CategoryId::new(), name: "p".into(), root: PathBuf::from("/p"), position: 0, created_ms: 1 };
        let (ca, cb, cp, cf) = (
            channel(cat.id, "a", ChannelKind::Text),
            channel(cat.id, "b", ChannelKind::Text),
            channel(cat.id, "plain", ChannelKind::Text),
            channel(cat.id, "tasks", ChannelKind::Forum),
        );
        state.set_categories(vec![cat.clone()]);
        state.set_channels(cat.id, vec![ca.clone(), cb.clone(), cp.clone(), cf.clone()]);
        let a = agent(cat.id, Room::channel(ca.id), "Atlas", AgentState::Idle);
        let b = agent(cat.id, Room::channel(cb.id), "Quill", AgentState::Idle);
        state.upsert_agent(a.clone());
        state.upsert_agent(b.clone());
        World { state, a, b, plain: Room::channel(cp.id), forum: cf.id }
    }

    fn reply(agent: &AgentInfo, at: Millis, status: MessageStatus, text: &str) -> Message {
        Message {
            id: MessageId::new(),
            category: agent.category,
            room: agent.room,
            author: Author::Agent(agent.id),
            created_ms: at,
            parts: vec![Part::Text { text: text.into() }],
            status,
            place: Default::default(),
        }
    }

    fn posted_to(agent: &AgentInfo, at: Millis) -> PostResult {
        let message = Message { author: Author::Human, ..reply(agent, at, MessageStatus::Complete, "prompt") };
        PostResult { message, mentions: vec![], route: RouteOutcome::DefaultAgent { agent: agent.id, name: agent.spec.name.clone() } }
    }

    #[test]
    fn explicit_targets_are_addressed_and_other_mentions_defused() {
        assert_eq!(address_to("fix it", "Quill"), "@quill fix it");
        assert_eq!(address_to("@quill fix it", "Quill"), "@quill fix it");
        assert_eq!(address_to("ask @atlas, then @Quill", "Quill"), "ask @\u{2060}atlas, then @Quill");
        assert_eq!(address_to("see `@atlas` docs", "Quill"), "@quill see `@atlas` docs");
        assert_eq!(mention::parse(&address_to("@atlas @bolt look", "Quill")).names(), ["quill"]);
        assert_eq!(defuse_mentions("mail a@b.c or @bolt"), "mail a@b.c or @\u{2060}bolt");
        assert!(mention::find(&defuse_mentions("@a @b @c")).is_empty());
    }

    #[test]
    fn validation_errors_keep_the_queue_empty() {
        let w = world();
        let mut q = DeliveryQueue::default();
        let err = |q: &mut DeliveryQueue, room, text: &str, mode, targets| q.enqueue(&w.state, room, text.into(), vec![], mode, targets).unwrap_err();
        assert_eq!(err(&mut q, w.a.room, "  ", QueueMode::Serial, vec![]), "Enter a message before adding it to the queue.");
        assert_eq!(err(&mut q, Room::channel(w.forum), "x", QueueMode::Serial, vec![]), "Select a post to send a message.");
        assert_eq!(err(&mut q, w.a.room, "x", QueueMode::ByAgent, vec![]), "Choose an agent for this message.");
        assert_eq!(err(&mut q, w.a.room, "x", QueueMode::ByAgent, vec![w.a.id, w.b.id]), "Choose an agent for this message.");
        assert_eq!(err(&mut q, w.a.room, "x", QueueMode::Parallel, vec![w.a.id, AgentId::new()]), "Choose agents from this project.");
        assert!(err(&mut q, Room::channel(ChannelId::new()), "x", QueueMode::Serial, vec![]).starts_with("NotFound:"));
        assert_eq!(q.count(), 0);
        assert_eq!(q.revision(), 0);
        // Duplicates collapse; ByAgent with a repeated target is one agent.
        q.enqueue(&w.state, w.a.room, "x".into(), vec![], QueueMode::ByAgent, vec![w.b.id, w.b.id]).unwrap();
        assert_eq!(q.snapshot(w.a.room).jobs[0].targets, vec![w.b.id]);
        // Attachments alone are a message.
        let att = AttachmentId::parse(&"a".repeat(64)).unwrap();
        q.enqueue(&w.state, w.a.room, String::new(), vec![att], QueueMode::Serial, vec![]).unwrap();
        assert_eq!(q.count(), 2);
    }

    #[test]
    fn serial_is_a_barrier_and_parallel_jobs_do_not_wait_for_each_other() {
        let w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.a.room, "one".into(), vec![], QueueMode::Serial, vec![]).unwrap();
        q.enqueue(&w.state, w.a.room, "two".into(), vec![], QueueMode::Serial, vec![]).unwrap();
        q.enqueue(&w.state, w.b.room, "fan".into(), vec![], QueueMode::Parallel, vec![w.b.id]).unwrap();
        let (d, reports) = q.plan(&w.state, 10);
        assert!(reports.is_empty());
        assert_eq!(d.iter().map(|d| d.text.as_str()).collect::<Vec<_>>(), ["one", "@quill fan"]);
        assert_eq!(d[0].room, w.a.room);
        // Nothing more while the first step runs.
        assert!(q.plan(&w.state, 11).0.is_empty());
        let snap = q.snapshot(w.a.room);
        assert!(snap.jobs[0].running && !snap.jobs[1].running);
        // Atlas answers: the barrier lifts.
        assert_eq!(q.posted(d[0].token, &posted_to(&w.a, 10), &w.state), Posted::Wait);
        let r = reply(&w.a, 12, MessageStatus::Streaming, "");
        assert!(q.observe(&Event::MessageCreated(r.clone()), &w.state).is_empty());
        let fin = Event::MessageFinished { id: r.id, category: w.a.category, room: w.a.room, status: MessageStatus::Complete };
        assert!(q.observe(&fin, &w.state).is_empty());
        let (d2, _) = q.plan(&w.state, 13);
        assert_eq!(d2.iter().map(|d| d.text.as_str()).collect::<Vec<_>>(), ["two"]);
        // Serial jobs leave no delivery behind; Parallel ones do.
        assert!(q.snapshot(w.a.room).recent.is_empty());
    }

    #[test]
    fn busy_agents_and_pending_questions_hold_jobs_back() {
        let mut w = world();
        let mut q = DeliveryQueue::default();
        w.state.update_agent(w.b.id, |a| a.state = AgentState::Thinking);
        q.enqueue(&w.state, w.a.room, "x".into(), vec![], QueueMode::ByAgent, vec![w.b.id]).unwrap();
        assert!(q.plan(&w.state, 1).0.is_empty());
        w.state.update_agent(w.b.id, |a| a.state = AgentState::Idle);
        let perm = PermissionRequest {
            id: PermissionId::new(),
            agent: w.b.id,
            category: w.b.category,
            subject: PermissionSubject::Network { host: "x".into() },
            reason: String::new(),
            signature: String::new(),
            resolution: PermissionResolution::Pending,
            created_ms: 1,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        w.state.apply(&Event::PermissionRequested(perm.clone()));
        assert!(q.plan(&w.state, 2).0.is_empty());
        w.state.apply(&Event::PermissionResolved(PermissionRequest { resolution: PermissionResolution::Allowed { scope: PermissionScope::Once }, ..perm }));
        assert_eq!(q.plan(&w.state, 3).0.len(), 1);
    }

    #[test]
    fn route_hands_on_the_defused_reply_and_records_deliveries() {
        let w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.plain, "review".into(), vec![], QueueMode::Route, vec![w.a.id, w.b.id]).unwrap();
        let (d, _) = q.plan(&w.state, 5);
        assert_eq!(d[0].room, w.a.room);
        q.posted(d[0].token, &posted_to(&w.a, 5), &w.state);
        let r = reply(&w.a, 6, MessageStatus::Complete, "done, ask @bolt next");
        // A final message without streaming finishes the step at once.
        assert!(q.observe(&Event::MessageCreated(r.clone()), &w.state).is_empty());
        let (d2, _) = q.plan(&w.state, 7);
        assert_eq!(d2[0].room, w.b.room);
        // Explicit targets are addressed; the quoted mention no longer addresses anyone.
        assert_eq!(d2[0].text, "@quill review\n\nPrevious step by Atlas:\ndone, ask @\u{2060}bolt next");
        assert!(mention::parse(&d2[0].text).names() == ["quill"]);
        let snap = q.snapshot(w.plain);
        assert_eq!(snap.jobs[0].targets, vec![w.b.id]);
        assert_eq!(snap.jobs[0].text, "review");
        assert_eq!(snap.recent, vec![Delivery { agent: w.a.id, room: w.a.room, message: r.id, failed: false }]);
        // A cancelled step ends the route.
        q.posted(d2[0].token, &posted_to(&w.b, 7), &w.state);
        let r2 = reply(&w.b, 8, MessageStatus::Streaming, "");
        q.observe(&Event::MessageCreated(r2.clone()), &w.state);
        q.observe(&Event::MessageFinished { id: r2.id, category: w.b.category, room: w.b.room, status: MessageStatus::Cancelled }, &w.state);
        assert_eq!(q.count(), 0);
        assert_eq!(q.snapshot(w.plain).recent.len(), 1, "a cancelled reply is not a delivery");
    }

    #[test]
    fn unloaded_route_replies_are_read_from_history() {
        let w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.plain, "review".into(), vec![], QueueMode::Route, vec![w.a.id, w.b.id]).unwrap();
        let (d, _) = q.plan(&w.state, 5);
        q.posted(d[0].token, &posted_to(&w.a, 5), &w.state);
        let r = reply(&w.a, 6, MessageStatus::Streaming, "");
        q.observe(&Event::MessageCreated(r.clone()), &w.state);
        let fin = Event::MessageFinished { id: r.id, category: w.a.category, room: w.a.room, status: MessageStatus::Complete };
        assert_eq!(q.observe(&fin, &w.state), vec![QueueTask::Handoff { token: d[0].token, room: w.a.room, reply: r.id }]);
        assert!(q.plan(&w.state, 7).0.is_empty(), "the step stays running while its text is read");
        let page = vec![Message { id: r.id, ..reply(&w.a, 6, MessageStatus::Complete, "all good") }];
        assert!(q.handoff_fetched(d[0].token, r.id, Ok(page), &w.state).is_empty());
        let (d2, _) = q.plan(&w.state, 8);
        assert_eq!(d2[0].text, "@quill review\n\nPrevious step by Atlas:\nall good");
    }

    #[test]
    fn pause_reorder_remove_and_cleanup() {
        let w = world();
        let mut q = DeliveryQueue::default();
        assert!(q.pause(&w.state, w.a.room, true));
        assert!(!q.pause(&w.state, Room::channel(ChannelId::new()), true), "unknown rooms are not paused");
        let ids: Vec<QueueJobId> = ["alpha", "discard", "beta"]
            .iter()
            .map(|t| q.enqueue(&w.state, w.a.room, (*t).into(), vec![], QueueMode::Serial, vec![]).unwrap()[0])
            .collect();
        assert!(q.plan(&w.state, 1).0.is_empty(), "paused");
        assert_eq!(q.lanes(), vec![(w.a.room, q.snapshot(w.a.room))]);
        assert_eq!(q.take(w.b.room, ids[1]), None);
        assert_eq!(q.take(w.a.room, ids[1]).map(|j| j.text).as_deref(), Some("discard"));
        assert!(q.move_job(w.a.room, ids[2], true));
        assert!(!q.move_job(w.a.room, ids[2], true), "already first");
        assert!(q.pause(&w.state, w.a.room, false));
        let (d, _) = q.plan(&w.state, 2);
        assert_eq!(d[0].text, "beta");
        assert_eq!(q.take(w.a.room, ids[2]), None, "running jobs stay");
        // Clearing the conversation drops its queue.
        q.observe(&Event::RoomCleared { category: w.a.category, room: w.a.room }, &w.state);
        assert_eq!(q.count(), 0);
        // Removing an agent drops the jobs that target it.
        q.enqueue(&w.state, w.plain, "x".into(), vec![], QueueMode::Route, vec![w.a.id, w.b.id]).unwrap();
        q.observe(&Event::AgentRemoved { id: w.b.id, category: w.b.category }, &w.state);
        assert_eq!(q.count(), 0);
    }

    #[test]
    fn offline_targets_pause_serial_queues_and_wake_explicit_ones() {
        let mut w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.a.room, "serial".into(), vec![], QueueMode::Serial, vec![]).unwrap();
        q.enqueue(&w.state, w.plain, "explicit".into(), vec![], QueueMode::ByAgent, vec![w.a.id]).unwrap();
        w.state.update_agent(w.a.id, |a| a.state = AgentState::Stopped);
        let (d, reports) = q.plan(&w.state, 1);
        assert_eq!(reports, vec!["Queue paused: @atlas is offline".to_string()]);
        assert!(q.is_paused(w.a.room));
        assert_eq!(q.snapshot(w.a.room).jobs.len(), 1, "the draft is kept");
        assert_eq!(d.len(), 1);
        let mut post = posted_to(&w.a, 1);
        post.route = RouteOutcome::Chat;
        let prompt = post.message.id;
        assert_eq!(q.posted(d[0].token, &post, &w.state), Posted::Wake { agent: w.a.id, prompt });
        let refused = Ok(AgentSwitch {
            status: AgentStatusEntry { agent: w.a.clone(), lifecycle: Lifecycle::Offline, current_task: None, last_active_ms: 0, resident: false, builtin: false },
            outcome: SwitchOutcome::Refused { reason: "no".into() },
        });
        assert_eq!(q.woke(d[0].token, refused, &w.state).as_deref(), Some("Queue paused: @atlas could not be brought online: no"));
        assert!(q.is_paused(w.plain));
        assert_eq!(q.count(), 1);
    }

    #[test]
    fn missing_events_are_checked_against_the_history() {
        let mut w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.plain, "x".into(), vec![], QueueMode::ByAgent, vec![w.a.id]).unwrap();
        let (d, _) = q.plan(&w.state, 100);
        q.posted(d[0].token, &posted_to(&w.a, 100), &w.state);
        w.state.update_agent(w.a.id, |a| a.state = AgentState::Thinking);
        assert!(q.observe(&Event::AgentUpserted(w.state.agents[&w.a.id].clone()), &w.state).is_empty());
        w.state.update_agent(w.a.id, |a| a.state = AgentState::Idle);
        let tasks = q.observe(&Event::AgentUpserted(w.state.agents[&w.a.id].clone()), &w.state);
        assert_eq!(tasks, vec![QueueTask::Verify { token: d[0].token, room: w.a.room }]);
        let old = reply(&w.a, 50, MessageStatus::Complete, "older");
        let new = reply(&w.a, 101, MessageStatus::Complete, "answer");
        assert!(q.verified(d[0].token, Ok(vec![old, new.clone()]), &w.state).is_empty());
        assert_eq!(q.count(), 0);
        assert_eq!(q.latest(w.plain).map(|d| d.message), Some(new.id));
        // No reply and an idle agent: the step failed.
        q.enqueue(&w.state, w.plain, "y".into(), vec![], QueueMode::ByAgent, vec![w.a.id]).unwrap();
        let (d, _) = q.plan(&w.state, 200);
        q.posted(d[0].token, &posted_to(&w.a, 200), &w.state);
        assert_eq!(q.resync().len(), 1);
        let tasks = q.verified(d[0].token, Ok(vec![]), &w.state);
        assert_eq!(tasks, vec![QueueTask::Report("Queue paused: @atlas did not answer".into())]);
        assert!(q.is_paused(w.plain));
    }

    #[test]
    fn deleted_rooms_and_replies_are_forgotten() {
        let mut w = world();
        let mut q = DeliveryQueue::default();
        q.enqueue(&w.state, w.plain, "x".into(), vec![], QueueMode::Parallel, vec![w.a.id, w.b.id]).unwrap();
        let (d, _) = q.plan(&w.state, 1);
        let mut replies = Vec::new();
        for (step, agent) in d.iter().zip([&w.a, &w.b]) {
            q.posted(step.token, &posted_to(agent, 1), &w.state);
            let r = reply(agent, 2, MessageStatus::Complete, "ok");
            q.observe(&Event::MessageCreated(r.clone()), &w.state);
            replies.push(r);
        }
        assert_eq!(q.snapshot(w.plain).recent.iter().map(|d| d.agent).collect::<Vec<_>>(), [w.b.id, w.a.id]);
        q.observe(&Event::MessageDeleted { id: replies[1].id, category: w.b.category, room: w.b.room }, &w.state);
        assert_eq!(q.snapshot(w.plain).recent.len(), 1);
        // A deleted channel takes its deliveries (and queue) with it.
        w.state.apply(&Event::ChannelDeleted { id: w.a.room.channel, category: w.a.category });
        q.observe(&Event::ChannelDeleted { id: w.a.room.channel, category: w.a.category }, &w.state);
        assert!(q.snapshot(w.plain).recent.is_empty());
        assert!(q.lanes().is_empty());
    }
}
