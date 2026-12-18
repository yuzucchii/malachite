//! Copies of rooms, forums, agents and projects ("Clone …" / "Fork …" menu
//! items), composed on the client from existing requests so the mock and the
//! daemon behave the same:
//!
//! * **structure only** = `CreateChannel` / `CreateThread` / `SpawnAgent`
//!   (same specs; `<name>-copy` names where they share a project);
//! * **with history** = `ForkRoom` per room (`into` the new room when the
//!   structure is created here), which copies the agents of the room too.
//!
//! Names follow the archive rule: `<name>-copy`, then `<name>-copy-2`, …
//! (compared by mention handle); a `Conflict` from mlcd retries with the next
//! one. The built-in `@chordinator` is never copied. Requests are not
//! transactional: a failure halfway leaves what was created (the error says
//! so) and nothing is rolled back.

use crate::menu::Surface;
use crate::source::DataSource;
use crate::state::{ManageAction, StoreState};
use crate::store::{AppStore, is_builtin, surface_noun, unexpected};
use gpui::{AsyncApp, Context, Task, WeakEntity};
use mlc_protocol::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Attempts at a free name before giving up on `Conflict`.
const NAME_ATTEMPTS: usize = 8;

/// `<name>-copy`, then `<name>-copy-2`, … unique among `taken` (compared by
/// mention handle, so `Atlas-copy` and `atlas-copy` collide).
pub(crate) fn copy_name<'a>(name: &str, taken: impl Iterator<Item = &'a str>) -> String {
    let used: std::collections::HashSet<String> = taken.map(mention::handle).collect();
    let base = format!("{name}-copy");
    if !used.contains(&mention::handle(&base)) {
        return base;
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !used.contains(&mention::handle(n))).expect("an unused name")
}

fn is_conflict(e: &str) -> bool { e.starts_with("Conflict:") }

/// mlcd's refusal to copy the built-in agent (`ForkRoom` with it as `only_agent`).
fn builtin_error(a: &AgentInfo) -> String {
    RpcError::bad_request(format!("@{} is built in: it isn't copied", mention::handle(&a.spec.name))).to_string()
}

/// Send `req`; `map` takes the expected answer (any other is an error).
async fn call<T>(src: &Arc<dyn DataSource>, req: Request, map: impl FnOnce(Response) -> Result<T, String>) -> Result<T, String> {
    src.call(req).await.and_then(map)
}

/// Apply `f` to the store's state; notify if it changed.
fn absorb(this: &WeakEntity<AppStore>, cx: &mut AsyncApp, f: impl FnOnce(&mut StoreState)) {
    let _ = this.update(cx, |s, cx| {
        let before = s.state.revision;
        f(&mut s.state);
        if s.state.revision != before {
            cx.notify();
        }
    });
}

/// `CreateChannel` under a `<name>-copy` name, retrying on `Conflict`.
async fn create_copy_channel(
    src: &Arc<dyn DataSource>,
    category: CategoryId,
    original: &str,
    mut taken: Vec<String>,
    kind: ChannelKind,
    topic: Option<String>,
) -> Result<Channel, String> {
    let mut last = String::new();
    for _ in 0..NAME_ATTEMPTS {
        let name = copy_name(original, taken.iter().map(String::as_str));
        match call(src, Request::CreateChannel { category, name: name.clone(), kind, topic: topic.clone() }, |r| match r {
            Response::Channel(c) => Ok(c),
            other => Err(unexpected(other)),
        })
        .await
        {
            Err(e) if is_conflict(&e) => {
                taken.push(name);
                last = e;
            }
            other => return other,
        }
    }
    Err(last)
}

/// Agents of `room` to copy (not the built-in one), oldest first.
fn agents_of(state: &StoreState, room: Room) -> Vec<AgentInfo> {
    let mut v: Vec<AgentInfo> = state.agents.values().filter(|a| a.room == room && !is_builtin(a)).cloned().collect();
    v.sort_by_key(|a| (a.created_ms, a.id));
    v
}

/// Copies of `agents` named `<name>-copy…`, unique in `category`.
fn copy_specs(state: &StoreState, category: CategoryId, agents: &[AgentInfo]) -> Vec<AgentSpec> {
    let mut taken: Vec<String> = state.agents.values().filter(|a| a.category == category).map(|a| a.spec.name.clone()).collect();
    agents
        .iter()
        .map(|a| {
            let mut spec = a.spec.clone();
            spec.name = copy_name(&spec.name, taken.iter().map(String::as_str));
            taken.push(spec.name.clone());
            spec
        })
        .collect()
}

