//! Agent lifecycle: spawn (room + branch + workdir + backend), stop, restore
//! on start, and message routing to live agents.

use crate::core::{AgentRt, Core, RpcResult, blocking, slug, vcs_err};
use crate::env::DaemonEnv;
use crate::ops;
use mlc_agent::{AgentCommand, AgentCtx, spawn_agent_with};
use mlc_llm::Backend;
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, WorkspaceHandle};
use std::sync::Arc;
use std::time::Duration;

const STOP_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn text_message(category: CategoryId, room: Room, author: Author, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category,
        room,
        author,
        created_ms: now_ms(),
        parts: vec![Part::Text { text: text.to_string() }],
        status: MessageStatus::Complete,
    }
}

impl Core {
    /// The agent's working copy (live actor's handle, or attach/open by path).
    /// A finished agent's released working copy is never re-materialized.
    pub async fn workspace_for(self: &Arc<Self>, ctx: &AgentCtx) -> RpcResult<WorkspaceHandle> {
        if let Some(rt) = self.agent_rt(ctx.agent)
            && !rt.ws.is_closed()
        {
            return Ok(rt.ws.clone());
        }
        if self.is_finished(ctx.agent) {
            return Err(RpcError::new(ErrorCode::Conflict, format!("agent {} finished its task; its working copy was released", ctx.name)));
        }
        let cat = self.cat_rt(ctx.category)?;
        cat.repo.workspace(&ctx.branch, &ctx.workdir).await.map_err(vcs_err)
    }

    /// Post as the human; live agents of the room receive it.
    pub fn send_human_message(&self, room: Room, text: &str) -> RpcResult<Message> {
        if text.trim().is_empty() {
            return Err(RpcError::bad_request("message text is empty"));
        }
        let category = self.room_category(room)?;
        let msg = text_message(category, room, Author::Human, text);
        self.publish(Event::MessageCreated(msg.clone()));
        let mut delivered = false;
        for rt in self.live_agents_in_room(room) {
            delivered |= rt.handle.send(AgentCommand::UserMessage { text: text.to_string(), author: Author::Human, message: Some(msg.id) });
        }
        if !delivered {
            self.notify_finished_agents(category, room);
        }
        Ok(msg)
    }

