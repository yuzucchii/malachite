//! Agent lifecycle: spawn (room + branch + workdir + backend), stop, restore
//! on start, and message routing to online agents. Online/offline switching,
//! the online cap and `/agent status` are in [`crate::lifecycle`].

use crate::core::{AgentRt, Core, RpcResult, blocking, slug, vcs_err};
use crate::env::DaemonEnv;
use crate::ops;
use mlc_agent::{AgentCommand, AgentCtx, spawn_agent_with};
use mlc_llm::Backend;
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, WorkspaceHandle};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// [`Core::pause_actor`] waits this many times `cfg.stop_timeout`: it must
/// not restart an agent beside its old actor, or delete a record under it.
const PAUSE_WAIT_FACTOR: u32 = 4;

/// A stored model that is no model: empty, or the literal "default" that older builds stored when a model list
/// could not be read.
fn is_unresolved_model(model: &str) -> bool {
    let m = model.trim();
    m.is_empty() || m.eq_ignore_ascii_case("default")
}

/// Output price (USD per million tokens) above which a model is not picked as a default while anything cheaper
/// qualifies: a coordinator created without a choice should not be the most expensive model on the shelf.
const DEFAULT_MODEL_PRICE_CEILING: f64 = 20.0;

/// The provider's best known model in `catalog` (OpenRouter's rows): the highest intelligence among the models that
/// produce text, call tools and are not variants or on their way out, under the price ceiling when any is.
/// For OpenRouter itself the id is the catalog's; for a provider with its own API it is the name the provider uses
/// for its own models (the part after the vendor prefix). `None` when the catalog knows no model of the provider
/// (a custom endpoint, an aggregator): a guess would be an id the API refuses.
fn catalog_default_model(provider: &ProviderId, catalog: &mlc_providers::catalog::Catalog) -> Option<String> {
    let vendors: Option<Vec<String>> = match provider {
        ProviderId::OpenRouter => None,
        ProviderId::Hosted(slug) => {
            let entry = mlc_protocol::providers::find(slug)?;
            let mut v = vec![entry.slug.to_lowercase()];
            v.extend(entry.vendor_ids.iter().map(|x| x.to_lowercase()));
            Some(v)
        }
        _ => return None,
    };
    let rows = catalog.models.iter().filter(|m| {
        m.tools
            && m.expires.is_none()
            && !m.id.contains(':')
            && m.output.iter().any(|o| o == "text")
            && vendors.as_ref().is_none_or(|v| v.contains(&m.vendor.to_lowercase()))
    });
    let score = |m: &&mlc_providers::catalog::CatalogModel| -> f32 {
        let price = m.price.as_ref().and_then(|p| p.input);
        mlc_providers::intelligence::of(&m.id, price, m.open).unwrap_or(0.0)
    };
    let cheap_enough = |m: &&mlc_providers::catalog::CatalogModel| m.price.as_ref().and_then(|p| p.output).is_none_or(|o| o <= DEFAULT_MODEL_PRICE_CEILING);
    let all: Vec<_> = rows.collect();
    let pool: Vec<_> = if all.iter().any(cheap_enough) { all.iter().copied().filter(cheap_enough).collect() } else { all };
    // Highest score; the newest, then the smallest id, make the choice stable between refreshes.
    let best = pool.into_iter().max_by(|a, b| {
        score(a).total_cmp(&score(b)).then(a.created.cmp(&b.created)).then_with(|| b.id.cmp(&a.id))
    })?;
    Some(match (provider, best.id.split_once('/')) {
        (ProviderId::Hosted(_), Some((_, name))) => name.to_string(),
        _ => best.id.clone(),
    })
}

/// What [`Core::pause_actor`] left behind.
pub(crate) struct Paused {
    /// The actor's final snapshot when one was running (`None`: nothing to restart).
    pub last: Option<AgentInfo>,
    /// The actor has exited (or there was none). False when it still ran
    /// after the wait: it must not be started again beside itself, and its
    /// late state changes may still reach the record.
    pub exited: bool,
}

/// Uncommitted work [`Core::discard_agent_files`] could not save to the
/// agent's branch: its files were kept instead of deleted.
#[derive(Debug)]
pub(crate) struct KeptWork {
    /// Why it could not be saved.
    pub error: String,
    /// Where the files are now.
    pub path: PathBuf,
}