/// `"<what>, but: <error>"` once something was created.
fn partial(created: &str, e: String) -> String { format!("{created}, but the copy is incomplete: {}", crate::agentic::error_text(&e)) }

/// A room of the source project and where its copy goes.
struct RoomPlan {
    from: Room,
    /// Source channel (the post's forum for a post).
    channel: Channel,
    thread: Option<ForumThread>,
    agents: Vec<AgentInfo>,
    has_messages: bool,
}

impl AppStore {
    /// Copy what `target` names next to it, and select the copy.
    /// * `history`: the conversation (`ForkRoom`) of a channel or post, of an
    ///   agent's room with only that agent, up to a message, or of every post
    ///   of a forum (into a `<name>-copy` forum with the same post titles).
    /// * otherwise the same structure, empty: a sibling `<name>-copy` channel,
    ///   `<title> (copy)` post or `<name>-copy` forum (every post, same titles)
    ///   with copies of its agents (`<name>-copy`, …; only the agent for
    ///   [`Surface::Agent`]).
    ///
    /// Projects need a folder: [`Self::clone_project`]. A partial failure
    /// leaves what was created (requests are not transactional).
    pub fn replicate(&mut self, target: &Surface, history: bool, cx: &mut Context<Self>) -> Task<Result<Room, String>> {
        let (room, through, only) = match target {
            Surface::Room(r) => (*r, None, None),
            Surface::Agent(id) => match self.state.agents.get(id) {
                // mlcd's answer to a fork of it, before anything is created.
                Some(a) if is_builtin(a) => return Task::ready(Err(builtin_error(a))),
                Some(a) => (a.room, None, Some(*id)),
                None => return Task::ready(Err(RpcError::not_found("agent").to_string())),
            },
            Surface::Message(r, id) => (*r, Some(*id), None),
            Surface::Forum(id) => return self.replicate_forum(*id, history, cx),
            Surface::Project(_) => return Task::ready(Err("can't copy this project without a folder for it".into())),
            other => return Task::ready(Err(format!("can't copy {}", surface_noun(other)))),
        };
        if history {
            let t = self.fork_room(room, through, None, true, only, cx);
            return cx.spawn(async move |_, _| t.await.map(|f| f.room));
        }
        let Some(category) = self.state.category_of_room(room) else {
            return Task::ready(Err(RpcError::not_found("room").to_string()));
        };
        let originals: Vec<AgentInfo> = agents_of(&self.state, room).into_iter().filter(|a| only.is_none_or(|o| o == a.id)).collect();
        if only.is_some() && originals.is_empty() {
            // The one agent asked for isn't copied: no empty room for nothing.
            return Task::ready(Err(RpcError::not_found("that agent in this room").to_string()));
        }
        let specs = copy_specs(&self.state, category, &originals);
        let create: Task<Result<Room, String>> = match room.thread {
            None => {
                let Some(ch) = self.state.channel(room.channel).cloned() else {
                    return Task::ready(Err(RpcError::not_found("channel").to_string()));
                };
                let name = copy_name(&ch.name, self.state.channels_of(category).iter().map(|c| c.name.as_str()));
                let t = self.create_channel(category, name, ChannelKind::Text, ch.topic, cx);
                cx.spawn(async move |_, _| t.await.map(|c| Room::channel(c.id)))
            }
            Some(t) => {
                let Some(post) = self.state.thread(room.channel, t).cloned() else {
                    return Task::ready(Err(RpcError::not_found("thread").to_string()));
                };
                let t = self.create_thread(room.channel, format!("{} (copy)", post.title), post.tags, cx);
                cx.spawn(async move |_, _| t.await.map(|t| Room::thread(t.channel, t.id)))
            }
        };
        cx.spawn(async move |this, cx| {
            let dest = create.await?;
            for spec in specs {
                let placement = AgentPlacement::Existing { room: dest };
                let t = this.update(cx, |s, cx| s.spawn_agent(category, spec, placement, None, cx)).map_err(|e| e.to_string())?;
                t.await?;
            }
            let _ = this.update(cx, |s, cx| s.select_room(Some(dest), cx));
            Ok(dest)
        })
    }