    /// A message reached the room of an agent that finished its task: say so
    /// (the same notice `mlc-agent` posts for messages queued at finish time).
    fn notify_finished_agents(&self, category: CategoryId, room: Room) {
        let agents = match self.list_agents(Some(category)) {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!("list agents: {e}");
                return;
            }
        };
        for a in agents.iter().filter(|a| a.room == room && (self.is_finished(a.id) || matches!(a.state, AgentState::Finished { .. }))) {
            let text = format!("{} has finished its task and no longer takes messages. Spawn a new agent for follow-up work.", a.spec.name);
            self.publish(Event::MessageCreated(text_message(category, room, Author::System, &text)));
        }
    }

    /// Post as an agent (the `post_message` tool). Other live agents of that
    /// room receive it, rate limited per sender/receiver pair.
    pub fn post_agent_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Message {
        let msg = text_message(ctx.category, room, Author::Agent(ctx.agent), text);
        self.publish(Event::MessageCreated(msg.clone()));
        for rt in self.live_agents_in_room(room) {
            let to = rt.handle.id();
            if to == ctx.agent {
                continue;
            }
            if self.may_forward(ctx.agent, to) {
                rt.handle.send(AgentCommand::UserMessage {
                    text: text.to_string(),
                    author: Author::Agent(ctx.agent),
                    message: Some(msg.id),
                });
            } else {
                tracing::warn!("not forwarding message from agent {:?} to {:?}: rate limit (possible ping-pong)", ctx.agent, to);
            }
        }
        msg
    }

    /// Default model when the spec leaves it empty.
    async fn default_model(&self, provider: &ProviderId, backend: &Backend) -> String {
        match provider {
            ProviderId::OpenAi => mlc_providers::models::default_openai_model().to_string(),
            ProviderId::Xai => mlc_providers::models::default_xai_model().to_string(),
            ProviderId::ClaudeCode => "sonnet".to_string(),
            ProviderId::Custom(_) => {
                let models = match backend {
                    Backend::Chat(b) => tokio::time::timeout(Duration::from_secs(3), b.models()).await,
                    Backend::Agent(b) => tokio::time::timeout(Duration::from_secs(3), b.models()).await,
                };
                match models {
                    Ok(Ok(m)) if !m.is_empty() => m[0].id.clone(),
                    _ => "default".to_string(),
                }
            }
        }
    }

    pub async fn spawn_agent(
        self: &Arc<Self>,
        category: CategoryId,
        mut spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
    ) -> RpcResult<AgentInfo> {
        spec.name = spec.name.trim().to_string();
        if spec.name.is_empty() {
            return Err(RpcError::bad_request("agent name is empty"));
        }
        self.category(category)?;
        let cat_rt = self.cat_rt(category)?;
        let backend = self.backend(&spec.provider).ok_or_else(|| {
            let mut known: Vec<String> = self.backends.read().keys().map(|p| p.to_string()).collect();
            known.sort();
            RpcError::bad_request(format!("provider `{}` is not available (available: {})", spec.provider, known.join(", ")))
        })?;
        if spec.model.trim().is_empty() {
            spec.model = self.default_model(&spec.provider, &backend).await;
        }

        let _guard = self.lifecycle.lock().await;
        // 1. Validate the placement before creating anything.
        enum NewRoom {
            Channel(String),
            Thread { forum: ChannelId, title: String },
            Existing(Room),
        }
        let new_room = match placement {
            AgentPlacement::NewChannel => NewRoom::Channel(ops::free_channel_name(self, category, &slug(&spec.name, 32))?),
            AgentPlacement::NewForumThread { forum, title } => {
                let ch = self.channel(forum)?;
                if ch.category != category {
                    return Err(RpcError::bad_request("that forum belongs to another category"));
                }
                if ch.kind != ChannelKind::Forum {
                    return Err(RpcError::bad_request(format!("#{} is not a forum channel", ch.name)));
                }
                let title = if title.trim().is_empty() { spec.name.clone() } else { title };
                NewRoom::Thread { forum, title }
            }
            AgentPlacement::Existing { room } => {
                if self.room_category(room)? != category {
                    return Err(RpcError::bad_request("that room belongs to another category"));
                }
                NewRoom::Existing(room)
            }
        };

        // 2. Branch + working copy, then the room, then the record; anything
        //    created is rolled back if a later step fails.
        let id = AgentId::new();
        let id_s = id.to_string().to_lowercase();
        let branch = format!("agent/{}-{}", slug(&spec.name, 24), &id_s[id_s.len() - 4..]);
        let workdir = self.cfg.workdir(category, id);
        let mut undo = SpawnUndo { core: self.clone(), repo: cat_rt.repo.clone(), branch: None, workdir: workdir.clone(), room: None, ws: None };
        {
            let repo = cat_rt.repo.clone();
            let (b, w) = (branch.clone(), workdir.clone());
            blocking(move || {
                repo.create_branch(&b, MAIN_BRANCH, Some(id)).map_err(vcs_err)?;
                Ok(())
            })
            .await?;
            undo.branch = Some(branch.clone());
            blocking(move || std::fs::create_dir_all(&w).map_err(|e| RpcError::internal(format!("create {}: {e}", w.display()))))
                .await?;
        }
        // Canonical path: the sandbox profile and path checks need the real path.
        let workdir = std::fs::canonicalize(&workdir).unwrap_or(workdir);
        let ws = cat_rt.repo.workspace(&branch, &workdir).await.map_err(vcs_err)?;
        undo.ws = Some(ws.clone());
        let room = match new_room {
            NewRoom::Channel(name) => {
                let ch = ops::create_channel(self, category, &name, ChannelKind::Text, None)?;
                undo.room = Some(CreatedRoom::Channel(ch.id));
                Room::channel(ch.id)
            }
            NewRoom::Thread { forum, title } => {
                let th = ops::create_thread(self, forum, &title, Vec::new())?;
                undo.room = Some(CreatedRoom::Thread(th.id));
                Room::thread(forum, th.id)
            }
            NewRoom::Existing(room) => room,
        };

        let info = AgentInfo {
            id,
            category,
            room,
            spec,
            state: AgentState::Idle,
            branch,
            workdir,
            input_tokens: 0,
            output_tokens: 0,
            created_ms: now_ms(),
        };
        self.store.insert_agent(&info)?;
        undo.disarm();
        let info = self.start_actor(info, backend, ws);
        drop(_guard);

        if let Some(p) = initial_prompt.filter(|p| !p.trim().is_empty()) {
            self.send_human_message(room, &p)?;
        }
        Ok(info)
    }

    fn start_actor(self: &Arc<Self>, info: AgentInfo, backend: Backend, ws: WorkspaceHandle) -> AgentInfo {
        let env = DaemonEnv::new(self.clone());
        let handle = spawn_agent_with(info, backend, env, self.cfg.agent_options.clone());
        let info = handle.info();
        self.agents.write().insert(info.id, Arc::new(AgentRt { handle, ws }));
        info
    }

    /// Stop one agent (live or not). Its record stays, state `Stopped`.
    pub async fn stop_agent(self: &Arc<Self>, id: AgentId) -> RpcResult<()> {
        let rt = self.agents.write().remove(&id);
        match rt {
            Some(rt) => stop_rt(&rt).await,
            None => {
                self.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))?;
            }
        }
        // Whatever the agent's process tree left behind is sub-zero's to end.
        crate::subzero::release_owner(self, id).await;
        self.policy.forget_agent(id);
        self.drop_agent_index(id);
        if !self.is_shutting_down()
            && let Some(info) = self.store.get_agent(id)?
            && !matches!(info.state, AgentState::Stopped | AgentState::Finished { .. })
        {
            let info = self.store.update_agent(id, |a| a.state = AgentState::Stopped)?;
            self.publish(Event::AgentUpserted(info));
        }
        Ok(())
    }

    /// Stop every live agent matching `pred`; returns their ids.
    pub async fn stop_agents_where(self: &Arc<Self>, pred: impl Fn(&AgentInfo) -> bool) -> Vec<AgentId> {
        let rts: Vec<Arc<AgentRt>> = {
            let mut agents = self.agents.write();
            let ids: Vec<AgentId> = agents.iter().filter(|(_, rt)| pred(&rt.handle.info())).map(|(id, _)| *id).collect();
            ids.iter().filter_map(|id| agents.remove(id)).collect()
        };
        let ids: Vec<AgentId> = rts.iter().map(|rt| rt.handle.id()).collect();
        futures::future::join_all(rts.iter().map(|rt| stop_rt(rt))).await;
        futures::future::join_all(ids.iter().map(|id| crate::subzero::release_owner(self, *id))).await;
        for id in &ids {
            self.policy.forget_agent(*id);
            self.drop_agent_index(*id);
        }
        ids
    }

    /// Respawn agents that were not stopped when the daemon last exited.
    pub async fn restore_agents(self: &Arc<Self>) {
        let agents = match self.store.list_agents(None) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("list agents: {e}");
                return;
            }
        };
        for info in agents {
            if let AgentState::Finished { summary } = &info.state {
                // Finished tasks are never resumed. Finish a release the last
                // run could not complete (crash, shutdown mid-release).
                self.mark_finished(info.id, summary.clone());
                if info.workdir.exists() || self.cfg.target_dir(info.category, info.id).exists() {
                    self.spawn_release(AgentCtx::from_info(&info));
                }
                continue;
            }
            if info.state == AgentState::Stopped {
                continue;
            }
            let result = if self.cfg.restore_agents { self.restore_one(info.clone()).await } else { Err("agent restore is disabled".to_string()) };
            if let Err(e) = result {
                tracing::warn!("agent {:?} ({}) not restored: {e}", info.id, info.spec.name);
                let state = if self.cfg.restore_agents { AgentState::Failed { error: e } } else { AgentState::Stopped };
                if let Err(e) = self.store.update_agent(info.id, |a| a.state = state) {
                    tracing::warn!("update agent {:?}: {e}", info.id);
                }
            }
        }
    }

    async fn restore_one(self: &Arc<Self>, info: AgentInfo) -> Result<(), String> {
        let backend = self.backend(&info.spec.provider).ok_or_else(|| format!("provider {} is not available", info.spec.provider))?;
        let cat = self.cat_rt(info.category).map_err(|e| e.message)?;
        let ws = cat.repo.workspace(&info.branch, &info.workdir).await.map_err(|e| vcs_err(e).message)?;
        let info = self.start_actor(info, backend, ws);
        tracing::info!("restored agent {} ({:?})", info.spec.name, info.id);
        Ok(())
    }
}