impl KeptWork {
    /// The system notice that tells the person.
    pub fn notice(&self, agent_name: &str) -> String {
        format!(
            "The uncommitted work of {} could not be saved to its branch ({}). Its files were kept at {}.",
            crate::routing::at_name(agent_name),
            self.error,
            self.path.display()
        )
    }
}

pub(crate) fn text_message(category: CategoryId, room: Room, author: Author, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category,
        room,
        author,
        created_ms: now_ms(),
        parts: vec![Part::Text { text: text.to_string() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}

impl Core {
    /// The agent's working copy (live actor's handle, or attach/open by path).
    pub async fn workspace_for(self: &Arc<Self>, ctx: &AgentCtx) -> RpcResult<WorkspaceHandle> {
        if let Some(rt) = self.agent_rt(ctx.agent)
            && !rt.ws.is_closed()
        {
            return Ok(rt.ws.clone());
        }
        let cat = self.cat_rt(ctx.category)?;
        cat.repo.workspace(&ctx.branch, &ctx.workdir).await.map_err(vcs_err)
    }

    /// Post as the human (`SendMessage`): mentions and the routing rule
    /// apply as for `PostMessage` (`crate::routing`); what reached nobody is
    /// also said in a system notice, since old clients don't show outcomes.
    pub fn send_human_message(&self, room: Room, text: &str) -> RpcResult<Message> {
        Ok(self.post_human(room, text, Vec::new(), true)?.message)
    }

    /// Post as an agent (the `post_message` tool). Other online agents of that
    /// room receive it, rate limited per sender/receiver pair.
    pub fn post_agent_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Message {
        let msg = text_message(ctx.category, room, Author::Agent(ctx.agent), text);
        self.publish(Event::MessageCreated(msg.clone()));
        // Forwarding wakes the other agents of the room (a new turn each): not while quiesced. The message is
        // kept and shown, and the hand-off is held until `Resume` (an activation that was refused or rolled
        // back), so that a chain of agents does not stall silently; a restart ends it like any turn it cuts.
        if crate::quiesce::hold_forward(self, ctx.agent, room, text, msg.id) {
            return msg;
        }
        self.forward_agent_message(ctx.agent, room, text, msg.id);
        msg
    }

    /// Hand a posted agent message to the other agents of its room that can take it (what `post_agent_message` does
    /// when not quiesced, and what `Resume` does for the ones that were held).
    pub(crate) fn forward_agent_message(&self, from: AgentId, room: Room, text: &str, message: MessageId) {
        let agents = self.room_category(room).and_then(|c| self.list_agents(Some(c))).unwrap_or_else(|e| {
            tracing::warn!("the agents of a room could not be read: {}", e.message);
            Vec::new()
        });
        for info in agents.into_iter().filter(|a| a.room == room && a.id != from) {
            if !self.can_take(&info, &self.effective_state(&info)) {
                continue;
            }
            let to = info.id;
            if self.may_forward(from, to) {
                let Some(rt) = self.agent_rt(to).filter(|rt| rt.handle.is_alive()) else {
                    // In error, with its actor gone: it is brought back for the message.
                    if let Ok(Some(msg)) = self.store.get_message(message) {
                        self.deliver_existing(&info, &msg);
                    }
                    continue;
                };
                self.send_with_fork_context(&rt, text.to_string(), |text| AgentCommand::UserMessage {
                    text,
                    author: Author::Agent(from),
                    message: Some(message),
                });
            } else {
                tracing::warn!("not forwarding message from agent {:?} to {:?}: rate limit (possible ping-pong)", from, to);
            }
        }
    }

    /// Default model when the spec leaves it empty. An empty string means none could be found (see
    /// [`Core::try_default_model`], which says why): a caller that can refuse should use that one.
    pub(crate) async fn default_model(&self, provider: &ProviderId, backend: &Backend) -> String {
        self.try_default_model(provider, backend).await.unwrap_or_default()
    }

    /// The provider's default model: the first of its own list, else its best known model from the catalog,
    /// else an error that says the models could not be read. Never a made-up id: no API accepts "default".
    pub(crate) async fn try_default_model(&self, provider: &ProviderId, backend: &Backend) -> RpcResult<String> {
        match provider {
            ProviderId::OpenAi => Ok(mlc_providers::models::default_openai_model().to_string()),
            ProviderId::Xai => Ok(mlc_providers::models::default_xai_model().to_string()),
            ProviderId::ClaudeCode => Ok("sonnet".to_string()),
            ProviderId::Custom(_) | ProviderId::OpenRouter | ProviderId::Hosted(_) => {
                let models = match backend {
                    Backend::Chat(b) => tokio::time::timeout(Duration::from_secs(3), b.models()).await,
                    Backend::Agent(b) => tokio::time::timeout(Duration::from_secs(3), b.models()).await,
                };
                if let Ok(Ok(m)) = models
                    && let Some(first) = m.first()
                {
                    return Ok(first.id.clone());
                }
                catalog_default_model(provider, &mlc_providers::catalog::current()).ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Unavailable,
                        format!("The models of {provider} could not be read (check its key and the connection), so no default model can be chosen. Pick a model, or try again."),
                    )
                })
            }
        }
    }

    /// An agent whose stored model is empty or the placeholder an older build wrote ("default") gets a real one
    /// before it starts, and the record is corrected so it is not asked again.
    async fn resolve_stored_model(&self, info: &mut AgentInfo, backend: &Backend) -> Result<(), String> {
        if !is_unresolved_model(&info.spec.model) {
            return Ok(());
        }
        let model = self.try_default_model(&info.spec.provider, backend).await.map_err(|e| e.message)?;
        info.spec.model = model.clone();
        crate::tuning::clamp_spec(self, &mut info.spec).await;
        let (effort, tuning) = (info.spec.reasoning_effort.clone(), info.spec.tuning.clone());
        if let Err(e) = self.store.update_agent(info.id, |a| {
            a.spec.model = model.clone();
            a.spec.reasoning_effort = effort.clone();
            a.spec.tuning = tuning.clone();
        }) {
            tracing::warn!("agent {:?}: its model {model} could not be saved: {e}", info.id);
        }
        Ok(())
    }

    /// `SpawnAgent`. The name `chordinator` is reserved for the built-in agent.
    pub async fn spawn_agent(
        self: &Arc<Self>,
        category: CategoryId,
        mut spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
    ) -> RpcResult<AgentInfo> {
        // Pragma asked for on an agent that cannot be on it (docs/specs/pragma.md §2). A fork is not asked: a copy keeps
        // what is stored. (An unknown provider is refused below.)
        if is_pragma(spec.reasoning_effort.as_deref())
            && let Some(backend) = self.backend(&spec.provider)
        {
            if spec.model.trim().is_empty() {
                spec.model = self.try_default_model(&spec.provider, &backend).await?;
            }
            let model = crate::tuning::model_info(self, &spec.provider, &spec.model).await;
            if let Some(why) = crate::pragma::refusal(self, &spec, &AgentMeta::default(), model.as_ref()) {
                return Err(RpcError::bad_request(why.reason()));
            }
        }
        self.spawn_agent_as(category, spec, placement, initial_prompt, false).await
    }

    /// [`Core::spawn_agent`]; `builtin`: allowed to create `@chordinator`
    /// (`crate::chordinator` only).
    pub(crate) async fn spawn_agent_as(
        self: &Arc<Self>,
        category: CategoryId,
        spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
        builtin: bool,
    ) -> RpcResult<AgentInfo> {
        self.spawn_agent_from(category, spec, placement, initial_prompt, builtin, None).await
    }

    /// [`Core::spawn_agent_as`] with the new branch created at `from` (a
    /// branch name or a full changeset id; `None` = `main`). `ForkRoom` starts
    /// an agent's copy where the original's branch stood.
    pub(crate) async fn spawn_agent_from(
        self: &Arc<Self>,
        category: CategoryId,
        spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
        builtin: bool,
        from: Option<String>,
    ) -> RpcResult<AgentInfo> {
        self.spawn_agent_for(category, spec, placement, initial_prompt, builtin, from, AgentMeta::default()).await
    }

    /// [`Core::spawn_agent_from`] for somebody: `meta` (its parent, its task of a workflow) is stored before the agent
    /// is. A crash in between leaves no agent that is online and belongs to nothing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_agent_for(
        self: &Arc<Self>,
        category: CategoryId,
        mut spec: AgentSpec,
        placement: AgentPlacement,
        initial_prompt: Option<String>,
        builtin: bool,
        from: Option<String>,
        meta: AgentMeta,
    ) -> RpcResult<AgentInfo> {
        spec.name = spec.name.trim().to_string();
        if spec.name.is_empty() {
            return Err(RpcError::bad_request("agent name is empty"));
        }
        if !builtin && crate::lifecycle::is_builtin_name(&spec.name) {
            return Err(RpcError::bad_request("@chordinator is built in: every project has one already. Pick another name."));
        }
        self.category(category)?;
        // An initial prompt starts a turn: refuse before anything (branch, room, record) is created.
        if initial_prompt.as_deref().is_some_and(|p| !p.trim().is_empty()) {
            crate::quiesce::refuse_if_quiesced(self)?;
        }
        let cat_rt = self.cat_rt(category)?;
        let backend = self.backend(&spec.provider).ok_or_else(|| {
            let mut known: Vec<String> = self.backends.read().keys().map(|p| p.to_string()).collect();
            known.sort();
            RpcError::bad_request(format!("provider `{}` is not available (available: {})", spec.provider, known.join(", ")))
        })?;
        if spec.model.trim().is_empty() {
            spec.model = self.try_default_model(&spec.provider, &backend).await?;
        }
        // Provider and model are final: the stored effort is one the model accepts (never a reason to refuse).
        crate::tuning::clamp_spec(self, &mut spec).await;

        let _guard = self.lifecycle.lock().await;
        // 1. Validate the placement and check the online cap before creating
        //    anything (idle agents are turned off only once the rest worked).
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
        // An agent a workflow makes has the workflow's limits (`workflow::room`), and turns nobody off.
        let counted = !builtin && meta.workflow.is_none();
        if counted {
            self.room_check(None).map_err(|reason| RpcError::new(ErrorCode::Conflict, reason))?;
        }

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
            let from = from.unwrap_or_else(|| MAIN_BRANCH.to_string());
            blocking(move || {
                repo.create_branch(&b, &from, Some(id)).map_err(vcs_err)?;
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

        // 3. Make room under the cap (evicting idle agents only); if busy
        //    agents filled it meanwhile, everything above is rolled back.
        if counted {
            self.make_room(None).await.map_err(|reason| RpcError::new(ErrorCode::Conflict, reason))?;
        }

        let own_meta = meta != AgentMeta::default();
        if own_meta {
            crate::tuning::update_meta(self, id, |m| *m = meta.clone());
        }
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
            meta,
        };
        if let Err(e) = self.store.insert_agent(&info) {
            if own_meta && let Err(e) = self.store.delete_setting(&mlc_protocol::tuning::settings::agent_meta(&id)) {
                tracing::debug!("forget the meta of an agent that was not stored: {e}");
            }
            return Err(e.into());
        }
        undo.disarm();
        let info = self.start_actor(info, backend, ws);
        self.activity.touch(&self.store, info.id);
        drop(_guard);

        if let Some(p) = initial_prompt.filter(|p| !p.trim().is_empty()) {
            // To the new agent only, whatever the room's routing rule says.
            self.post_to_agent(&info, &p)?;
        }
        let mut info = info;
        crate::tuning::attach_meta(self, &mut info);
        Ok(info)
    }

    /// While mlcd stops, no actor stays: the agent is stored as online and comes back with the next start.
    pub(crate) fn start_actor(self: &Arc<Self>, info: AgentInfo, backend: Backend, ws: WorkspaceHandle) -> AgentInfo {
        if matches!(backend, Backend::Agent(_)) {
            // Such a session keeps its own conversation: a chat model that takes over later reads the room instead.
            crate::resume::forget_requests(self, info.id);
        }
        let env = DaemonEnv::new(self.clone());
        let handle = spawn_agent_with(info, backend, env, self.cfg.agent_options.clone());
        let info = handle.info();
        let mut agents = self.agents.write();
        // Asked under the lock: the stop sets this first and then takes every agent out under the same lock, so this
        // one is either among them or not started.
        if self.is_shutting_down() {
            drop(agents);
            handle.send(AgentCommand::Stop);
            return info;
        }
        agents.insert(info.id, Arc::new(AgentRt { handle, ws }));
        info
    }

    /// Stop one agent (live or not). Its record stays, state `Stopped`
    /// (offline). Use [`Core::turn_off`] to also release its per-task dirs.
    pub async fn stop_agent(self: &Arc<Self>, id: AgentId) -> RpcResult<()> {
        let rt = self.agents.write().remove(&id);
        match rt {
            Some(rt) => {
                stop_rt(&rt, self.cfg.stop_timeout).await;
            }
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

    /// Stop a live actor for a restart on a changed record (`UpdateAgent`,
    /// `ClearRoom`) or before the agent is deleted (`RemoveAgent`, a fork
    /// rolled back): its turn is cancelled, its working copy closed and
    /// sub-zero ends whatever its processes left. Unlike [`Core::stop_agent`]
    /// the policy keeps its approvals (the agent goes on); the actor's last
    /// state (`Stopped`) is what the store holds until the restart. Waits up
    /// to [`PAUSE_WAIT_FACTOR`] × `cfg.stop_timeout` for the actor to exit and
    /// says whether it did ([`Paused::exited`]): an actor still running must
    /// not get a second one beside it. Call with `self.lifecycle` held.
    pub(crate) async fn pause_actor(self: &Arc<Self>, id: AgentId) -> Paused {
        let rt = self.agents.write().remove(&id);
        let alive = rt.as_ref().is_some_and(|rt| rt.handle.is_alive());
        let (last, exited) = match rt {
            Some(rt) => {
                let exited = stop_rt(&rt, self.cfg.stop_timeout * PAUSE_WAIT_FACTOR).await;
                (Some(rt.handle.info()), exited)
            }
            None => (None, true),
        };
        crate::subzero::release_owner(self, id).await;
        self.drop_agent_index(id);
        // Turn numbers start over with the next actor.
        self.searched.lock().remove(&id);
        Paused { last: last.filter(|_| alive), exited }
    }

    /// Start the actor of an agent [`Core::pause_actor`] stopped, from its
    /// stored record (keeping the token counters `last` had). A failure is
    /// recorded as the agent's error state and returned.
    pub(crate) async fn resume_actor(self: &Arc<Self>, id: AgentId, last: &AgentInfo) -> RpcResult<AgentInfo> {
        let mut stored = self.store.get_agent(id)?.ok_or_else(|| RpcError::not_found(format!("agent {id}")))?;
        stored.input_tokens = stored.input_tokens.max(last.input_tokens);
        stored.output_tokens = stored.output_tokens.max(last.output_tokens);
        if let Err(error) = self.restore_one(stored.clone()).await {
            self.fail(&stored, &error);
            return Err(RpcError::new(ErrorCode::Unavailable, format!("{} can't come back online: {error}", stored.spec.name)));
        }
        self.agent_info(id)
    }

    /// An agent is being deleted (`RemoveAgent`, `DeleteThread`, a fork
    /// rolled back): with its actor already stopped, commit what its working
    /// copy still holds (its branch stays, so nothing done is lost), then free
    /// its per-task dirs, its inbox and its working copy. Its record is the caller's to
    /// delete.
    ///
    /// Work that can't be committed (the working copy doesn't open, or the
    /// commit fails, e.g. while it waits on a pending merge) is never
    /// deleted: the working copy is moved to `cfg.kept_dir`
    /// (`kept/<name>-<id>-<ms>`; left where it is if that fails) and the
    /// returned [`KeptWork`] says why and where, for the caller to tell the
    /// person.
    pub(crate) async fn discard_agent_files(self: &Arc<Self>, info: &AgentInfo) -> Option<KeptWork> {
        // What others sent it are copies, and it was never its work.
        let inbox = crate::attachments::inbox(self, info.category, info.id);
        let _ = blocking(move || {
            match std::fs::remove_dir_all(&inbox) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("remove {}: {e}", inbox.display()),
            }
            Ok(())
        })
        .await;
        let unsaved = if !info.workdir.is_dir() {
            None
        } else {
            match self.cat_rt(info.category) {
                Err(e) => Some(e.message),
                Ok(cat) => match cat.repo.workspace(&info.branch, &info.workdir).await {
                    Ok(ws) => {
                        let msg = format!("Uncommitted work of {}, saved when the agent was removed", info.spec.name);
                        let failed = match ws.commit(Author::Agent(info.id), &msg).await {
                            Ok(Some(cs)) => {
                                tracing::info!("saved the uncommitted work of agent {:?} as {} on {}", info.id, cs.id.short(), info.branch);
                                None
                            }
                            Ok(None) => None,
                            Err(e) => Some(vcs_err(e).message),
                        };
                        if let Err(e) = ws.close().await {
                            tracing::debug!("close workspace of {:?}: {e}", info.id);
                        }
                        failed
                    }
                    Err(e) => Some(vcs_err(e).message),
                },
            }
        };
        self.release_task_dirs(&AgentCtx::from_info(info)).await;
        // An ADK agent's session store (gemini.md §9) goes with the agent; nothing there is the person's work.
        let adk_state = crate::adk::paths(&self.cfg).agent_state(&info.id.to_string());
        let _ = blocking(move || {
            if let Err(e) = std::fs::remove_dir_all(&adk_state)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("remove {}: {e}", adk_state.display());
            }
            Ok(())
        })
        .await;
        if let Some(error) = unsaved {
            let path = self.keep_workdir(info).await;
            tracing::warn!(
                "the uncommitted work of agent {} ({:?}) on {} could not be saved ({error}); its files were kept at {}",
                info.spec.name,
                info.id,
                info.branch,
                path.display()
            );
            return Some(KeptWork { error, path });
        }
        let dir = info.workdir.clone();
        let _ = blocking(move || {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("remove {}: {e}", dir.display()),
            }
            Ok(())
        })
        .await;
        None
    }

    /// Move a deleted agent's working copy to `cfg.kept_dir` and return
    /// where its files are (its old place if the move fails).
    async fn keep_workdir(&self, info: &AgentInfo) -> PathBuf {
        let from = info.workdir.clone();
        let kept = self.cfg.kept_dir(info.category);
        let name = format!("{}-{}-{}", slug(&info.spec.name, 24), info.id.to_string().to_lowercase(), now_ms());
        let fallback = from.clone();
        let moved = blocking(move || {
            let to = kept.join(name);
            let r = std::fs::create_dir_all(&kept).and_then(|()| std::fs::rename(&from, &to));
            Ok(match r {
                Ok(()) => to,
                Err(e) => {
                    tracing::warn!("move {} to {}: {e}; leaving it where it is", from.display(), to.display());
                    from
                }
            })
        })
        .await;
        moved.unwrap_or(fallback)
    }

    /// Forget a deleted agent's in-memory traces (approvals held by the
    /// policy, activity, working-copy index, memory-search turn).
    pub(crate) fn forget_agent(&self, id: AgentId) {
        self.policy.forget_agent(id);
        self.activity.forget(id);
        self.drop_agent_index(id);
        self.searched.lock().remove(&id);
        self.forget_fork_context(id);
        // Its skill shelf, cards and remembered denials (docs/specs/skills.md section 3.1).
        crate::skills::forget(self, id);
        crate::resume::forget(self, id);
        // Its goals, nudges and watches, and the coordinator's subscriptions to it (docs/specs/autonomy.md §2.3).
        crate::watch::forget(self, id);
        // Its small per-agent settings (bookkeeping, summary, pending summary request) go with it.
        for key in [mlc_protocol::tuning::settings::agent_meta(&id), mlc_protocol::tuning::settings::agent_summary(&id), crate::compaction::summarize_next_key(id)] {
            if let Err(e) = self.store.delete_setting(&key) {
                tracing::debug!("forget {key}: {e}");
            }
        }
    }

    /// Stop every live agent matching `pred`; returns their ids.
    pub async fn stop_agents_where(self: &Arc<Self>, pred: impl Fn(&AgentInfo) -> bool) -> Vec<AgentId> {
        let rts: Vec<Arc<AgentRt>> = {
            let mut agents = self.agents.write();
            let ids: Vec<AgentId> = agents.iter().filter(|(_, rt)| pred(&rt.handle.info())).map(|(id, _)| *id).collect();
            ids.iter().filter_map(|id| agents.remove(id)).collect()
        };
        let ids: Vec<AgentId> = rts.iter().map(|rt| rt.handle.id()).collect();
        futures::future::join_all(rts.iter().map(|rt| stop_rt(rt, self.cfg.stop_timeout))).await;
        futures::future::join_all(ids.iter().map(|id| crate::subzero::release_owner(self, *id))).await;
        for id in &ids {
            self.policy.forget_agent(*id);
            self.drop_agent_index(*id);
        }
        ids
    }

    /// Bring back the agents that were online when the daemon last exited
    /// (offline and error agents stay as they are). Actors only: backend
    /// processes start with the next message. Beyond the online cap, the
    /// least recently active ones stay offline.
    pub async fn restore_agents(self: &Arc<Self>) {
        let agents = match self.store.list_agents(None) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("list agents: {e}");
                return;
            }
        };
        self.activity.load(&self.store);
        let mut online: Vec<AgentInfo> = agents.into_iter().filter(|a| a.state.lifecycle().is_online()).collect();
        // Most recently active first: they are the ones kept under the cap.
        online.sort_by_key(|a| std::cmp::Reverse(self.activity.last_active(a)));
        let cap = self.max_online();
        // The agents of a workflow that goes on come back beside the cap.
        let workflows = crate::workflow::room::unfinished(self);
        let mut kept = 0usize;
        for info in online {
            let works = !workflows.is_empty() && crate::tuning::load_meta(self, info.id).workflow.is_some_and(|w| workflows.contains(&w.id));
            let builtin = works || crate::lifecycle::is_builtin(&info);
            let result = if !self.cfg.restore_agents {
                Err(None)
            } else if !builtin && kept >= cap {
                tracing::info!("agent {} ({:?}) stays offline: more than {cap} agents were online", info.spec.name, info.id);
                Err(None)
            } else {
                self.restore_one(info.clone()).await.map_err(Some)
            };
            match result {
                Ok(()) => kept += usize::from(!builtin),
                Err(e) => {
                    let state = match e {
                        Some(error) => {
                            tracing::warn!("agent {:?} ({}) not restored: {error}", info.id, info.spec.name);
                            AgentState::Failed { error }
                        }
                        None => AgentState::Stopped,
                    };
                    if let Err(e) = self.store.update_agent(info.id, |a| a.state = state) {
                        tracing::warn!("update agent {:?}: {e}", info.id);
                    }
                }
            }
        }
    }

    /// Start the actor of a stored agent (restore, `/agent on`). Its working
    /// copy is opened, or materialized again from its branch if it is gone.
    pub(crate) async fn restore_one(self: &Arc<Self>, mut info: AgentInfo) -> Result<(), String> {
        let backend = self.backend(&info.spec.provider).ok_or_else(|| format!("provider {} is not available", info.spec.provider))?;
        self.resolve_stored_model(&mut info, &backend).await?;
        let cat = self.cat_rt(info.category).map_err(|e| e.message)?;
        let w = info.workdir.clone();
        blocking(move || std::fs::create_dir_all(&w).map_err(|e| RpcError::internal(format!("create {}: {e}", w.display()))))
            .await
            .map_err(|e| e.message)?;
        let ws = cat.repo.workspace(&info.branch, &info.workdir).await.map_err(|e| vcs_err(e).message)?;
        let info = self.start_actor(info, backend, ws);
        tracing::info!("agent {} ({:?}) is online", info.spec.name, info.id);
        // A hold that ended while it was offline left it a continue and messages (docs/specs/usage.md §4).
        crate::usage::came_online(self, info.id);
        Ok(())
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

/// Stop an actor and close its working copy. True when the actor exited
/// within `timeout`; otherwise it is left running (logged).
pub(crate) async fn stop_rt(rt: &AgentRt, timeout: Duration) -> bool {
    let exited = tokio::time::timeout(timeout, rt.handle.stop()).await.is_ok();
    if !exited {
        tracing::warn!("agent {:?} did not stop within {timeout:?}", rt.handle.id());
    }
    if let Err(e) = rt.ws.close().await {
        tracing::debug!("close workspace of {:?}: {e}", rt.handle.id());
    }
    exited
}
