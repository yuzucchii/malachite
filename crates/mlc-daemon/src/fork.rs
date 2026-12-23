//! GUI port: `ForkRoom`, which copies a conversation into a new sibling room or an
//! empty existing one, together with copies of the room's agents.
//!
//! Nothing changes until every check has passed:
//! 1. Source: the room's messages up to and including `through`, oldest first.
//!    Streaming messages are taken in their in-memory form. Agents: the room's
//!    residents without `@chordinator`, or only `only_agent`. Providers must be available.
//! 2. Destination: `into` must exist, differ from the source and be empty. It may
//!    be in another project (project forks). Without `into`, a new sibling is made:
//!    `<name>-fork` (`-fork-2`, …; topic "From #<name>") for a channel, or
//!    `<title> (fork)` with the same tags for a post.
//! 3. Each agent is spawned again in the destination through the normal spawn path
//!    (same spec, online cap, its own branch and working copy). The copy keeps the
//!    original's name when the destination project has no agent of that name;
//!    otherwise it is named `<name>-copy`, `-copy-2`, … (the mock's rule). In the same
//!    project, the copy's branch starts where the original's stood at the fork point:
//!    the last change made before the message after `through` was written, or the
//!    head when the whole room is copied. In another project it starts from `main`.
//! 4. Messages: new ids, the destination room and category, and agent authors
//!    remapped to their copies (an agent not copied keeps its id). Reasoning and
//!    pending permission cards are dropped; resolved ones are kept. Commit cards are
//!    kept within a project and dropped across projects, because they name changes of
//!    the source repo. Streaming becomes complete, messages left empty are skipped,
//!    and `created_ms` is kept. A turn that others interrupted is interrupted at the same
//!    spots in the copy (`Message::place`). The copies are written in one transaction and then
//!    announced as `MessageCreated`.
//! 5. A system notice ends the copy. It says where the fork came from and who copies
//!    whom, and is not counted in `copied`.
//!
//! If a step fails, the copies (records, working copies, branches) and the new room
//! are removed again. A copy's actor is waited for first (as for `RemoveAgent`);
//! a working copy whose uncommitted files can't be saved is kept (moved to
//! `kept/`, logged) instead of deleted.
//!
//! How copies get the conversation:
//! * Chat-loop agents load their room's history (up to 200 messages) on their first
//!   turn, so they see the copied messages, with the original's messages as their own.
//! * External-loop agents (Claude Code) start a fresh session without history. The
//!   first message handed to them (a delivery, or another agent's post) gets a
//!   one-time `<malachite-context>` block after the request. The request stays the
//!   first line: the actor takes it as the current task and as the summary of the
//!   turn's auto-commit, and ranks the repo map against it. The block says where
//!   the fork came from and whom they copy, and holds the copied conversation: the
//!   newest messages that fit [`CONTEXT_BUDGET`], with a pointer to `read_channel`
//!   for the rest. It is kept in the setting `fork.context.<agent>` until it has
//!   been handed over, so it survives restarts. Clearing the room or removing the
//!   agent drops it.

use crate::core::{AgentRt, Core, RpcResult, blocking};
use crate::lifecycle::is_builtin;
use crate::ops;
use crate::routing::at_name;
use mlc_agent::AgentCommand;
use mlc_llm::Backend;
use mlc_protocol::manage::ForkResult;
use mlc_protocol::mention::handle as mention_handle;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Settings key prefix of the pending fork contexts (`fork.context.<agent id>`).
pub(crate) const CONTEXT_PREFIX: &str = "fork.context.";
/// Most bytes of copied conversation put in a fork context.
pub(crate) const CONTEXT_BUDGET: usize = 24 * 1024;
/// Most characters of one message's text in a fork context.
const CONTEXT_MESSAGE_CHARS: usize = 4000;
/// Most changesets walked back to find a copy's branch point.
const MAX_BRANCH_WALK: usize = 10_000;

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::ForkRoom { room, through, into, agents, only_agent } => {
            let c = core.clone();
            // Detached: a client that disconnects can't leave a fork half done.
            crate::handlers::detached(async move { fork_room(&c, room, through, into, agents, only_agent).await }).await.map(Response::Forked)
        }
        other => Err(RpcError::internal(format!("not a fork request: {other:?}"))),
    }
}