/// How long a finished agent's current turn may take to wrap up (its final
/// words, auto-commit) before the actor is stopped.
const FINISH_GRACE: Duration = Duration::from_secs(20);

impl Core {
    /// `finish_task` (`AgentEnv::release_task`): persist `AgentState::Finished`
    /// at once, then release everything the task holds in the background — its
    /// actor and backend process (`claude -p`), the processes sub-zero tracks for
    /// it, the working copy (uncommitted leftovers are committed to the branch
    /// first), the per-task cargo target dir and its sandbox `$TMPDIR`. The
    /// branch and the history stay.
    ///
    /// Detached on purpose: the caller is the agent's own actor (or its MCP
    /// tool call), which has to end its turn before the actor can stop.
    pub fn release_task(self: &Arc<Self>, ctx: &AgentCtx) -> RpcResult<()> {
        let mut info = self.agent_info(ctx.agent)?;
        let announce = !matches!(info.state, AgentState::Finished { .. });
        if announce {
            info.state = AgentState::Finished { summary: String::new() };
        }
        if let AgentState::Finished { summary } = &info.state {
            self.mark_finished(info.id, summary.clone());
        }
        // Persisted directly (also while shutting down): never resumed again.
        self.store.upsert_agent(&info)?;
        if announce {
            self.publish(Event::AgentUpserted(info));
        }
        self.spawn_release(ctx.clone());
        Ok(())
    }