    /// Whether [`Self::replicate`] applies to `target` (not to the built-in
    /// `@chordinator`, which is never copied).
    pub fn can_replicate(&self, target: &Surface, history: bool) -> bool {
        let ok = match target {
            Surface::Agent(id) => self.state.agents.get(id).is_none_or(|a| !is_builtin(a)),
            Surface::Room(_) | Surface::Message(..) | Surface::Forum(_) => true,
            _ => false,
        };
        ok && (!history || self.state.can(ManageAction::ForkRoom))
    }

    /// Whether [`Self::clone_project`] can run (`history` needs `ForkRoom`).
    pub fn can_clone_project(&self, history: bool) -> bool { !history || self.state.can(ManageAction::ForkRoom) }

    /// A `<name>-copy` forum with every post (same titles and tags, oldest
    /// first): with `history` each post's conversation and agents are forked
    /// into its copy, otherwise its agents are copied (`<name>-copy`). The new
    /// forum is selected and returned (`Room::channel`).
    fn replicate_forum(&mut self, forum: ChannelId, history: bool, cx: &mut Context<Self>) -> Task<Result<Room, String>> {
        let Some(ch) = self.state.channel(forum).cloned().filter(|c| c.kind == ChannelKind::Forum) else {
            return Task::ready(Err(RpcError::not_found("forum").to_string()));
        };
        let category = ch.category;
        let taken: Vec<String> = self.state.channels_of(category).iter().map(|c| c.name.clone()).collect();
        let mut posts: Vec<ForumThread> = self.state.threads_of(forum).to_vec();
        posts.sort_by_key(|t| (t.created_ms, t.id));
        // Structure only: agent copies are named up front, unique over the whole project.
        let mut all_agents = Vec::new();
        let mut counts = Vec::new();
        for t in &posts {
            let a = agents_of(&self.state, Room::thread(forum, t.id));
            counts.push(a.len());
            all_agents.extend(a);
        }
        let mut specs = copy_specs(&self.state, category, &all_agents).into_iter();
        let plan: Vec<(ForumThread, Vec<AgentSpec>)> = posts.into_iter().zip(counts).map(|(t, n)| (t, specs.by_ref().take(n).collect())).collect();
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            let copy = match create_copy_channel(&src, category, &ch.name, taken, ChannelKind::Forum, ch.topic.clone()).await {
                Ok(c) => c,
                Err(e) => {
                    let _ = this.update(cx, |s, cx| s.report_error(e.clone(), cx));
                    return Err(e);
                }
            };
            absorb(&this, cx, |s| s.upsert_channel(copy.clone()));
            let created = format!("Created the forum #{}", copy.name);
            let mut new_agents = false;
            for (post, specs) in plan {
                let res: Result<(), String> = async {
                    let t = call(&src, Request::CreateThread { forum: copy.id, title: post.title.clone(), tags: post.tags.clone() }, |r| match r {
                        Response::Thread(t) => Ok(t),
                        other => Err(unexpected(other)),
                    })
                    .await?;
                    absorb(&this, cx, |s| s.upsert_thread(t.clone()));
                    let dest = Room::thread(copy.id, t.id);
                    if history {
                        let from = Room::thread(forum, post.id);
                        let req = Request::ForkRoom { room: from, through: None, into: Some(dest), agents: true, only_agent: None };
                        let f = call(&src, req, |r| match r {
                            Response::Forked(f) => Ok(f),
                            other => Err(unexpected(other)),
                        })
                        .await?;
                        new_agents |= !f.agents.is_empty();
                    } else {
                        for spec in specs {
                            let req = Request::SpawnAgent { category, spec, placement: AgentPlacement::Existing { room: dest }, initial_prompt: None };
                            let a = call(&src, req, |r| match r {
                                Response::Agent(a) => Ok(a),
                                other => Err(unexpected(other)),
                            })
                            .await?;
                            absorb(&this, cx, |s| s.upsert_agent(a.clone()));
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = res {
                    let e = partial(&created, e);
                    let _ = this.update(cx, |s, cx| {
                        s.report_error(e.clone(), cx);
                        s.select_room(Some(Room::channel(copy.id)), cx);
                    });
                    return Err(e);
                }
            }
            let room = Room::channel(copy.id);
            let _ = this.update(cx, |s, cx| {
                if new_agents {
                    s.load_agents(cx).detach();
                }
                s.select_room(Some(room), cx);
            });
            Ok(room)
        })
    }

    /// Copy project `id` as a new project `<name>-copy` on `root` (the
    /// daemon never copies files; two projects on one root both export to it):
    /// its text channels and forums with their posts (by name: a channel the
    /// new project already has, like mlcd's `#general`, is reused; the
    /// built-in coordinator's channel is left to the daemon), then per room
    /// either its agents with the same specs and names (structure only) or,
    /// with `history`, its conversation and agents (`ForkRoom` into the copy;
    /// authors are relinked to the copies of that room's agents).
    ///
    /// The first copied text channel is selected (the project if there is
    /// none). Returns the new project. A failure halfway reports and returns
    /// an error naming what was created; nothing is rolled back.
    pub fn clone_project(&mut self, id: CategoryId, root: PathBuf, history: bool, cx: &mut Context<Self>) -> Task<Result<Category, String>> {
        let Some(cat) = self.state.category(id).cloned() else {
            return Task::ready(Err(RpcError::not_found("project").to_string()));
        };
        let taken: Vec<String> = self.state.categories.iter().map(|c| c.name.clone()).collect();
        let builtin_rooms: Vec<Room> = self.state.agents.values().filter(|a| a.category == id && is_builtin(a)).map(|a| a.room).collect();
        let mut plans = Vec::new();
        for ch in self.state.channels_of(id) {
            let rooms: Vec<(Room, Option<ForumThread>)> = match ch.kind {
                ChannelKind::Text => vec![(Room::channel(ch.id), None)],
                ChannelKind::Forum => {
                    let mut posts = self.state.threads_of(ch.id).to_vec();
                    posts.sort_by_key(|t| (t.created_ms, t.id));
                    if posts.is_empty() {
                        // An empty forum is still copied.
                        plans.push(RoomPlan { from: Room::channel(ch.id), channel: ch.clone(), thread: None, agents: vec![], has_messages: false });
                    }
                    posts.into_iter().map(|t| (Room::thread(ch.id, t.id), Some(t))).collect()
                }
            };
            for (room, thread) in rooms {
                let has_messages = !self.state.messages(room).is_empty() || self.state.room_preview(room).is_some() || self.state.history(room).is_none();
                plans.push(RoomPlan { from: room, channel: ch.clone(), thread, agents: agents_of(&self.state, room), has_messages });
            }
        }
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            // ── the project ──
            let mut taken = taken;
            let mut last = String::new();
            let mut made = None;
            for _ in 0..NAME_ATTEMPTS {
                let name = copy_name(&cat.name, taken.iter().map(String::as_str));
                match call(&src, Request::CreateCategory { name: name.clone(), root: root.clone() }, |r| match r {
                    Response::Category(c) => Ok(c),
                    other => Err(unexpected(other)),
                })
                .await
                {
                    Ok(c) => {
                        made = Some(c);
                        break;
                    }
                    Err(e) if is_conflict(&e) => {
                        taken.push(name);
                        last = e;
                    }
                    Err(e) => {
                        let _ = this.update(cx, |s, cx| s.report_error(e.clone(), cx));
                        return Err(e);
                    }
                }
            }
            let Some(copy) = made else {
                let _ = this.update(cx, |s, cx| s.report_error(last.clone(), cx));
                return Err(last);
            };
            absorb(&this, cx, |s| s.upsert_category(copy.clone()));
            let created = format!("Created the project {}", copy.name);
            let res = clone_rooms(&src, &this, cx, copy.id, &plans, &builtin_rooms, history).await;
            let first = match res {
                Ok(first) => first,
                Err(e) => {
                    let e = partial(&created, e);
                    let _ = this.update(cx, |s, cx| {
                        s.report_error(e.clone(), cx);
                        s.refresh_category(copy.id, cx).detach();
                        s.load_agents(cx).detach();
                    });
                    return Err(e);
                }
            };
            let _ = this.update(cx, |s, cx| {
                if history {
                    s.load_agents(cx).detach();
                }
                match first {
                    Some(room) => s.select_room(Some(room), cx),
                    None => {
                        s.state.select_category(Some(copy.id));
                        cx.notify();
                    }
                }
            });
            Ok(copy)
        })
    }
}

