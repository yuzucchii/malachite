//! Room and agent management in [`super::MockSource`], behind the same
//! requests and events as mlcd: `RenameThread`, `DeleteThread`,
//! `DeleteMessage`, `ClearRoom`, `UpdateAgent`, `RemoveAgent` and `ForkRoom`.
//!
//! * Events are emitted with the db lock held, like every mock event, so a
//!   worker's later delta can't overtake a deletion (a worker re-checks the
//!   message under the lock before emitting).
//! * Deleting a streaming reply cancels its turn first; deleting or clearing
//!   a prompt that is still queued skips its turn (`run_turn` checks it).
//! * Removing an agent ends its running reply as `Cancelled`, withdraws its
//!   questions, keeps its branch (without owner) and its messages.
//! * `UpdateAgent` follows mlcd (`manage.rs`): a name must have a mention
//!   handle; an empty model, or a new provider without a model, means the
//!   provider's default (the first model `ListModels` lists for it); a
//!   system notice in the agent's room says what changed.
//! * `ForkRoom` copies one room like mlcd (`fork.rs`): a new sibling
//!   (`<name>-fork`, `<title> (fork)`) or an empty `into` room; copies of the
//!   agents but the built-in one (a copy keeps the original's name when the
//!   destination project has none of that handle, else `<name>-copy`,
//!   `-copy-2`, …); messages with new ids, authors remapped, reasoning and
//!   pending permission cards dropped, commit cards kept only within a
//!   project, streaming messages copied as complete; then a system notice
//!   "Forked from …" (not counted in `copied`). In the same project a
//!   copy's branch starts at the original's branch point (its head, or its
//!   last change before the message after `through`); in another project
//!   it starts at `main`. The mock moves only the branch head: its file
//!   tree per branch still replays `main` plus that branch's own commits.

use super::{Db, MockInner, MockSeed, not_found, rpc_err};
use mlc_protocol::lifecycle::CHORDINATOR;
use mlc_protocol::mention::handle;
use mlc_protocol::subzero::ProcOwner;
use mlc_protocol::*;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Agents living in `room`.
fn agents_in(db: &Db, room: Room) -> Vec<AgentId> { db.agents.iter().filter(|a| a.room == room).map(|a| a.id).collect() }

fn is_builtin(a: &AgentInfo) -> bool { handle(&a.spec.name) == CHORDINATOR }

/// A fork copy's name (mlcd's `fork::copy_name`): `name` itself when no
/// name of `taken` has its mention handle, else `<name>-copy`,
/// `<name>-copy-2`, … (a name already ending in `-fork` is tried as is
/// first), unique among `taken` by mention handle.
fn unique_name<'a>(name: &str, taken: impl Iterator<Item = &'a str>) -> String {
    let used: HashSet<String> = taken.map(handle).collect();
    if !used.contains(&handle(name)) {
        return name.to_string();
    }
    let base = if name.ends_with("-fork") { name.to_string() } else { format!("{name}-copy") };
    if !used.contains(&handle(&base)) {
        return base;
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !used.contains(&handle(n))).expect("an unused name")
}

/// `@handle` of a name, as mlcd writes it in notices.
fn at_name(name: &str) -> String { format!("@{}", handle(name)) }

/// A complete system message holding `text`, written now.
fn system_notice(category: CategoryId, room: Room, text: String) -> Message {
    Message { id: MessageId::new(), category, room, author: Author::System, created_ms: now_ms(), parts: vec![Part::Text { text }], status: MessageStatus::Complete, place: Default::default() }
}