    /// Run [`Self::release_resources`] once per agent in the background.
    pub(crate) fn spawn_release(self: &Arc<Self>, ctx: AgentCtx) {
        if !self.releasing.lock().insert(ctx.agent) {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            core.release_resources(&ctx).await;
            core.releasing.lock().remove(&ctx.agent);
        });
    }

    /// Release a finished agent's resources (idempotent).
    pub(crate) async fn release_resources(self: &Arc<Self>, ctx: &AgentCtx) {
        let id = ctx.agent;
        let rt = self.agent_rt(id);
        // 1. Let the running turn end, then stop the actor: its backend process ends with it.
        if let Some(rt) = &rt {
            let deadline = tokio::time::Instant::now() + FINISH_GRACE;
            while rt.handle.is_alive() && rt.handle.current_message().is_some() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if tokio::time::timeout(STOP_TIMEOUT, rt.handle.stop()).await.is_err() {
                tracing::warn!("finished agent {id:?} did not stop within {STOP_TIMEOUT:?}");
            }
        }
        // 2. Whatever its process tree left behind is sub-zero's to end.
        crate::subzero::release_owner(self, id).await;
        // 3. Uncommitted leftovers go to the branch, then the working copy closes.
        let ws = match &rt {
            Some(rt) if !rt.ws.is_closed() => Some(rt.ws.clone()),
            // Never re-materialize a working copy that is already gone.
            _ if ctx.workdir.exists() => match self.cat_rt(ctx.category) {
                Ok(cat) => cat.repo.workspace(&ctx.branch, &ctx.workdir).await.map_err(|e| tracing::warn!("open the workspace of finished agent {id:?}: {e}")).ok(),
                Err(_) => None,
            },
            _ => None,
        };
        // A working copy that exists but could not be opened cannot be
        // snapshotted: keep its files rather than lose work.
        let mut keep_workdir = ws.is_none() && ctx.workdir.exists();
        if keep_workdir {
            tracing::warn!("finished agent {id:?}: could not open its working copy; keeping {}", ctx.workdir.display());
        }
        if let Some(ws) = ws {
            match ws.commit(Author::Agent(id), "finish_task: work left uncommitted at the end of the task").await {
                Ok(Some(changeset)) => self.publish(Event::Committed { category: ctx.category, changeset }),
                Ok(None) => {}
                Err(e) => {
                    // Keep the files rather than lose work.
                    tracing::warn!("finished agent {id:?}: snapshot of the working copy failed ({e}); keeping {}", ctx.workdir.display());
                    keep_workdir = true;
                }
            }
            if let Err(e) = ws.close().await {
                tracing::debug!("close workspace of finished agent {id:?}: {e}");
            }
        }
        if let Some(rt) = &rt {
            let mut agents = self.agents.write();
            if agents.get(&id).is_some_and(|cur| Arc::ptr_eq(cur, rt)) {
                agents.remove(&id);
            }
        }
        self.policy.forget_agent(id);
        self.drop_agent_index(id);
        // 4. Disk: working copy, per-task target dir, sandbox $TMPDIR.
        let mut dirs = vec![self.cfg.target_dir(ctx.category, id), crate::env::sandbox_tmp(&self.cfg, ctx)];
        if !keep_workdir {
            let workdir = self.cfg.workdir(ctx.category, id);
            if mlc_agent::fs::real_path(&ctx.workdir) != mlc_agent::fs::real_path(&workdir) {
                tracing::warn!("finished agent {id:?}: workdir {} is not the daemon's; left in place", ctx.workdir.display());
            }
            dirs.push(workdir);
        }
        let _ = blocking(move || {
            for d in dirs {
                match std::fs::remove_dir_all(&d) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!("release {}: {e}", d.display()),
                }
            }
            Ok(())
        })
        .await;
        tracing::info!("agent {} ({id:?}) finished; its resources are released", ctx.name);
    }
}