/// Where the copy goes.
enum Plan {
    Existing(Room),
    Channel { source: String },
    Thread { forum: ChannelId, title: String, tags: Vec<String> },
}

/// What a fork created so far (undone if a later step fails).
#[derive(Default)]
struct Created {
    room: Option<NewRoom>,
    copies: Vec<AgentInfo>,
}

enum NewRoom {
    Channel { id: ChannelId, category: CategoryId },
    Thread { id: ThreadId, forum: ChannelId, category: CategoryId },
}

pub(crate) async fn fork_room(
    core: &Arc<Core>,
    room: Room,
    through: Option<MessageId>,
    into: Option<Room>,
    copy_agents: bool,
    only_agent: Option<AgentId>,
) -> RpcResult<ForkResult> {
    // ── 1. what to copy ──
    let category = core.room_category(room)?;
    let (mut source, next_ms) = {
        let c = core.clone();
        blocking(move || Ok(c.store.messages_through(room, through)?)).await?
    };
    for m in &mut source {
        if let Some(live) = core.live_message(m.id) {
            *m = live;
        } else if m.status == MessageStatus::Streaming
            && let Ok(Some(now)) = core.store.get_message(m.id)
        {
            // Finished since it was read: its final form.
            *m = now;
        }
    }
    let originals: Vec<AgentInfo> = if !copy_agents {
        Vec::new()
    } else {
        let residents = core.store.agents_in_room(room)?;
        match only_agent {
            Some(o) => {
                let a = residents.into_iter().find(|a| a.id == o).ok_or_else(|| RpcError::not_found("that agent in this room"))?;
                if is_builtin(&a) {
                    return Err(RpcError::bad_request(format!("{} is built in: it isn't copied", at_name(&a.spec.name))));
                }
                vec![a]
            }
            None => residents.into_iter().filter(|a| !is_builtin(a)).collect(),
        }
    };
    for a in &originals {
        if core.backend(&a.spec.provider).is_none() {
            return Err(RpcError::bad_request(format!(
                "{} can't be copied: provider `{}` is not available",
                at_name(&a.spec.name),
                a.spec.provider
            )));
        }
    }

    // ── 2. where it goes ──
    let (plan, dest_category) = match into {
        Some(r) => {
            if r == room {
                return Err(RpcError::bad_request("a room can't be forked into itself"));
            }
            let c = core.room_category(r)?;
            if core.store.message_count(r)? > 0 || !core.live_in_room(r).is_empty() {
                return Err(RpcError::new(ErrorCode::Conflict, "the destination room is not empty"));
            }
            (Plan::Existing(r), c)
        }
        None => match room.thread {
            None => (Plan::Channel { source: core.channel(room.channel)?.name }, category),
            Some(t) => {
                let th = core.store.get_thread(t)?.ok_or_else(|| RpcError::not_found(format!("thread {t}")))?;
                (Plan::Thread { forum: th.channel, title: th.title, tags: th.tags }, category)
            }
        },
    };
    core.cat_rt(dest_category)?;

    let mut created = Created::default();
    match build(core, room, category, &source, next_ms, &originals, plan, dest_category, &mut created).await {
        Ok(r) => Ok(r),
        Err(e) => {
            tracing::warn!("fork of room {room:?} failed ({}); undoing it", e.message);
            rollback(core, created).await;
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn build(
    core: &Arc<Core>,
    room: Room,
    category: CategoryId,
    source: &[Message],
    next_ms: Option<u64>,
    originals: &[AgentInfo],
    plan: Plan,
    dest_category: CategoryId,
    created: &mut Created,
) -> RpcResult<ForkResult> {
    let same_project = dest_category == category;
    let dest = match plan {
        Plan::Existing(r) => r,
        Plan::Channel { source } => {
            let name = ops::free_channel_name(core, category, &format!("{source}-fork"))?;
            let ch = ops::create_channel(core, category, &name, ChannelKind::Text, Some(format!("From #{source}")))?;
            created.room = Some(NewRoom::Channel { id: ch.id, category });
            Room::channel(ch.id)
        }
        Plan::Thread { forum, title, tags } => {
            let th = ops::create_thread(core, forum, &format!("{title} (fork)"), tags)?;
            created.room = Some(NewRoom::Thread { id: th.id, forum, category });
            Room::thread(forum, th.id)
        }
    };

    // ── 3. the agents ──
    let mut taken: Vec<String> = core.store.list_agents(Some(dest_category))?.into_iter().map(|a| a.spec.name).collect();
    let repo = if same_project && !originals.is_empty() { Some(core.cat_rt(category)?.repo.clone()) } else { None };
    for a in originals {
        let mut spec = a.spec.clone();
        spec.name = copy_name(&a.spec.name, &taken);
        taken.push(spec.name.clone());
        let from = match &repo {
            Some(repo) => {
                let (repo, branch) = (repo.clone(), a.branch.clone());
                blocking(move || Ok(branch_point(&repo, &branch, next_ms))).await?
            }
            None => None,
        };
        let copy = core.spawn_agent_from(dest_category, spec, AgentPlacement::Existing { room: dest }, None, false, from).await?;
        created.copies.push(copy);
    }
    let pairs: Vec<(AgentId, AgentId)> = originals.iter().zip(&created.copies).map(|(o, c)| (o.id, c.id)).collect();

    // ── 4. the messages ──
    let map: HashMap<AgentId, AgentId> = pairs.iter().copied().collect();
    let copies: Vec<Message> = source.iter().filter_map(|m| copy_message(m, dest, dest_category, &map, same_project)).collect();
    let copies = {
        let c = core.clone();
        blocking(move || {
            let mut copies = copies;
            let places = c.store.insert_messages(&copies)?;
            for (m, place) in copies.iter_mut().zip(places) {
                m.place = place;
            }
            Ok(copies)
        })
        .await?
    };
    let copied = copies.len() as u32;
    // Already stored: announced only (one transaction instead of one per message).
    for m in &copies {
        let _ = core.bus.send(Event::MessageCreated(m.clone()));
    }

    // ── 5. context for external-loop copies, and the notice ──
    let source_label = room_label(core, room, (!same_project).then_some(category));
    let mut names: HashMap<AgentId, String> = HashMap::new();
    for cat in [category, dest_category] {
        for a in core.store.list_agents(Some(cat)).unwrap_or_default() {
            names.insert(a.id, a.spec.name);
        }
    }
    for (orig, copy) in originals.iter().zip(&created.copies) {
        names.insert(copy.id, copy.spec.name.clone());
        if matches!(core.backend(&copy.spec.provider), Some(Backend::Agent(_))) {
            let text = fork_context(&source_label, orig, copy, same_project, &copies, &names);
            core.set_fork_context(copy.id, &text);
        }
    }
    let pairs_named: Vec<(&str, &str)> = originals.iter().zip(&created.copies).map(|(o, c)| (o.spec.name.as_str(), c.spec.name.as_str())).collect();
    let source_project = if same_project { None } else { core.category(category).ok().map(|c| c.name) };
    let text = notice(&source_label, copied, &pairs_named, source_project.as_deref(), same_project);
    core.publish(Event::MessageCreated(crate::agents::text_message(dest_category, dest, Author::System, &text)));
    tracing::info!("forked room {room:?} into {dest:?}: {copied} message(s), {} agent(s)", pairs.len());
    Ok(ForkResult { room: dest, agents: pairs, copied })
}

/// Undo a failed fork: its agents' copies (actor, working copy, branch,
/// record) and the room it created.
async fn rollback(core: &Arc<Core>, created: Created) {
    if !created.copies.is_empty() {
        let _guard = core.lifecycle.lock().await;
        for a in &created.copies {
            if !core.pause_actor(a.id).await.exited {
                // `Core::publish` won't let its late state changes bring the record back.
                tracing::warn!("fork rollback: agent {:?} did not stop in time; removing it anyway", a.id);
            }
            let info = core.store.get_agent(a.id).ok().flatten().unwrap_or_else(|| a.clone());
            // (Kept work is logged by discard_agent_files: the fork failed, nobody waits for a notice.)
            let _kept = core.discard_agent_files(&info).await;
            if let Ok(rt) = core.cat_rt(info.category) {
                let (repo, branch) = (rt.repo.clone(), info.branch.clone());
                let _ = blocking(move || {
                    if let Err(e) = repo.delete_branch(&branch) {
                        tracing::warn!("fork rollback: delete branch {branch}: {e}");
                    }
                    Ok(())
                })
                .await;
            }
            if let Err(e) = core.store.delete_agent(a.id) {
                tracing::warn!("fork rollback: delete agent {:?}: {e}", a.id);
            }
            core.forget_agent(a.id);
            core.publish(Event::AgentRemoved { id: a.id, category: info.category });
        }
    }
    match created.room {
        Some(NewRoom::Channel { id, category }) => {
            if let Err(e) = core.store.delete_channel(id) {
                tracing::warn!("fork rollback: delete channel {id:?}: {e}");
            }
            core.publish(Event::ChannelDeleted { id, category });
        }
        Some(NewRoom::Thread { id, forum, category }) => {
            if let Err(e) = core.store.delete_thread(id) {
                tracing::warn!("fork rollback: delete thread {id:?}: {e}");
            }
            core.publish(Event::ThreadDeleted { id, forum, category });
        }
        None => {}
    }
}

/// The copy's name: the original's when no agent of `taken` has its handle,
/// else `<name>-copy`, `<name>-copy-2`, … (a name ending in `-fork` is tried
/// as is first), unique by mention handle (the mock's rule).
fn copy_name(name: &str, taken: &[String]) -> String {
    let used: HashSet<String> = taken.iter().map(|n| mention_handle(n)).collect();
    if !used.contains(&mention_handle(name)) {
        return name.to_string();
    }
    let base = if name.ends_with("-fork") { name.to_string() } else { format!("{name}-copy") };
    if !used.contains(&mention_handle(&base)) {
        return base;
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !used.contains(&mention_handle(n))).expect("an unused name")
}

/// Where a copy's branch starts: `branch`'s last change made before
/// `before_ms` (its head when `None`), as a changeset id. `None` (= `main`)
/// when the branch is gone or held nothing then.
fn branch_point(repo: &mlc_vcs::Repo, branch: &str, before_ms: Option<u64>) -> Option<String> {
    let head = repo.head(branch).ok()?;
    let mut cs = head;
    if let Some(before) = before_ms {
        let mut steps = 0usize;
        loop {
            if cs == ChangesetId::NULL {
                return None;
            }
            let info = repo.changeset(&cs).ok()?;
            if info.created_ms < before {
                break;
            }
            steps += 1;
            if steps >= MAX_BRANCH_WALK {
                tracing::debug!("branch point of {branch}: more than {MAX_BRANCH_WALK} changes after the fork point; using its head");
                cs = head;
                break;
            }
            // First parents follow the branch's own line (a merge's first parent is its target).
            cs = *info.parents.first()?;
        }
    }
    (cs != ChangesetId::NULL).then(|| cs.to_hex())
}

/// One message's copy for `dest` (`None` when nothing of it is kept). Its `place` is still the one in the source room:
/// `Store::insert_messages` moves it.
fn copy_message(m: &Message, dest: Room, category: CategoryId, map: &HashMap<AgentId, AgentId>, keep_commits: bool) -> Option<Message> {
    let mut copy = m.clone();
    copy.retain_parts(|p| match p {
        Part::Reasoning { .. } => false,
        Part::Permission { request } => request.resolution != PermissionResolution::Pending,
        Part::Commit { .. } => keep_commits,
        _ => true,
    });
    if copy.parts.is_empty() {
        return None;
    }
    let author = match m.author {
        Author::Agent(a) => Author::Agent(map.get(&a).copied().unwrap_or(a)),
        other => other,
    };
    let status = if m.status == MessageStatus::Streaming { MessageStatus::Complete } else { m.status.clone() };
    Some(Message { id: MessageId::new(), category, room: dest, author, status, ..copy })
}

/// `#general` / `#forum › title`, with `in <project>` when `project` is given.
fn room_label(core: &Core, room: Room, project: Option<CategoryId>) -> String {
    let label = core.room_label(room).unwrap_or_else(|| "another room".into());
    match project.and_then(|c| core.category(c).ok()) {
        Some(cat) => format!("{label} in {}", cat.name),
        None => label,
    }
}

/// The system notice at the end of a fork.
/// `from_project`: the source project's name, for a fork into another project.
fn notice(source: &str, copied: u32, pairs: &[(&str, &str)], from_project: Option<&str>, same_project: bool) -> String {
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

/// The one-time context of an external-loop copy (see the module docs).
fn fork_context(source: &str, orig: &AgentInfo, copy: &AgentInfo, same_project: bool, msgs: &[Message], names: &HashMap<AgentId, String>) -> String {
    let (me, was) = (at_name(&copy.spec.name), at_name(&orig.spec.name));
    let branch = if same_project {
        format!("Your branch `{}` starts where {was}'s branch stood at that point.", copy.branch)
    } else {
        format!("Your branch `{}` starts from this project's main.", copy.branch)
    };
    let mut out = format!(
        "<malachite-context>\nThis conversation was forked from {source}. You are {me}, a copy of {was}: what follows happened before the fork, and the messages marked [you] were {was}'s and are now yours. {branch}\n"
    );
    // In the order people see them: a turn that others interrupted goes on below what they said. Newest first until the
    // budget is spent, then shown oldest first.
    let blocks = mlc_protocol::timeline::project(msgs, 0);
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    for s in blocks.iter().rev() {
        let line = render_line(&s.excerpt(msgs), s.continued(), copy.id, names);
        if used + line.len() > CONTEXT_BUDGET && !lines.is_empty() {
            break;
        }
        used += line.len() + 1;
        lines.push(line);
    }
    let omitted = blocks[..blocks.len() - lines.len()].iter().map(|s| s.msg).collect::<HashSet<_>>().len();
    if msgs.is_empty() {
        out.push_str("Nothing had been said in the room yet.\n");
    } else if omitted > 0 {
        out.push_str(&format!(
            "The last {} of {} messages (read the {omitted} earlier ones with the read_channel tool):\n",
            msgs.len() - omitted,
            msgs.len()
        ));
    } else {
        out.push_str("The conversation:\n");
    }
    for line in lines.iter().rev() {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("</malachite-context>");
    out
}

/// `[speaker] text [markers]` for one message of a fork context, or for a block of one that others interrupted.
fn render_line(m: &Message, continued: bool, me: AgentId, names: &HashMap<AgentId, String>) -> String {
    let speaker = match m.author {
        Author::Human => "person".to_string(),
        Author::System => "Malachite".to_string(),
        Author::Agent(a) if a == me => "you".to_string(),
        Author::Agent(a) => names.get(&a).map(|n| at_name(n)).unwrap_or_else(|| "a removed agent".into()),
    };
    let mut body = m.text();
    if body.chars().count() > CONTEXT_MESSAGE_CHARS {
        body = body.chars().take(CONTEXT_MESSAGE_CHARS).collect::<String>() + " […]";
    }
    let mut tools: Vec<&str> = Vec::new();
    for p in &m.parts {
        match p {
            Part::ToolCall { name, .. } if !tools.contains(&name.as_str()) => tools.push(name),
            Part::Commit { changeset, summary, .. } => body.push_str(&format!(" [committed {}: {}]", changeset.short(), summary)),
            Part::Attachment { attachment } => body.push_str(&format!(" [attached {}]", attachment.name)),
            Part::FilesSent { sent } => body.push_str(&format!(" [{}]", sent.line())),
            _ => {}
        }
    }
    if !tools.is_empty() {
        body.push_str(&format!(" [used {}]", tools.join(", ")));
    }
    let continued = if continued { " (continued)" } else { "" };
    format!("[{speaker}]{continued} {}", body.trim())
}

/// `text` with a fork context after it. The request comes first: the actor
/// reads its first line as the current task and the auto-commit's summary.
fn with_context(text: &str, context: &str) -> String { format!("{text}\n\n{context}") }

// ───────────────────────────── pending fork contexts ─────────────────────────────

/// Agents whose fork context is still to be handed over (loaded lazily from
/// the settings; `None` until then).
#[derive(Default)]
pub(crate) struct ForkNotes {
    pending: Mutex<Option<HashSet<AgentId>>>,
}

fn note_key(agent: AgentId) -> String { format!("{CONTEXT_PREFIX}{agent}") }

impl Core {
    fn with_fork_notes<T>(&self, f: impl FnOnce(&mut HashSet<AgentId>) -> T) -> T {
        let mut g = self.fork_notes.pending.lock();
        let set = g.get_or_insert_with(|| self.load_fork_notes());
        f(set)
    }

    /// The pending contexts in the settings; those of agents that no longer
    /// exist are deleted.
    fn load_fork_notes(&self) -> HashSet<AgentId> {
        let rows = match self.store.list_settings(CONTEXT_PREFIX) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("load fork contexts: {e}");
                return HashSet::new();
            }
        };
        let mut out = HashSet::new();
        for (key, _) in rows {
            let Some(id) = key.strip_prefix(CONTEXT_PREFIX).and_then(|s| s.parse::<AgentId>().ok()) else { continue };
            match self.store.get_agent(id) {
                Ok(None) => {
                    let _ = self.store.delete_setting(&key);
                }
                _ => {
                    out.insert(id);
                }
            }
        }
        out
    }

    /// Owe `agent` this fork context until a message is handed to it.
    pub(crate) fn set_fork_context(&self, agent: AgentId, text: &str) {
        match self.store.set_setting(&note_key(agent), &serde_json::Value::String(text.to_string())) {
            Ok(()) => {
                self.with_fork_notes(|s| s.insert(agent));
            }
            Err(e) => tracing::warn!("keep the fork context of agent {agent:?}: {e}"),
        }
    }

    /// Drop `agent`'s pending fork context (agent removed, room cleared).
    pub(crate) fn forget_fork_context(&self, agent: AgentId) {
        if self.with_fork_notes(|s| s.remove(&agent))
            && let Err(e) = self.store.delete_setting(&note_key(agent))
        {
            tracing::debug!("forget the fork context of agent {agent:?}: {e}");
        }
    }

    /// `rt.handle.send(make(text))`, with the agent's pending fork context
    /// after `text` the first time (the request stays the first line: it is
    /// the turn's task and commit summary); the context is forgotten once it
    /// was sent.
    pub(crate) fn send_with_fork_context(&self, rt: &AgentRt, text: String, make: impl FnOnce(String) -> AgentCommand) -> bool {
        let agent = rt.handle.id();
        // Taken out of the set first: concurrent sends can't both carry it.
        let note = if self.with_fork_notes(|s| s.remove(&agent)) {
            match self.store.get_setting(&note_key(agent)) {
                Ok(Some(serde_json::Value::String(n))) => Some(n),
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!("read the fork context of agent {agent:?}: {e}");
                    self.with_fork_notes(|s| s.insert(agent));
                    None
                }
            }
        } else {
            None
        };
        let text = match &note {
            Some(n) => with_context(&text, n),
            None => text,
        };
        let sent = rt.handle.send(make(text));
        if note.is_some() {
            if sent {
                if let Err(e) = self.store.delete_setting(&note_key(agent)) {
                    tracing::debug!("forget the fork context of agent {agent:?}: {e}");
                }
            } else {
                self.with_fork_notes(|s| s.insert(agent));
            }
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_names_follow_the_mock_rule() {
        let taken = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(copy_name("Atlas", &taken(&[])), "Atlas", "free in another project");
        assert_eq!(copy_name("Atlas", &taken(&["atlas"])), "Atlas-copy");
        assert_eq!(copy_name("Atlas", &taken(&["Atlas", "atlas-copy", "Atlas-copy-2"])), "Atlas-copy-3");
        assert_eq!(copy_name("general-fork", &taken(&["general-fork"])), "general-fork-2");
    }

    #[test]
    fn notices_name_the_copies() {
        assert_eq!(notice("#general", 1, &[], None, true), "Forked from #general: 1 message copied.");
        assert_eq!(
            notice("#general", 3, &[("alpha", "alpha-copy")], None, true),
            "Forked from #general: 3 messages copied. @alpha-copy is a copy of @alpha. A copy's branch starts where its original's branch stood at that point."
        );
        let other = notice("#a in P", 0, &[("x", "x")], Some("P"), false);
        assert_eq!(other, "Forked from #a in P: 0 messages copied. @x is a copy of @x of P. A copy's branch starts from this project's main.");
    }

    fn msg(author: Author, parts: Vec<Part>) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author,
            created_ms: 7,
            parts,
            status: MessageStatus::Streaming,
            place: Default::default(),
        }
    }

    #[test]
    fn copies_drop_reasoning_and_open_questions() {
        let (old, new) = (AgentId::new(), AgentId::new());
        let map = HashMap::from([(old, new)]);
        let dest = Room::channel(ChannelId::new());
        let cat = CategoryId::new();
        let commit = Part::Commit { changeset: ChangesetId([1; 32]), summary: "x".into(), files_changed: 1 };
        let m = msg(Author::Agent(old), vec![Part::Reasoning { text: "hm".into() }, Part::Text { text: "hi".into() }, commit.clone()]);
        let c = copy_message(&m, dest, cat, &map, true).unwrap();
        assert_eq!((c.author, c.room, c.category, c.created_ms), (Author::Agent(new), dest, cat, 7));
        assert_eq!(c.status, MessageStatus::Complete);
        assert_eq!(c.parts, vec![Part::Text { text: "hi".into() }, commit]);
        assert_ne!(c.id, m.id);
        // Across projects, commit cards name changes the destination doesn't have.
        assert_eq!(copy_message(&m, dest, cat, &map, false).unwrap().parts.len(), 1);
        // Nothing left: skipped.
        assert!(copy_message(&msg(Author::Human, vec![Part::Reasoning { text: "x".into() }]), dest, cat, &map, true).is_none());
        // An agent that wasn't copied keeps its id.
        let other = AgentId::new();
        let c = copy_message(&msg(Author::Agent(other), vec![Part::Text { text: "a".into() }]), dest, cat, &map, true).unwrap();
        assert_eq!(c.author, Author::Agent(other));
    }

    #[test]
    fn contexts_fit_the_budget() {
        let me = AgentId::new();
        let names = HashMap::from([(me, "alpha-copy".to_string())]);
        let big = "x".repeat(CONTEXT_MESSAGE_CHARS + 10);
        let msgs: Vec<Message> = (0..20).map(|i| msg(if i % 2 == 0 { Author::Human } else { Author::Agent(me) }, vec![Part::Text { text: big.clone() }])).collect();
        let line = render_line(&msgs[1], false, me, &names);
        assert!(line.starts_with("[you] ") && line.ends_with(" […]"), "{}", &line[..20]);
        let orig = agent("alpha");
        let mut copy = agent("alpha-copy");
        copy.id = me;
        let text = fork_context("#general", &orig, &copy, true, &msgs, &names);
        assert!(text.starts_with("<malachite-context>\nThis conversation was forked from #general. You are @alpha-copy, a copy of @alpha"));
        assert!(text.len() < CONTEXT_BUDGET + 2 * 1024, "{}", text.len());
        assert!(text.contains("read the 14 earlier ones with the read_channel tool"), "{text}");
        assert!(text.ends_with("</malachite-context>"));
    }

    #[test]
    fn a_context_follows_the_order_people_saw() {
        let (orig, copy) = (agent("alpha"), agent("alpha-copy"));
        let text = |t: &str| Part::Text { text: t.into() };
        let mut turn = msg(Author::Agent(copy.id), vec![text("I look."), Part::ToolCall { call_id: "a".into(), name: "grep".into(), input: serde_json::json!({}) }, text("It was the parser.")]);
        turn.place = Place { seq: 1, cuts: vec![Cut { at: Pos { seq: 2, n: 1 }, ms: 9, part: 1, offset: 0, open: vec![] }] };
        let mut said = msg(Author::Human, vec![text("and the tests?")]);
        said.place.seq = 2;
        let note = fork_context("#general", &orig, &copy, true, &[turn, said], &HashMap::new());
        assert!(note.contains("The conversation:\n[you] I look.\n[person] and the tests?\n[you] (continued) It was the parser. [used grep]\n</malachite-context>"), "{note}");
    }

    #[test]
    fn the_request_stays_the_first_line() {
        let (orig, copy) = (agent("alpha"), agent("alpha-copy"));
        let msgs = vec![msg(Author::Human, vec![Part::Text { text: "earlier".into() }])];
        let note = fork_context("#general", &orig, &copy, true, &msgs, &HashMap::new());
        let text = with_context("fix the failing test\nin parse.rs", &note);
        // The actor's task label and auto-commit summary: the first line.
        assert_eq!(text.lines().next(), Some("fix the failing test"));
        assert!(text.ends_with("</malachite-context>") && text.contains("\n\n<malachite-context>\n"), "{text}");
    }

    fn agent(name: &str) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            spec: AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "echo".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state: AgentState::Idle,
            branch: format!("agent/{name}-abcd"),
            workdir: "/tmp/w".into(),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 0,
            meta: Default::default(),
        }
    }
}