/// What an `UpdateAgent` changed, in mlcd's words (`manage::change_notice`;
/// `None` when nothing people see did).
fn change_notice(before: &AgentSpec, after: &AgentSpec) -> Option<String> {
    let mut out = Vec::new();
    if before.name != after.name {
        out.push(format!("This agent is now called {} (it was {}).", at_name(&after.name), at_name(&before.name)));
    }
    if before.provider != after.provider || before.model != after.model || before.reasoning_effort != after.reasoning_effort {
        let effort = match after.reasoning_effort.as_deref() {
            None => String::new(),
            e if is_pragma(e) => " with Pragma on".to_string(),
            Some(e) => format!(" with {e} reasoning effort"),
        };
        out.push(format!("It now uses {}/{}{effort}.", after.provider, after.model));
    }
    if before.provider != after.provider {
        out.push("Its backend session starts over with the new provider.".to_string());
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// Where a same-project fork copy's branch starts (mlcd's
/// `fork::branch_point`): `branch`'s last change made before `before_ms`
/// (its head when `None`), following first parents. `None` (= `main`) when
/// the branch is gone or held nothing then.
fn branch_point(db: &Db, category: CategoryId, branch: &str, before_ms: Option<u64>) -> Option<ChangesetId> {
    let mut cs = db.branches.get(&category)?.iter().find(|b| b.name == branch)?.head;
    if let Some(before) = before_ms {
        let log = db.log.get(&category)?;
        loop {
            if cs == ChangesetId::NULL {
                return None;
            }
            let info = log.iter().find(|c| c.id == cs)?;
            if info.created_ms < before {
                break;
            }
            cs = *info.parents.first()?;
        }
    }
    (cs != ChangesetId::NULL).then_some(cs)
}

/// The notice at the end of a fork, in mlcd's words (`fork::notice`).
/// `pairs`: (original, copy) names; `from_project`: the source project's
/// name for a fork into another project.
fn fork_notice(source: &str, copied: u32, pairs: &[(String, String)], from_project: Option<&str>, same_project: bool) -> String {
    let mut out = format!("Forked from {source}: {copied} message{} copied.", if copied == 1 { "" } else { "s" });
    for (orig, copy) in pairs {
        match from_project {
            Some(p) => out.push_str(&format!(" {} is a copy of {} of {p}.", at_name(copy), at_name(orig))),
            None => out.push_str(&format!(" {} is a copy of {}.", at_name(copy), at_name(orig))),
        }
    }
    if !pairs.is_empty() {
        out.push_str(if same_project {
            " A copy's branch starts where its original's branch stood at that point."
        } else {
            " A copy's branch starts from this project's main."
        });
    }
    out
}

impl MockInner {
    pub(super) fn handle_manage(&self, this: &Arc<MockInner>, db: &mut Db, request: Request) -> Result<Response, String> {
        Ok(match request {
            Request::RenameThread { id, title } => {
                let title = title.trim();
                if title.is_empty() {
                    return Err(rpc_err(ErrorCode::BadRequest, "thread title is empty"));
                }
                let t = db.threads.iter_mut().find(|t| t.id == id).ok_or_else(|| not_found("thread"))?;
                t.title = title.to_string();
                let t = t.clone();
                self.emit(Event::ThreadUpserted(t.clone()));
                Response::Thread(t)
            }
            Request::DeleteThread { id } => {
                let t = db.threads.iter().find(|t| t.id == id).cloned().ok_or_else(|| not_found("thread"))?;
                let room = Room::thread(t.channel, t.id);
                for agent in agents_in(db, room) {
                    self.remove_agent(db, agent)?;
                }
                db.threads.retain(|x| x.id != id);
                db.messages.remove(&room);
                self.emit(Event::ThreadDeleted { id, forum: t.channel, category: t.category });
                Response::Ok
            }
            Request::DeleteMessage { id } => {
                let room = db.messages.iter().find(|(_, l)| l.iter().any(|m| m.id == id)).map(|(r, _)| *r).ok_or_else(|| not_found("message"))?;
                let list = db.messages.get_mut(&room).expect("found");
                let message = list.remove(list.iter().position(|m| m.id == id).expect("found"));
                if list.is_empty() {
                    db.messages.remove(&room);
                }
                // A streaming reply: cancel its turn (it stops at its next step
                // and, the message being gone, emits nothing more for it).
                if let Author::Agent(agent) = message.author
                    && let Some((reply, cancel)) = db.running.get(&agent)
                    && *reply == id
                {
                    cancel.store(true, Ordering::SeqCst);
                }
                self.update_activity(db, room);
                self.emit(Event::MessageDeleted { id, category: message.category, room });
                // Questions it raised are denied (another message of the room
                // may still have its own pending question).
                for part in message.parts {
                    if let Part::Permission { request } = part
                        && db.permissions.iter().any(|p| p.id == request.id)
                    {
                        let _ = self.resolve_permission(db, request.id, PermissionResolution::Denied { reason: Some("message deleted".into()) });
                    }
                }
                Response::Ok
            }
            Request::ClearRoom { room } => {
                let category = Self::room_category(db, room).ok_or_else(|| not_found("room"))?;
                for agent in agents_in(db, room) {
                    self.cancel_reply(db, agent, "conversation cleared");
                    // Queued turns go with the conversation.
                    Self::stop_worker(db, agent);
                    db.turns.remove(&agent);
                }
                db.messages.remove(&room);
                self.update_activity(db, room);
                self.emit(Event::RoomCleared { category, room });
                Response::Ok
            }
            Request::UpdateAgent { id, patch } => Response::Agent(self.update_agent(db, id, patch)?),
            Request::RemoveAgent { id } => {
                let a = db.agents.iter().find(|a| a.id == id).ok_or_else(|| not_found("agent"))?;
                if is_builtin(a) {
                    return Err(rpc_err(ErrorCode::Conflict, "@chordinator can't be removed: every project keeps its coordinator"));
                }
                self.remove_agent(db, id)?;
                Response::Ok
            }
            Request::ForkRoom { room, through, into, agents, only_agent } => {
                Response::Forked(self.fork_room(this, db, room, through, into, agents, only_agent)?)
            }
            other => return Err(rpc_err(ErrorCode::Internal, format!("not a management request: {other:?}"))),
        })
    }

    /// Cancel `agent`'s running reply (its turn stops at its next step) and
    /// deny its pending questions now.
    pub(super) fn cancel_reply(&self, db: &mut Db, agent: AgentId, reason: &str) {
        if let Some((_, cancel)) = db.running.get(&agent) {
            cancel.store(true, Ordering::SeqCst);
        }
        let pending: Vec<PermissionId> = db.permissions.iter().filter(|p| p.agent == agent).map(|p| p.id).collect();
        for id in pending {
            let _ = self.resolve_permission(db, id, PermissionResolution::Denied { reason: Some(reason.into()) });
        }
    }

    /// Remove an agent: its running reply ends as `Cancelled`, its queue and
    /// questions go, its branch stays without owner, its processes are
    /// released. Emits `AgentRemoved`.
    pub(super) fn remove_agent(&self, db: &mut Db, id: AgentId) -> Result<(), String> {
        let index = db.agents.iter().position(|a| a.id == id).ok_or_else(|| not_found("agent"))?;
        Self::stop_worker(db, id);
        self.cancel_reply(db, id, "agent removed");
        let agent = db.agents.remove(index);
        db.turns.remove(&id);
        db.agentic.last_active.remove(&id);
        if let Some((reply, _)) = db.running.remove(&id) {
            self.end_turn(db, agent.room, reply, MessageStatus::Cancelled);
        }
        if let Some(branches) = db.branches.get_mut(&agent.category) {
            for b in branches.iter_mut().filter(|b| b.owner == Some(id)) {
                b.owner = None;
            }
        }
        self.sz_release(db, &ProcOwner::Agent(id));
        self.emit(Event::AgentRemoved { id, category: agent.category });
        Ok(())
    }

    /// A post's last activity follows its newest message (or its creation).
    fn update_activity(&self, db: &mut Db, room: Room) {
        let Some(id) = room.thread else { return };
        let last = db.messages.get(&room).and_then(|l| l.last()).map(|m| m.created_ms);
        if let Some(t) = db.threads.iter_mut().find(|t| t.channel == room.channel && t.id == id) {
            let updated = last.map_or(t.created_ms, |l| l.max(t.created_ms));
            if t.updated_ms != updated {
                t.updated_ms = updated;
                let t = t.clone();
                self.emit(Event::ThreadUpserted(t));
            }
        }
    }

    fn update_agent(&self, db: &mut Db, id: AgentId, patch: AgentPatch) -> Result<AgentInfo, String> {
        let a = db.agents.iter().find(|a| a.id == id).cloned().ok_or_else(|| not_found("agent"))?;
        if patch.is_empty() {
            return Ok(a);
        }
        if let Some(name) = &patch.name {
            if name.trim().is_empty() || name.chars().any(char::is_control) {
                return Err(rpc_err(ErrorCode::BadRequest, "agent name is empty or spans lines"));
            }
            let name = name.trim();
            if name != a.spec.name && handle(name).is_empty() {
                return Err(rpc_err(ErrorCode::BadRequest, format!("`{name}` can't be @-mentioned: use letters or digits in the name")));
            }
        }
        if a.state.lifecycle() == Lifecycle::Busy {
            return Err(rpc_err(ErrorCode::Conflict, format!("@{} is busy; wait for its turn to end or stop it first", handle(&a.spec.name))));
        }
        let mut spec = a.spec.clone();
        if let Some(name) = patch.name {
            let name = name.trim();
            if handle(name) != handle(&spec.name) {
                if is_builtin(&a) {
                    return Err(rpc_err(ErrorCode::Conflict, "@chordinator can't be renamed"));
                }
                if handle(name) == CHORDINATOR {
                    return Err(rpc_err(ErrorCode::Conflict, "@chordinator is reserved for the project's coordinator"));
                }
                if db.agents.iter().any(|x| x.id != id && x.category == a.category && handle(&x.spec.name) == handle(name)) {
                    return Err(rpc_err(ErrorCode::Conflict, format!("an agent named @{} already exists in this project", handle(name))));
                }
            }
            spec.name = name.to_string();
        }
        let provider_changed = patch.provider.as_ref().is_some_and(|p| *p != spec.provider);
        if let Some(provider) = patch.provider {
            spec.provider = provider;
        }
        // An empty model, or a new provider without one: the provider's default.
        match patch.model.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => spec.model = m.to_string(),
            Some(_) => spec.model = self.default_model(&spec.provider),
            None if provider_changed => spec.model = self.default_model(&spec.provider),
            None => {}
        }
        let asks_pragma = patch.reasoning_effort.as_ref().is_some_and(|e| is_pragma(e.as_deref()));
        if let Some(effort) = patch.reasoning_effort {
            spec.reasoning_effort = effort.map(|e| e.trim().to_string()).filter(|e| !e.is_empty());
        }
        if let Some(t) = patch.tuning {
            spec.tuning = t;
        }
        // Like mlcd: refused where the agent cannot be on Pragma, and a change that takes it away says so.
        let mut pragma_off = None;
        if is_pragma(spec.reasoning_effort.as_deref()) {
            let models = super::seed::models(self.seed == MockSeed::Showcase);
            let tools = models.iter().find(|m| m.provider == spec.provider && m.id == spec.model).and_then(|m| m.caps.tools);
            match mlc_protocol::pragma::block(&spec, &a.meta, tools, None) {
                None => {}
                Some(why) if asks_pragma => return Err(rpc_err(ErrorCode::BadRequest, why.reason())),
                Some(why) => {
                    spec.reasoning_effort = None;
                    pragma_off = Some(format!("Pragma is off: {}", why.reason()));
                }
            }
        }
        if a.spec == spec {
            return Ok(a);
        }
        let mut notice = change_notice(&a.spec, &spec);
        if let Some(off) = pragma_off {
            notice = Some(notice.map_or(off.clone(), |n| format!("{n} {off}")));
        }
        let entry = db.agents.iter_mut().find(|x| x.id == id).expect("found");
        entry.spec = spec;
        let a = entry.clone();
        if let Some(text) = notice {
            self.insert_message(db, system_notice(a.category, a.room, text));
        }
        self.emit(Event::AgentUpserted(a.clone()));
        Ok(a)
    }

    /// A provider's default model: the first `ListModels` lists for it
    /// (`default` when it lists none, like mlcd for such a custom provider).
    fn default_model(&self, provider: &ProviderId) -> String {
        super::seed::models(self.seed == MockSeed::Showcase).into_iter().find(|m| &m.provider == provider).map_or_else(|| "default".to_string(), |m| m.id)
    }

    /// `#channel` or `#forum › title` (mlcd's `room_label`).
    fn room_label(db: &Db, room: Room) -> String {
        let Some(ch) = db.channels.iter().find(|c| c.id == room.channel) else { return "another room".into() };
        match room.thread {
            None => format!("#{}", ch.name),
            Some(t) => format!("#{} › {}", ch.name, db.threads.iter().find(|x| x.id == t).map_or("a post", |x| x.title.as_str())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fork_room(
        &self,
        this: &Arc<MockInner>,
        db: &mut Db,
        room: Room,
        through: Option<MessageId>,
        into: Option<Room>,
        copy_agents: bool,
        only_agent: Option<AgentId>,
    ) -> Result<ForkResult, String> {
        let category = Self::room_category(db, room).ok_or_else(|| not_found("room"))?;
        let source: Vec<Message> = db.messages.get(&room).cloned().unwrap_or_default();
        let end = match through {
            Some(id) => source.iter().position(|m| m.id == id).ok_or_else(|| not_found("message"))? + 1,
            None => source.len(),
        };
        // The message after `through`: a same-project copy's branch starts before it.
        let next_ms = source.get(end).map(|m| m.created_ms);
        let originals: Vec<AgentInfo> = if !copy_agents {
            Vec::new()
        } else {
            let mut residents = db.agents.iter().filter(|a| a.room == room);
            match only_agent {
                Some(o) => {
                    let a = residents.find(|a| a.id == o).cloned().ok_or_else(|| not_found("that agent in this room"))?;
                    if is_builtin(&a) {
                        return Err(rpc_err(ErrorCode::BadRequest, format!("{} is built in: it isn't copied", at_name(&a.spec.name))));
                    }
                    vec![a]
                }
                None => residents.filter(|a| !is_builtin(a)).cloned().collect(),
            }
        };

        // ── destination ──
        let (dest, dest_category) = match into {
            Some(r) => {
                let c = Self::room_category(db, r).ok_or_else(|| not_found("destination room"))?;
                if r == room {
                    return Err(rpc_err(ErrorCode::BadRequest, "a room can't be forked into itself"));
                }
                if db.messages.get(&r).is_some_and(|l| !l.is_empty()) {
                    return Err(rpc_err(ErrorCode::Conflict, "the destination room is not empty"));
                }
                (r, c)
            }
            None => match room.thread {
                None => {
                    let ch = db.channels.iter().find(|c| c.id == room.channel).cloned().expect("room exists");
                    let base = format!("{}-fork", ch.name);
                    let mut name = base.clone();
                    let mut n = 2;
                    while db.channels.iter().any(|c| c.category == category && c.name == name) {
                        name = format!("{base}-{n}");
                        n += 1;
                    }
                    let topic = Some(format!("From #{}", ch.name));
                    (Room::channel(self.add_channel(db, category, &name, ChannelKind::Text, topic).id), category)
                }
                Some(t) => {
                    let forum = db.channels.iter().find(|c| c.id == room.channel).cloned().expect("room exists");
                    let post = db.threads.iter().find(|x| x.id == t).cloned().expect("room exists");
                    let fork = self.add_thread(db, &forum, &format!("{} (fork)", post.title), post.tags.clone());
                    (Room::thread(forum.id, fork.id), category)
                }
            },
        };

        let same_project = dest_category == category;

        // ── agents ──
        let mut pairs = Vec::new();
        let mut names: Vec<(String, String)> = Vec::new();
        for a in originals {
            let mut spec = a.spec.clone();
            spec.name = unique_name(&spec.name, db.agents.iter().filter(|x| x.category == dest_category).map(|x| x.spec.name.as_str()));
            // Across projects the copy starts from `main` (spawn's default).
            let from = if same_project { branch_point(db, category, &a.branch, next_ms) } else { None };
            let copy = self.spawn_agent(this, db, dest_category, spec, AgentPlacement::Existing { room: dest })?;
            if let Some(head) = from
                && let Some(b) = db.branches.get_mut(&dest_category).and_then(|l| l.iter_mut().find(|b| b.name == copy.branch))
            {
                b.head = head;
            }
            pairs.push((a.id, copy.id));
            names.push((a.spec.name, copy.spec.name));
        }

        // ── messages ──
        let mut copied = 0;
        for m in &source[..end] {
            let parts: Vec<Part> = m
                .parts
                .iter()
                .filter(|p| match p {
                    Part::Reasoning { .. } => false,
                    Part::Permission { request } => request.resolution != PermissionResolution::Pending,
                    // They name changes of the source project's repo.
                    Part::Commit { .. } => same_project,
                    _ => true,
                })
                .cloned()
                .collect();
            if parts.is_empty() {
                continue;
            }
            let author = match m.author {
                Author::Agent(old) => Author::Agent(pairs.iter().find(|(o, _)| *o == old).map_or(old, |(_, new)| *new)),
                other => other,
            };
            let status = if m.status == MessageStatus::Streaming { MessageStatus::Complete } else { m.status.clone() };
            let copy = Message { id: MessageId::new(), category: dest_category, room: dest, author, created_ms: m.created_ms, parts, status, place: Default::default() };
            self.insert_message(db, copy);
            copied += 1;
        }

        // ── the notice (not counted) ──
        let source_project = if same_project { None } else { db.categories.iter().find(|c| c.id == category).map(|c| c.name.clone()) };
        let label = match &source_project {
            Some(p) => format!("{} in {p}", Self::room_label(db, room)),
            None => Self::room_label(db, room),
        };
        self.insert_message(db, system_notice(dest_category, dest, fork_notice(&label, copied, &names, source_project.as_deref(), same_project)));
        Ok(ForkResult { room: dest, agents: pairs, copied })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MockOptions, MockSource};
    use super::*;
    use crate::StoreState;
    use crate::source::DataSource;
    use crate::source::SourceEvent;
    use std::time::Duration;

    fn await_db(src: &MockSource, predicate: impl Fn(&Db) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !predicate(&src.inner.db.lock()) {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for the mock worker");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn agent_named(src: &MockSource, name: &str) -> AgentInfo { src.inner.db.lock().agents.iter().find(|a| a.spec.name == name).unwrap().clone() }

    fn fast(permission_every: u32) -> MockSource { MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every }) }

    /// Apply every queued event to `state`.
    fn drain(rx: &mut futures::channel::mpsc::UnboundedReceiver<SourceEvent>, state: &mut StoreState) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let SourceEvent::Event(e) = ev {
                state.apply(&e);
                out.push(e);
            }
        }
        out
    }

    #[test]
    fn no_worker_threads_until_an_agent_has_a_turn_and_they_retire() {
        let src = fast(0);
        assert!(src.inner.db.lock().workers.is_empty(), "seeding starts no thread");
        let atlas = agent_named(&src, "Atlas");
        src.handle(Request::SendMessage { room: atlas.room, text: "hello".into() }).unwrap();
        await_db(&src, |db| db.workers.is_empty() && db.agents.iter().any(|a| a.id == atlas.id && a.state == AgentState::Idle) && !db.running.contains_key(&atlas.id));
        let db = src.inner.db.lock();
        let last = db.messages[&atlas.room].last().unwrap();
        assert_eq!((last.author, &last.status), (Author::Agent(atlas.id), &MessageStatus::Complete));
    }

    #[test]
    fn clearing_a_blocked_turn_drops_the_queue_and_can_restart() {
        let src = fast(1);
        let a = agent_named(&src, "Atlas");
        let send = || src.handle(Request::SendMessage { room: a.room, text: "check status".into() }).unwrap();
        send();
        await_db(&src, |db| db.permissions.iter().any(|p| p.agent == a.id));
        send();
        src.handle(Request::ClearRoom { room: a.room }).unwrap();
        await_db(&src, |db| !db.workers.contains_key(&a.id) && !db.running.contains_key(&a.id));
        {
            let db = src.inner.db.lock();
            assert!(!db.messages.contains_key(&a.room), "the queued turn did not run");
            assert!(!db.permissions.iter().any(|p| p.agent == a.id));
        }
        send();
        await_db(&src, |db| db.permissions.iter().any(|p| p.agent == a.id));
        src.handle(Request::DeleteChannel { id: a.room.channel }).unwrap();
        let db = src.inner.db.lock();
        assert!(!db.permissions.iter().any(|p| p.agent == a.id));
        assert!(!db.workers.contains_key(&a.id));
        assert!(!db.agents.iter().any(|x| x.id == a.id));
        assert!(!db.branches[&a.category].iter().any(|b| b.owner == Some(a.id)));
    }

    #[test]
    fn rename_and_remove_keep_the_right_conversation_and_author() {
        let src = MockSource::new();
        let agent = agent_named(&src, "Bolt");
        let room = agent.room;
        let mut state = StoreState::new();
        state.upsert_agent(agent.clone());
        let mut events = src.events();
        let rename = AgentPatch { name: Some(" ".into()), ..Default::default() };
        assert!(src.handle(Request::UpdateAgent { id: agent.id, patch: rename }).unwrap_err().contains("empty"));
        // Bolt waits on a permission: busy, so it can't be edited yet.
        let sol = || Request::UpdateAgent { id: agent.id, patch: AgentPatch { name: Some("Sol".into()), ..Default::default() } };
        assert!(src.handle(sol()).unwrap_err().starts_with("Conflict:"));
        let pending = src.inner.db.lock().permissions.iter().find(|p| p.agent == agent.id).unwrap().id;
        src.handle(Request::ResolvePermission { id: pending, allow: false, scope: PermissionScope::Once, reason: None }).unwrap();
        src.handle(Request::RenameChannel { id: room.channel, name: "backlog".into() }).unwrap();
        src.handle(Request::RenameThread { id: room.thread.unwrap(), title: " Issue #3 ".into() }).unwrap();
        let Response::Agent(a) = src.handle(sol()).unwrap() else { panic!() };
        assert_eq!(a.spec.name, "Sol");
        let taken = AgentPatch { name: Some("atlas".into()), ..Default::default() };
        assert!(src.handle(Request::UpdateAgent { id: agent.id, patch: taken }).unwrap_err().contains("already exists"));
        src.handle(Request::RemoveAgent { id: agent.id }).unwrap();
        assert!(src.handle(Request::RemoveAgent { id: agent.id }).unwrap_err().starts_with("NotFound:"));
        let channel = src.inner.db.lock().channels.iter().find(|c| c.id == room.channel).cloned().unwrap();
        state.set_categories(src.inner.db.lock().categories.clone());
        state.upsert_channel(channel);
        state.set_threads(room.channel, src.inner.db.lock().threads.iter().filter(|t| t.channel == room.channel).cloned().collect());
        drain(&mut events, &mut state);
        assert_eq!(state.room_title(room), "backlog › Issue #3");
        assert_eq!(state.author_name(Author::Agent(agent.id)), "Sol", "a removed agent keeps its name");
        assert!(!state.agents.contains_key(&agent.id));
        let db = src.inner.db.lock();
        assert!(!db.workers.contains_key(&agent.id));
        assert!(db.permissions.iter().all(|p| p.agent != agent.id));
        assert!(db.branches[&agent.category].iter().any(|b| b.name == agent.branch && b.owner.is_none()), "the branch stays");
        assert!(db.messages[&room].iter().any(|m| m.author == Author::Agent(agent.id)), "its messages stay");
        assert!(db.messages[&room].iter().flat_map(|m| &m.parts).all(|part| {
            !matches!(part, Part::Permission { request } if request.resolution == PermissionResolution::Pending)
        }));
    }

    #[test]
    fn clearing_cancels_only_the_target_room_and_preserves_the_agent() {
        let src = MockSource::new();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (agent, other, untouched) = {
            let mut db = src.inner.db.lock();
            let agent = db.agents.iter().find(|a| a.spec.name == "Bolt").unwrap().clone();
            let other = db.agents.iter().find(|a| a.spec.name == "Atlas").unwrap().room;
            let reply = db.messages[&agent.room].last().unwrap().id;
            db.running.insert(agent.id, (reply, cancelled.clone()));
            (agent, other, db.messages[&other].clone())
        };
        let mut events = src.events();
        src.handle(Request::ClearRoom { room: agent.room }).unwrap();
        let mut state = StoreState::new();
        let evs = drain(&mut events, &mut state);
        assert!(evs.iter().any(|e| matches!(e, Event::RoomCleared { room, category } if *room == agent.room && *category == agent.category)));
        let db = src.inner.db.lock();
        assert!(cancelled.load(Ordering::SeqCst));
        assert_eq!(db.messages[&other], untouched);
        assert!(db.agents.iter().any(|a| a.id == agent.id));
        assert!(db.permissions.iter().all(|p| p.agent != agent.id));
        assert!(!db.messages.contains_key(&agent.room));
        let post = db.threads.iter().find(|t| Some(t.id) == agent.room.thread).unwrap();
        assert_eq!(post.updated_ms, post.created_ms, "an empty post's activity is its creation");
        drop(db);
        assert!(src.handle(Request::ClearRoom { room: Room::channel(ChannelId::new()) }).unwrap_err().starts_with("NotFound:"));
    }

    #[test]
    fn message_clear_and_post_removal_are_scoped_and_ordered() {
        let src = MockSource::new();
        let (agent, page) = {
            let db = src.inner.db.lock();
            let agent = db.agents.iter().find(|a| a.spec.name == "Bolt").unwrap();
            (agent.clone(), db.messages[&agent.room].clone())
        };
        let room = agent.room;
        let id = page.iter().find(|m| m.parts.iter().any(|p| matches!(p, Part::Permission { .. }))).unwrap().id;
        let mut events = src.events();
        assert!(src.handle(Request::DeleteMessage { id: MessageId::new() }).unwrap_err().starts_with("NotFound:"));
        src.handle(Request::DeleteMessage { id }).unwrap();
        {
            let db = src.inner.db.lock();
            assert_eq!(db.messages[&room].len(), page.len() - 1);
            assert!(db.permissions.iter().all(|p| p.agent != agent.id), "its question is denied");
            assert!(db.agents.iter().any(|a| a.id == agent.id && a.state == AgentState::Idle));
        }
        src.handle(Request::ClearRoom { room }).unwrap();
        {
            let db = src.inner.db.lock();
            assert!(!db.messages.contains_key(&room));
            assert!(db.agents.iter().any(|a| a.id == agent.id));
            assert!(db.threads.iter().any(|t| Some(t.id) == room.thread));
        }
        src.handle(Request::DeleteThread { id: room.thread.unwrap() }).unwrap();
        assert!(src.handle(Request::ClearRoom { room }).is_err());
        assert!(src.handle(Request::DeleteThread { id: room.thread.unwrap() }).unwrap_err().starts_with("NotFound:"));
        {
            let db = src.inner.db.lock();
            assert!(db.agents.iter().all(|a| a.room != room));
            assert!(db.threads.iter().all(|t| Some(t.id) != room.thread));
            assert!(db.threads.iter().any(|t| t.channel == room.channel), "other posts stay");
        }

        // The events, applied to a store that is loading the post meanwhile.
        let forum = room.channel;
        let mut state = StoreState::new();
        state.set_threads(forum, src.inner.db.lock().threads.iter().filter(|t| t.channel == forum).cloned().collect());
        state.upsert_thread(ForumThread {
            id: room.thread.unwrap(),
            channel: forum,
            category: agent.category,
            title: "post".into(),
            tags: vec![],
            created_ms: 1,
            updated_ms: 1,
        });
        state.upsert_agent(agent.clone());
        state.select_room(Some(room));
        state.begin_history_load(room);
        let mut order = Vec::new();
        while let Ok(ev) = events.try_recv() {
            let SourceEvent::Event(ev) = ev else { continue };
            state.apply(&ev);
            match ev {
                Event::MessageDeleted { id: m, room: r, .. } => {
                    assert_eq!((m, r), (id, room));
                    // The page in flight still has it: the deletion is replayed onto it.
                    state.finish_history_load(room, page.clone(), 50);
                    assert!(state.message(room, id).is_none());
                    assert_eq!(state.messages(room).len(), page.len() - 1);
                    order.push("message");
                }
                Event::RoomCleared { room: r, .. } => {
                    assert_eq!(r, room);
                    assert!(state.messages(room).is_empty());
                    assert_eq!(state.selected_room, Some(room));
                    order.push("cleared");
                }
                Event::AgentRemoved { id: a, .. } => {
                    assert_eq!(a, agent.id);
                    order.push("agent");
                }
                Event::ThreadDeleted { id: t, forum: f, category } => {
                    assert_eq!((Some(t), f, category), (room.thread, forum, agent.category));
                    assert!(state.history(room).is_none());
                    assert!(state.selected_room.is_none());
                    assert!(state.thread(forum, t).is_none());
                    order.push("post");
                }
                _ => {}
            }
        }
        assert_eq!(order, ["message", "cleared", "agent", "post"]);
    }

    #[test]
    fn deleting_a_streaming_reply_cancels_it_and_a_deleted_prompt_does_not_run() {
        let src = fast(1);
        let a = agent_named(&src, "Atlas");
        let Response::Message(first) = src.handle(Request::SendMessage { room: a.room, text: "first".into() }).unwrap() else { panic!() };
        await_db(&src, |db| db.permissions.iter().any(|p| p.agent == a.id));
        // Queue a second prompt behind the blocked turn, then delete it.
        let Response::Message(second) = src.handle(Request::SendMessage { room: a.room, text: "second".into() }).unwrap() else { panic!() };
        src.handle(Request::DeleteMessage { id: second.id }).unwrap();
        let reply = src.inner.db.lock().running[&a.id].0;
        src.handle(Request::DeleteMessage { id: reply }).unwrap();
        await_db(&src, |db| !db.workers.contains_key(&a.id) && !db.running.contains_key(&a.id));
        let db = src.inner.db.lock();
        let ids: Vec<MessageId> = db.messages[&a.room].iter().filter(|m| m.created_ms >= first.created_ms).map(|m| m.id).collect();
        assert_eq!(ids, [first.id], "the reply is gone and no turn ran for the deleted prompt");
        assert!(db.permissions.iter().all(|p| p.agent != a.id), "the reply's question is withdrawn");
        assert_eq!(db.agents.iter().find(|x| x.id == a.id).unwrap().state, AgentState::Idle);
    }

    #[test]
    fn update_agent_validates_and_changes_the_model() {
        let src = MockSource::new();
        let quill = agent_named(&src, "Quill");
        let patch = AgentPatch { provider: Some(ProviderId::OpenAi), model: Some("gpt-5".into()), reasoning_effort: Some(Some("high".into())), name: None, tuning: Default::default() };
        let Response::Agent(a) = src.handle(Request::UpdateAgent { id: quill.id, patch }).unwrap() else { panic!() };
        assert_eq!((a.spec.provider.clone(), a.spec.model.as_str(), a.spec.reasoning_effort.as_deref()), (ProviderId::OpenAi, "gpt-5", Some("high")));
        assert_eq!((a.room, a.branch.as_str()), (quill.room, quill.branch.as_str()), "same room and branch");
        let clear = AgentPatch { reasoning_effort: Some(None), ..Default::default() };
        let Response::Agent(a) = src.handle(Request::UpdateAgent { id: quill.id, patch: clear }).unwrap() else { panic!() };
        assert_eq!(a.spec.reasoning_effort, None);
        // Renaming to a case variant of its own name is not a conflict.
        let same = AgentPatch { name: Some("QUILL".into()), ..Default::default() };
        let Response::Agent(a) = src.handle(Request::UpdateAgent { id: quill.id, patch: same }).unwrap() else { panic!() };
        assert_eq!(a.spec.name, "QUILL");
        let reserved = AgentPatch { name: Some("@Chordinator".into()), ..Default::default() };
        assert!(src.handle(Request::UpdateAgent { id: quill.id, patch: reserved }).unwrap_err().contains("reserved"));
        let missing = Request::UpdateAgent { id: AgentId::new(), patch: AgentPatch::default() };
        assert!(src.handle(missing).unwrap_err().starts_with("NotFound:"));
    }

    /// Like mlcd: a name must have a mention handle, an empty model (or a new
    /// provider without one) is the provider's default, and a notice in the
    /// agent's room says what changed.
    #[test]
    fn update_agent_follows_mlcd_on_names_default_models_and_notices() {
        let src = MockSource::new();
        let quill = agent_named(&src, "Quill");
        let update = |patch: AgentPatch| src.handle(Request::UpdateAgent { id: quill.id, patch });
        let spec = |r: Result<Response, String>| match r.unwrap() {
            Response::Agent(a) => a.spec,
            other => panic!("unexpected {other:?}"),
        };
        let notices = || -> Vec<String> {
            src.inner.db.lock().messages[&quill.room].iter().filter(|m| m.author == Author::System).map(Message::text).collect()
        };
        let before = notices().len();

        // A name nobody can @-mention is refused, and nothing changes.
        let err = update(AgentPatch { name: Some(" !!! ".into()), ..Default::default() }).unwrap_err();
        assert!(err.starts_with("BadRequest:") && err.contains("can't be @-mentioned"), "{err}");
        assert_eq!(agent_named(&src, "Quill").spec, quill.spec);
        assert_eq!(notices().len(), before);

        // An empty model: the provider's default (the first ListModels lists).
        let s = spec(update(AgentPatch { model: Some("  ".into()), ..Default::default() }));
        assert_eq!((&s.provider, s.model.as_str()), (&ProviderId::ClaudeCode, "sonnet"), "Quill is already on the default");
        let s = spec(update(AgentPatch { model: Some("opus".into()), ..Default::default() }));
        assert_eq!(s.model, "opus");
        let s = spec(update(AgentPatch { model: Some(String::new()), ..Default::default() }));
        assert_eq!(s.model, "sonnet");
        // A new provider without a model: that provider's default, not the old model.
        let s = spec(update(AgentPatch { provider: Some(ProviderId::OpenAi), ..Default::default() }));
        assert_eq!((&s.provider, s.model.as_str()), (&ProviderId::OpenAi, "gpt-5-codex"));
        // The same provider again without a model keeps the model.
        let s = spec(update(AgentPatch { provider: Some(ProviderId::OpenAi), reasoning_effort: Some(Some("high".into())), ..Default::default() }));
        assert_eq!((s.model.as_str(), s.reasoning_effort.as_deref()), ("gpt-5-codex", Some("high")));
        let s = spec(update(AgentPatch { name: Some("Scribe".into()), ..Default::default() }));
        assert_eq!(s.name, "Scribe");

        // One notice per change that showed, in mlcd's words.
        let posted = notices()[before..].to_vec();
        assert_eq!(
            posted,
            [
                "It now uses claude-code/opus with medium reasoning effort.",
                "It now uses claude-code/sonnet with medium reasoning effort.",
                "It now uses openai/gpt-5-codex with medium reasoning effort. Its backend session starts over with the new provider.",
                "It now uses openai/gpt-5-codex with high reasoning effort.",
                "This agent is now called @scribe (it was @quill).",
            ]
        );
        // A no-op patch posts nothing.
        spec(update(AgentPatch { model: Some("gpt-5-codex".into()), ..Default::default() }));
        assert_eq!(notices().len(), before + posted.len());
    }

    #[test]
    fn unique_names_follow_the_copy_and_fork_rules() {
        // mlcd's rule: the name itself when it is free in the destination project.
        assert_eq!(unique_name("Atlas", std::iter::empty()), "Atlas");
        assert_eq!(unique_name("Atlas", ["Iris"].into_iter()), "Atlas");
        assert_eq!(unique_name("Atlas", ["Atlas"].into_iter()), "Atlas-copy");
        assert_eq!(unique_name("Atlas", ["atlas"].into_iter()), "Atlas-copy", "compared by handle");
        assert_eq!(unique_name("Atlas", ["Atlas", "atlas-copy", "Atlas-copy-2"].into_iter()), "Atlas-copy-3");
        assert_eq!(unique_name("general-fork", ["general"].into_iter()), "general-fork");
        assert_eq!(unique_name("general-fork", ["general-fork"].into_iter()), "general-fork-2");
    }

    fn forked(r: Result<Response, String>) -> ForkResult {
        match r.unwrap() {
            Response::Forked(f) => f,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn has_commit(m: &Message) -> bool { m.parts.iter().any(|p| matches!(p, Part::Commit { .. })) }

    /// Like mlcd's `ForkRoom`: names kept when free, commit cards only within
    /// a project, a closing "Forked from …" notice, branch points, and no copy
    /// of the built-in agent.
    #[test]
    fn fork_room_follows_mlcd() {
        let src = MockSource::new();
        let atlas = agent_named(&src, "Atlas");
        let (source, website, atlas_head) = {
            let db = src.inner.db.lock();
            let website = db.categories.iter().find(|c| c.name == "website").unwrap().id;
            let head = db.branches[&atlas.category].iter().find(|b| b.name == atlas.branch).unwrap().head;
            (db.messages[&atlas.room].clone(), website, head)
        };
        assert!(source.iter().any(has_commit), "the seed has a commit card in #general");
        let branch_head = |category: CategoryId, branch: &str| src.inner.db.lock().branches[&category].iter().find(|b| b.name == branch).unwrap().head;

        // ── within the project ──
        let f = forked(src.handle(Request::ForkRoom { room: atlas.room, through: None, into: None, agents: true, only_agent: None }));
        let copy = src.inner.db.lock().agents.iter().find(|a| a.id == f.agents[0].1).cloned().unwrap();
        assert_eq!(copy.spec.name, "Atlas-copy", "the original's name is taken in its own project");
        assert_eq!(branch_head(copy.category, &copy.branch), atlas_head, "the copy's branch starts where the original's stands");
        let msgs = src.inner.db.lock().messages[&f.room].clone();
        assert_eq!(msgs.len() as u32, f.copied + 1, "the notice is not counted");
        assert!(msgs.iter().any(has_commit), "commit cards stay within a project");
        let last = msgs.last().unwrap();
        assert_eq!(last.author, Author::System);
        assert_eq!(
            last.text(),
            format!(
                "Forked from #general: {} messages copied. @atlas-copy is a copy of @atlas. A copy's branch starts where its original's branch stood at that point.",
                f.copied
            )
        );

        // ── into another project ──
        let Response::Channel(dest) =
            src.handle(Request::CreateChannel { category: website, name: "imported".into(), kind: ChannelKind::Text, topic: None }).unwrap()
        else {
            panic!()
        };
        let into = Room::channel(dest.id);
        let f = forked(src.handle(Request::ForkRoom { room: atlas.room, through: None, into: Some(into), agents: true, only_agent: None }));
        assert_eq!(f.room, into);
        let copy = src.inner.db.lock().agents.iter().find(|a| a.id == f.agents[0].1).cloned().unwrap();
        assert_eq!((copy.spec.name.as_str(), copy.category), ("Atlas", website), "the name is free in the other project");
        assert_eq!(branch_head(website, &copy.branch), branch_head(website, "main"), "across projects the copy starts from main");
        let msgs = src.inner.db.lock().messages[&into].clone();
        assert_eq!(msgs.len() as u32, f.copied + 1);
        assert!(!msgs.iter().any(has_commit), "commit cards name the source repo's changes: dropped");
        assert!(msgs.iter().all(|m| m.category == website));
        assert_eq!(
            msgs.last().unwrap().text(),
            format!(
                "Forked from #general in malachite: {} messages copied. @atlas is a copy of @atlas of malachite. A copy's branch starts from this project's main.",
                f.copied
            )
        );

        // ── a fork without agents still says where it came from ──
        let first = source[0].id;
        let f = forked(src.handle(Request::ForkRoom { room: atlas.room, through: Some(first), into: None, agents: false, only_agent: None }));
        assert_eq!((f.copied, f.agents.len()), (1, 0));
        assert_eq!(src.inner.db.lock().messages[&f.room].last().unwrap().text(), "Forked from #general: 1 message copied.");

        // ── the built-in agent ──
        let chordinator = AgentSpec { name: "Chordinator".into(), ..atlas.spec.clone() };
        let req = Request::SpawnAgent { category: atlas.category, spec: chordinator, placement: AgentPlacement::Existing { room: atlas.room }, initial_prompt: None };
        let Response::Agent(c) = src.handle(req).unwrap() else { panic!() };
        let rooms = src.inner.db.lock().channels.len();
        let err = src.handle(Request::ForkRoom { room: atlas.room, through: None, into: None, agents: true, only_agent: Some(c.id) }).unwrap_err();
        assert_eq!(err, "BadRequest: @chordinator is built in: it isn't copied");
        assert_eq!(src.inner.db.lock().channels.len(), rooms, "nothing is created");
        let f = forked(src.handle(Request::ForkRoom { room: atlas.room, through: None, into: None, agents: true, only_agent: None }));
        assert_eq!(f.agents.len(), 1, "the room's other agents are copied, not the built-in one");
    }
}