enum CreatedRoom {
    Channel(ChannelId),
    Thread(ThreadId),
}

/// Rollback of a half-done `spawn_agent` (runs on drop unless disarmed, so
/// it also covers early `?` returns).
struct SpawnUndo {
    core: Arc<Core>,
    repo: mlc_vcs::Repo,
    branch: Option<String>,
    workdir: std::path::PathBuf,
    room: Option<CreatedRoom>,
    ws: Option<WorkspaceHandle>,
}

impl SpawnUndo {
    fn disarm(&mut self) {
        self.branch = None;
        self.room = None;
        self.ws = None;
    }
}

impl Drop for SpawnUndo {
    fn drop(&mut self) {
        let Some(branch) = self.branch.take() else { return };
        tracing::warn!("spawn_agent failed; rolling back branch {branch}");
        match self.room.take() {
            Some(CreatedRoom::Channel(id)) => match self.core.channel(id) {
                Ok(ch) => {
                    if let Err(e) = self.core.store.delete_channel(id) {
                        tracing::warn!("rollback: delete channel {id:?}: {e}");
                    }
                    self.core.publish(Event::ChannelDeleted { id, category: ch.category });
                }
                Err(e) => tracing::warn!("rollback: channel {id:?}: {e}"),
            },
            Some(CreatedRoom::Thread(id)) => {
                if let Err(e) = self.core.store.delete_thread(id) {
                    tracing::warn!("rollback: delete thread {id:?}: {e}");
                }
            }
            None => {}
        }
        let ws = self.ws.take();
        let repo = self.repo.clone();
        let workdir = self.workdir.clone();
        let cleanup = async move {
            if let Some(ws) = ws {
                let _ = ws.close().await;
            }
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = repo.delete_branch(&branch) {
                    tracing::warn!("rollback: delete branch {branch}: {e}");
                }
                let _ = std::fs::remove_dir_all(&workdir);
            })
            .await;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(cleanup);
            }
            Err(_) => tracing::warn!("rollback: no runtime; leaving the branch and workdir behind"),
        }
    }
}

async fn stop_rt(rt: &AgentRt) {
    if tokio::time::timeout(STOP_TIMEOUT, rt.handle.stop()).await.is_err() {
        tracing::warn!("agent {:?} did not stop within {STOP_TIMEOUT:?}", rt.handle.id());
    }
    if let Err(e) = rt.ws.close().await {
        tracing::debug!("close workspace of {:?}: {e}", rt.handle.id());
    }
}