/// The rooms of a project copy (see [`AppStore::clone_project`]). Returns the
/// first text channel copied.
async fn clone_rooms(
    src: &Arc<dyn DataSource>,
    this: &WeakEntity<AppStore>,
    cx: &mut AsyncApp,
    category: CategoryId,
    plans: &[RoomPlan],
    builtin_rooms: &[Room],
    history: bool,
) -> Result<Option<Room>, String> {
    let list = |src: &Arc<dyn DataSource>| {
        let src = src.clone();
        async move {
            call(&src, Request::ListChannels { category }, |r| match r {
                Response::Channels(c) => Ok(c),
                other => Err(unexpected(other)),
            })
            .await
        }
    };
    let mut existing: Vec<Channel> = list(src).await?;
    absorb(this, cx, |s| s.set_channels(category, existing.clone()));
    // Source channel -> its copy.
    let mut channels: HashMap<ChannelId, ChannelId> = HashMap::new();
    let mut first = None;
    let mut targets: Vec<(&RoomPlan, Room)> = Vec::new();
    for plan in plans {
        let ch = &plan.channel;
        let builtin_home = builtin_rooms.iter().any(|r| r.channel == ch.id);
        let same_name = |list: &[Channel]| list.iter().find(|c| c.kind == ch.kind && mention::handle(&c.name) == mention::handle(&ch.name)).map(|c| c.id);
        let copy = match channels.get(&ch.id) {
            Some(c) => Some(*c),
            None => {
                let c = match same_name(&existing) {
                    Some(c) => Some(c),
                    // The daemon makes the coordinator's channel itself.
                    None if builtin_home => None,
                    None => {
                        let req = Request::CreateChannel { category, name: ch.name.clone(), kind: ch.kind, topic: ch.topic.clone() };
                        match call(src, req, |r| match r {
                            Response::Channel(c) => Ok(c),
                            other => Err(unexpected(other)),
                        })
                        .await
                        {
                            Ok(c) => {
                                absorb(this, cx, |s| s.upsert_channel(c.clone()));
                                existing.push(c.clone());
                                Some(c.id)
                            }
                            Err(e) if is_conflict(&e) => {
                                // Made meanwhile (mlcd's own channels): use it.
                                existing = list(src).await?;
                                absorb(this, cx, |s| s.set_channels(category, existing.clone()));
                                Some(same_name(&existing).ok_or(e)?)
                            }
                            Err(e) => return Err(e),
                        }
                    }
                };
                if let Some(c) = c {
                    channels.insert(ch.id, c);
                }
                c
            }
        };
        let Some(copy) = copy else { continue };
        let dest = match &plan.thread {
            None if ch.kind == ChannelKind::Forum => continue,
            None => Room::channel(copy),
            Some(post) => {
                let req = Request::CreateThread { forum: copy, title: post.title.clone(), tags: post.tags.clone() };
                let t = call(src, req, |r| match r {
                    Response::Thread(t) => Ok(t),
                    other => Err(unexpected(other)),
                })
                .await?;
                absorb(this, cx, |s| s.upsert_thread(t.clone()));
                Room::thread(copy, t.id)
            }
        };
        if first.is_none() && dest.thread.is_none() && !builtin_home {
            first = Some(dest);
        }
        targets.push((plan, dest));
    }
    // ── agents / conversations ──
    for (plan, dest) in targets {
        if history {
            if plan.agents.is_empty() && !plan.has_messages {
                continue;
            }
            let req = Request::ForkRoom { room: plan.from, through: None, into: Some(dest), agents: true, only_agent: None };
            match call(src, req, |r| match r {
                Response::Forked(f) => Ok(f),
                other => Err(unexpected(other)),
            })
            .await
            {
                Ok(_) => {}
                // A reused room (mlcd's `#general`) that already has messages: keep it as it is.
                Err(e) if is_conflict(&e) && plan.agents.is_empty() => {}
                Err(e) => return Err(e),
            }
        } else {
            for a in &plan.agents {
                let req = Request::SpawnAgent { category, spec: a.spec.clone(), placement: AgentPlacement::Existing { room: dest }, initial_prompt: None };
                let a = call(src, req, |r| match r {
                    Response::Agent(a) => Ok(a),
                    other => Err(unexpected(other)),
                })
                .await?;
                absorb(this, cx, |s| s.upsert_agent(a.clone()));
            }
        }
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::copy_name;

    #[test]
    fn copy_names_skip_taken_handles() {
        assert_eq!(copy_name("general", ["general"].into_iter()), "general-copy");
        assert_eq!(copy_name("Atlas", ["Atlas", "atlas-copy"].into_iter()), "Atlas-copy-2");
        assert_eq!(copy_name("Atlas", ["Atlas-copy", "Atlas-copy-2"].into_iter()), "Atlas-copy-3");
    }
}
