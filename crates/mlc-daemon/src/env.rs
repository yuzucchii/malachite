//! [`DaemonEnv`]: the daemon's implementation of `mlc_agent::AgentEnv`,
//! backed by the store, policy, sandbox, VCS and code index.

use crate::core::{Core, RpcResult, blocking, index_err, vcs_err};
use anyhow::{Context, Result, anyhow, bail};
use mlc_agent::{AgentCtx, AgentEnv, ChannelListing, DirEntry, ExecOutput, ExecRequest};
use mlc_policy::CommandCtx;
use mlc_protocol::*;
use mlc_protocol::subzero::{SzRequest, SzResponse, UiBuild};
use mlc_index::CodeIndex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// An agent's view of the code index: a fork of the category index rooted at
/// the agent's working copy, so the agent's own edits are searchable.
/// Refreshed (incrementally) before a query when it is marked dirty — the
/// agent wrote a file, ran a command, deleted a file, or Claude Code used a
/// mutating tool — or when the last refresh is older than [`INDEX_MAX_AGE`]
/// (changes the daemon does not see, e.g. background processes).
pub(crate) struct AgentIndex {
    workdir: PathBuf,
    index: CodeIndex,
    dirty: AtomicBool,
    refreshed: parking_lot::Mutex<Option<Instant>>,
}

/// Re-check an agent's working copy at least this often when queried.
const INDEX_MAX_AGE: Duration = Duration::from_secs(5);

impl AgentIndex {
    pub fn mark_dirty(&self) { self.dirty.store(true, Ordering::SeqCst); }

    /// The index, refreshed first if needed (blocking: call on the blocking pool).
    fn fresh(&self) -> RpcResult<CodeIndex> {
        let stale = self.refreshed.lock().is_none_or(|t| t.elapsed() > INDEX_MAX_AGE);
        if self.dirty.swap(false, Ordering::SeqCst) || stale {
            let started = Instant::now();
            if let Err(e) = self.index.refresh() {
                self.mark_dirty();
                return Err(index_err(e));
            }
            *self.refreshed.lock() = Some(started);
        }
        Ok(self.index.clone())
    }
}

#[derive(Clone)]
pub(crate) struct DaemonEnv {
    pub core: Arc<Core>,
}

pub(crate) fn command_ctx(ctx: &AgentCtx) -> CommandCtx {
    CommandCtx::new(ctx.agent, ctx.category, ctx.workdir.clone(), ctx.mode)
}

/// [`command_ctx`] of a command that mlcd runs ([`AgentEnv::exec`]): the policy knows the variables it starts with.
pub(crate) fn exec_ctx(core: &Core, ctx: &AgentCtx) -> CommandCtx {
    let (set, mut own) = exec_env(core, ctx);
    let mut env = Vec::new();
    if core.cfg.sandbox {
        let state = core.cfg.sandbox_state_dir();
        own.extend([state.join("cache"), sandbox_tmp(&core.cfg, ctx)]);
        env = mlc_policy::sandbox::tool_env(&mlc_policy::ExecRequest { workdir: ctx.workdir.clone(), state_dir: Some(state), ..Default::default() });
    }
    env.extend(set);
    command_ctx(ctx).started_with(env, own)
}

/// The same for a command that Claude Code runs itself, in the environment of its session ([`AgentEnv::session_env`]).
pub(crate) fn session_ctx(core: &Core, ctx: &AgentCtx) -> CommandCtx {
    let (env, own) = build_env(core, ctx);
    command_ctx(ctx).started_with(env, own)
}

/// Directories the agent may write to beyond its workdir (approved `write <dir>` signatures).
fn extra_write_paths(core: &Core, ctx: &AgentCtx) -> Vec<PathBuf> {
    core.policy
        .approvals()
        .into_iter()
        .filter(|a| match a.scope {
            PermissionScope::Global => true,
            PermissionScope::Category => a.category == Some(ctx.category),
            PermissionScope::Agent => core.policy.is_for(a, ctx.agent),
            PermissionScope::Once => false,
        })
        // Approved `write <dir>` signatures are literal directories (no globs).
        .filter_map(|a| a.signature.strip_prefix("write ").map(PathBuf::from))
        .filter(|p| p.is_absolute() && p.as_os_str() != "/" && !p.to_string_lossy().contains('*'))
        .collect()
}

/// Is `path` on a drive of Windows that this agent does not see in its sandbox either? The daemon could open it.
pub(crate) fn on_closed_drive(core: &Core, ctx: &AgentCtx, path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    if mlc_jail::on_windows_drive(path) {
        use mlc_agent::fs::real_path;
        let real = real_path(path);
        let mut open = extra_write_paths(core, ctx);
        open.push(ctx.workdir.clone());
        open.push(agent_target_dir(core, ctx));
        open.extend(core.category(ctx.category).ok().map(|c| c.root));
        return !open.iter().any(|d| real.starts_with(real_path(d)));
    }
    let _ = (core, ctx, path);
    false
}

/// Why [`on_closed_drive`] refuses, for the agent.
pub(crate) const CLOSED_DRIVE: &str = "a drive of Windows, of which agents see only their project and the folders the owner granted";

fn rpc(e: RpcError) -> anyhow::Error { anyhow!(e.message) }

impl DaemonEnv {
    pub fn new(core: Arc<Core>) -> Arc<Self> { Arc::new(Self { core }) }

    /// The agent's working-copy index, up to date (created on first use by
    /// forking the category index).
    async fn agent_index(&self, ctx: &AgentCtx) -> Result<CodeIndex> {
        let existing = self.core.agent_indexes.lock().get(&ctx.agent).filter(|ix| ix.workdir == ctx.workdir).cloned();
        let ix = match existing {
            Some(ix) => ix,
            None => {
                let rt = self.core.cat_rt(ctx.category).map_err(rpc)?;
                let base = rt.index().map_err(rpc)?.clone();
                let workdir = ctx.workdir.clone();
                let index = blocking(move || base.fork(&workdir).map_err(index_err)).await.map_err(rpc)?;
                let ix = Arc::new(AgentIndex {
                    workdir: ctx.workdir.clone(),
                    index,
                    dirty: AtomicBool::new(true),
                    refreshed: parking_lot::Mutex::new(None),
                });
                // Only index live agents (a stopped agent's entry would never be dropped).
                if self.core.agent_rt(ctx.agent).is_some() {
                    self.core.agent_indexes.lock().insert(ctx.agent, ix.clone());
                }
                ix
            }
        };
        blocking(move || ix.fresh()).await.map_err(rpc)
    }

    fn check_category(&self, ctx: &AgentCtx, room: Room) -> Result<()> {
        let cat = self.core.room_category(room).map_err(rpc)?;
        if cat != ctx.category {
            bail!("that room belongs to another category; agents can only access their own category");
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentEnv for DaemonEnv {
    fn emit(&self, event: Event) {
        if let Event::MessageCreated(m) = &event {
            // An answer begins: what it is for is known now, while the turn that writes it has its input.
            crate::spawn::note_answer(&self.core, m);
        }
        self.core.publish(event);
    }

    async fn history(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<Vec<Message>> {
        self.check_category(ctx, room)?;
        self.core.history(room, None, limit).map_err(rpc)
    }

    async fn room_page(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<RoomPage> {
        self.check_category(ctx, room)?;
        self.core.room_page(room, None, limit).map_err(rpc)
    }

    async fn save_backend_session(&self, ctx: &AgentCtx, session: &str) -> Result<()> {
        self.core.store.set_backend_session(ctx.agent, Some(session)).context("save backend session")
    }

    async fn load_backend_session(&self, ctx: &AgentCtx) -> Result<Option<String>> {
        self.core.store.backend_session(ctx.agent).context("load backend session")
    }

    // The daemon is not sandboxed, so every file op re-checks the
    // symlink-resolved path (a link in the workdir may point anywhere) and the
    // `mlc_agent::fs` helpers open exactly that resolved path, through no link.

    async fn fs_read(&self, ctx: &AgentCtx, path: &Path) -> Result<Vec<u8>> {
        crate::builds::reach(&self.core, ctx, path).await?;
        let real = mlc_agent::fs::real_path(path);
        if self.core.is_secret(path) || self.core.is_secret(&real) {
            bail!("reading {} is not allowed (credential location)", path.display());
        }
        if on_closed_drive(&self.core, ctx, path) || on_closed_drive(&self.core, ctx, &real) {
            bail!("reading {} is not allowed ({CLOSED_DRIVE})", path.display());
        }
        mlc_agent::fs::read_exact(path, real).await
    }

    async fn fs_size(&self, ctx: &AgentCtx, path: &Path) -> Option<u64> {
        // What keeps it from being restored is said when it is read.
        crate::builds::reach(&self.core, ctx, path).await.ok()?;
        mlc_agent::fs::size(path).await
    }

    async fn fs_write(&self, ctx: &AgentCtx, path: &Path, data: &[u8]) -> Result<()> {
        // The containment decision was made by `check_write` on the resolved
        // path, which is `path`: a link in it now is not followed.
        if self.core.is_secret(path) {
            bail!("writing {} is not allowed (credential location)", path.display());
        }
        crate::builds::reach(&self.core, ctx, path).await?;
        // By its name in the working copy, wherever that lies.
        let named = path.strip_prefix(mlc_agent::fs::real_path(&ctx.workdir)).map(|rel| ctx.workdir.join(rel));
        crate::builds::edited(&self.core, ctx.agent, named.as_deref().unwrap_or(path));
        let r = mlc_agent::fs::write_exact(path, data).await;
        self.core.touch_agent_index(ctx.agent);
        r
    }

    async fn fs_list(&self, ctx: &AgentCtx, path: &Path) -> Result<Vec<DirEntry>> {
        if self.core.is_secret(path) {
            bail!("listing {} is not allowed (credential location)", path.display());
        }
        if on_closed_drive(&self.core, ctx, path) {
            bail!("listing {} is not allowed ({CLOSED_DRIVE})", path.display());
        }
        crate::builds::reach(&self.core, ctx, path).await?;
        let mut all = mlc_agent::fs::list(path).await?;
        // One that is compressed is as much there as before.
        for name in crate::builds::packed_in(&self.core, path) {
            if !all.iter().any(|e| e.name == name) {
                let at = all.partition_point(|e| e.is_dir && e.name < name);
                all.insert(at, DirEntry { name, is_dir: true, size: 0 });
            }
        }
        Ok(all)
    }

    async fn check_command(&self, ctx: &AgentCtx, command: &str) -> PolicyDecision {
        self.core.policy.check_command(&exec_ctx(&self.core, ctx), command)
    }

    async fn check_command_in(&self, ctx: &AgentCtx, cwd: &Path, command: &str) -> PolicyDecision {
        self.core.policy.check_command_in(&exec_ctx(&self.core, ctx), cwd, command)
    }

    async fn check_write(&self, ctx: &AgentCtx, path: &Path) -> PolicyDecision {
        check_write_resolved(&self.core, ctx, path)
    }

    async fn request_permission(&self, request: PermissionRequest) -> PermissionResolution {
        self.core.request_permission(request).await
    }

    async fn exec(&self, ctx: &AgentCtx, req: ExecRequest) -> Result<ExecOutput> {
        let cfg = &self.core.cfg;
        let cwd = if req.cwd.as_os_str().is_empty() { ctx.workdir.clone() } else { req.cwd };
        let mut extra_write_paths = extra_write_paths(&self.core, ctx);
        let (env, own) = exec_env(&self.core, ctx);
        create_dirs(&own).await;
        extra_write_paths.extend(own);
        // Builds of a swarm take turns; the command's time begins after the wait.
        let _turn = crate::build_slots::turn(&self.core, ctx.agent, &req.command).await;
        // What it may read where its sandbox shows nothing else. (On macOS all that is not denied can be read.)
        let mut read_paths = self.read_dirs(ctx).await;
        read_paths.extend(self.project_root(ctx).await);
        // What was packed since is there again, and stays while the command runs.
        let _uses = crate::builds::enter(&self.core, ctx, &req.command, Some(&cwd)).await?;
        let preq = mlc_policy::ExecRequest {
            command: req.command,
            cwd,
            workdir: ctx.workdir.clone(),
            allow_network: cfg.allow_network,
            timeout: req.timeout,
            max_output: cfg.exec_max_output,
            extra_write_paths,
            env,
            sandboxed: cfg.sandbox,
            // The socket / auth dir / database this daemon actually uses (they
            // differ from the default paths with `mlcd --socket` or a custom data dir).
            deny_unix_sockets: vec![cfg.socket.clone()],
            // The skill shelves too: an agent's shell never reads or writes them (skill_run does, through the plan).
            secret_paths: vec![cfg.auth_dir(), cfg.db_path(), cfg.skills_dir()],
            state_dir: Some(cfg.sandbox_state_dir()),
            read_paths,
        };
        let out = mlc_policy::exec(preq).await;
        self.core.touch_agent_index(ctx.agent);
        let out = out.map_err(|e| anyhow!("{e}"))?;
        Ok(ExecOutput { exit_code: out.exit_code, stdout: out.stdout, stderr: out.stderr, timed_out: out.timed_out, truncated: out.truncated })
    }

    // Index queries run against the agent's own working copy (see [`AgentIndex`]).

    async fn search_symbols(&self, ctx: &AgentCtx, query: &str, limit: u32) -> Result<Vec<SymbolHit>> {
        Ok(self.agent_index(ctx).await?.search_symbols(query, limit as usize))
    }

    async fn grep(&self, ctx: &AgentCtx, pattern: &str, limit: u32) -> Result<Vec<GrepHit>> {
        let index = self.agent_index(ctx).await?;
        let pattern = pattern.to_string();
        blocking(move || index.grep(&pattern, limit as usize).map_err(index_err)).await.map_err(rpc)
    }

    async fn repo_map(&self, ctx: &AgentCtx, budget_tokens: u32, focus: Option<&str>) -> Result<(String, u32)> {
        let index = self.agent_index(ctx).await?;
        let focus = focus.map(str::to_string);
        blocking(move || {
            let m = index.repo_map(budget_tokens, focus.as_deref());
            Ok((m.text, m.tokens))
        })
        .await
        .map_err(rpc)
    }

    async fn outline(&self, ctx: &AgentCtx, path: &str) -> Result<Vec<SymbolHit>> {
        self.agent_index(ctx).await?.outline(path).map_err(|e| rpc(index_err(e)))
    }

    async fn list_channels(&self, ctx: &AgentCtx) -> Result<Vec<ChannelListing>> {
        list_channels(&self.core, ctx.category).map_err(rpc)
    }

    async fn list_agents(&self, ctx: &AgentCtx) -> Result<Vec<AgentInfo>> {
        self.core.list_agents(Some(ctx.category)).map_err(rpc)
    }

    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> {
        self.check_category(ctx, room)?;
        // A finish summary answers the turn's input: noted now, while the turn still has it.
        crate::spawn::note_finish(&self.core, ctx.agent, text);
        if !crate::workflow::may_post(&self.core, ctx, text)? {
            let msg = crate::agents::text_message(ctx.category, room, Author::Agent(ctx.agent), text);
            self.core.publish(Event::MessageCreated(msg.clone()));
            return Ok(msg);
        }
        Ok(self.core.post_agent_message(ctx, room, text))
    }

    async fn vcs_status(&self, ctx: &AgentCtx) -> Result<Vec<FileChange>> {
        let ws = self.core.workspace_for(ctx).await.map_err(rpc)?;
        ws.status().await.map_err(|e| rpc(vcs_err(e)))
    }

    async fn vcs_diff(&self, ctx: &AgentCtx, path: Option<&str>) -> Result<Vec<FileChange>> {
        let ws = self.core.workspace_for(ctx).await.map_err(rpc)?;
        let mut changes = ws.diff().await.map_err(|e| rpc(vcs_err(e)))?;
        if let Some(p) = path.map(|p| p.trim_matches('/')).filter(|p| !p.is_empty() && *p != ".") {
            let dir = format!("{p}/");
            changes.retain(|c| c.path == p || c.path.starts_with(&dir));
        }
        Ok(changes)
    }

    async fn commit(&self, ctx: &AgentCtx, message: &str) -> Result<Option<ChangesetInfo>> {
        let ws = self.core.workspace_for(ctx).await.map_err(rpc)?;
        let info = ws.commit(Author::Agent(ctx.agent), message).await.map_err(|e| rpc(vcs_err(e)))?;
        if let Some(info) = &info {
            // A commit that raced its branch may wait for merge decisions.
            crate::merges::after_commit(&self.core, ctx, info).await;
        }
        Ok(info)
    }

    async fn delete_file(&self, ctx: &AgentCtx, path: &str) -> Result<()> {
        crate::builds::reach(&self.core, ctx, &ctx.workdir.join(path)).await?;
        let ws = self.core.workspace_for(ctx).await.map_err(rpc)?;
        let removed = ws.delete_file(path).await;
        self.core.touch_agent_index(ctx.agent);
        let removed = removed.map_err(|e| rpc(vcs_err(e)))?;
        if removed.is_empty() {
            bail!("no such file in the workspace: {path}");
        }
        Ok(())
    }

    async fn release_task(&self, ctx: &AgentCtx) -> Result<()> {
        if !crate::workflow::keeps_build(&self.core, ctx.agent) {
            self.core.release_task_dirs(ctx).await;
        }
        Ok(())
    }

    async fn process_released(&self, ctx: &AgentCtx) {
        // Whatever the stopped process tree left behind is sub-zero's to end.
        crate::subzero::release_owner(&self.core, ctx.agent).await;
    }

    fn inputs_dropped(&self, ctx: &AgentCtx, messages: &[MessageId]) {
        // No turn took them: "Bring online" may deliver them again.
        for m in messages {
            self.core.dispatched.release(*m, ctx.agent);
        }
        tracing::info!("agent {} stopped with {} message(s) not yet taken; they can be delivered again", ctx.agent, messages.len());
    }

    fn notice_taken(&self, ctx: &AgentCtx, message: MessageId, text: &str) { crate::resume::notice_taken(&self.core, ctx.agent, message, text) }

    async fn notices_taken(&self, ctx: &AgentCtx) -> Vec<MessageId> { crate::resume::notices(&self.core, ctx.agent) }

    async fn save_requests(&self, ctx: &AgentCtx, requests: String) { crate::resume::save_requests(&self.core, ctx.agent, requests) }
    async fn save_waiting(&self, ctx: &AgentCtx, waiting: Option<String>) { crate::resume::save_waiting(&self.core, ctx.agent, waiting) }
    async fn load_waiting(&self, ctx: &AgentCtx) -> Option<String> { crate::resume::load_waiting(&self.core, ctx.agent) }
    async fn load_requests(&self, ctx: &AgentCtx) -> Option<String> { crate::resume::load_requests(&self.core, ctx.agent) }
    async fn message_deleted(&self, _ctx: &AgentCtx, message: MessageId) -> bool { self.core.live_message(message).is_none() && matches!(self.core.store.get_message(message), Ok(None)) }
    async fn request_withdrawn(&self, ctx: &AgentCtx, message: MessageId) -> bool { crate::resume::is_withdrawn(&self.core, ctx.agent, message) }

    async fn is_unrecorded(&self, ctx: &AgentCtx, rel: &str) -> bool {
        let (root, path, cat, branch) = (ctx.workdir.clone(), rel.to_string(), self.core.cat_rt(ctx.category), ctx.branch.clone());
        tokio::task::spawn_blocking(move || {
            // A file the branch has already is recorded whatever the ignore files say.
            mlc_vcs::is_ignored(&root, &path) && !cat.is_ok_and(|c| c.repo.head(&branch).and_then(|h| c.repo.list_files(&h)).is_ok_and(|all| all.contains(&path)))
        })
        .await
        .unwrap_or(false)
    }

    fn delegates(&self) -> Vec<String> { crate::delegate::available(&self.core) }

    fn language_servers(&self, ctx: &AgentCtx) -> bool { crate::lsp::offered(&ctx.workdir) }
    async fn code_query(&self, ctx: &AgentCtx, path: &Path, query: mlc_agent::CodeQuery) -> Result<String> {
        crate::lsp::query(&self.core, ctx, path, query).await
    }

    fn external_tools(&self, ctx: &AgentCtx) -> Vec<ToolDef> { self.core.mcp.tools_for(ctx.category) }
    fn check_external_tool(&self, ctx: &AgentCtx, name: &str) -> PolicyDecision { crate::mcp_servers::check(&self.core, ctx, name) }
    async fn call_external_tool(&self, ctx: &AgentCtx, name: &str, input: serde_json::Value) -> Result<ToolOutput> {
        crate::mcp_servers::call(&self.core, ctx, name, input).await
    }

    async fn session_env(&self, ctx: &AgentCtx) -> (Vec<(String, String)>, Vec<PathBuf>) {
        let (mut env, write_paths) = build_env(&self.core, ctx);
        create_dirs(&write_paths).await;
        // Claude Code runs its commands itself. This process has the bare PATH of a LaunchAgent: with the owner's own, its
        // shell finds `node`, `cargo` and the rest, as `bash` and `run_code` do.
        if let Ok(Some(path)) = tokio::task::spawn_blocking(mlc_policy::sandbox::login_path).await {
            env.push(("PATH".into(), path));
        }
        (env, write_paths)
    }

    async fn delegate(&self, ctx: &AgentCtx, req: mlc_agent::DelegateRequest) -> Result<mlc_agent::DelegateOutput> {
        crate::delegate::run(&self.core, ctx, req).await
    }

    async fn stage_ui_build(&self, ctx: &AgentCtx, binary: &Path, note: Option<&str>) -> Result<UiBuild> {
        crate::builds::reach(&self.core, ctx, binary).await?;
        let binary = check_ui_binary(&self.core, ctx, binary)?;
        let who = format!("agent {} ({})", ctx.name, ctx.agent);
        let note = Some(match note.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => format!("{who}: {n}"),
            None => who,
        });
        match sz_call(&self.core, SzRequest::StageUiBuild { binary, note }).await.map_err(rpc)? {
            SzResponse::UiBuild(b) => Ok(b),
            other => bail!("unexpected answer from sub-zero: {other:?}"),
        }
    }

    fn daemon_socket(&self) -> PathBuf { self.core.cfg.socket.clone() }

    fn mlc_binary(&self) -> PathBuf { self.core.cfg.resolved_mlc_binary() }

    // ── skills, plans and forms (crate::skills, crate::plans; docs/specs/skills.md) ──

    async fn project_root(&self, ctx: &AgentCtx) -> Option<PathBuf> { self.core.category(ctx.category).ok().map(|c| c.root) }

    fn skills_enabled(&self) -> bool { true }
    fn decisions_enabled(&self) -> bool { true }
    async fn skill_install(&self, ctx: &AgentCtx, source: &str, subdir: Option<&str>) -> Result<mlc_agent::ToolReply> {
        crate::skills::tool_install(&self.core, ctx, source, subdir).await.map_err(rpc)
    }
    async fn skill_list(&self, ctx: &AgentCtx) -> Result<mlc_agent::ToolReply> { crate::skills::tool_list(&self.core, ctx).map_err(rpc) }
    async fn skill_load(&self, ctx: &AgentCtx, name: &str) -> Result<mlc_agent::ToolReply> { crate::skills::tool_load(&self.core, ctx, name).await.map_err(rpc) }
    async fn skill_run(&self, ctx: &AgentCtx, run: SkillInvocation) -> Result<mlc_agent::ToolReply> { crate::skills::tool_run(&self.core, ctx, run).await.map_err(rpc) }
    async fn submit_plan(&self, ctx: &AgentCtx, plan: PlanInput) -> Result<mlc_agent::ToolReply> { crate::plans::submit_plan(&self.core, ctx, plan).await.map_err(rpc) }
    async fn submit_plan_with(&self, ctx: &AgentCtx, plan: PlanInput, if_no_answer: mlc_protocol::decision::IfNoAnswer) -> Result<mlc_agent::ToolReply> {
        crate::plans::submit_plan_with(&self.core, ctx, plan, if_no_answer).await.map_err(rpc)
    }
    async fn ask_user(&self, ctx: &AgentCtx, form: Form) -> Result<mlc_agent::ToolReply> { crate::plans::ask_user(&self.core, ctx, form).map_err(rpc) }
    fn form_tier(&self) -> FormTier { crate::plans::form_tier(&self.core) }
    async fn loaded_skills_prompt(&self, ctx: &AgentCtx) -> Option<String> { crate::skills::loaded_prompt(&self.core, ctx).await }
    async fn loaded_skills(&self, ctx: &AgentCtx) -> Vec<SkillEntry> { crate::skills::loaded_entries(&self.core, ctx) }
    async fn peek_permission(&self, ctx: &AgentCtx, signature: &str, subject: &PermissionSubject) -> mlc_agent::PermissionPeek {
        self.core.peek_permission(ctx.agent, signature, subject)
    }

    // ── memory (docs/specs/memory-retrieval.md) ──

    fn has_memory(&self) -> bool { true }

    // ── tuning, spawning, web, summaries (docs/specs/providers.md): each in its own module ──
    async fn effective(&self, ctx: &AgentCtx) -> EffectiveTuning { crate::tuning::effective(&self.core, ctx).await }
    fn spawn_enabled(&self) -> bool { crate::spawn::enabled(&self.core) }
    async fn spawn_child(&self, ctx: &AgentCtx, req: SpawnChild) -> Result<ChildInfo> { crate::spawn::spawn_child(&self.core, ctx, req).await }
    async fn ask_child(&self, ctx: &AgentCtx, req: mlc_protocol::AskChild) -> Result<mlc_protocol::ChildReport> { crate::spawn::ask_child(&self.core, ctx, req).await }
    async fn children(&self, ctx: &AgentCtx) -> Result<Vec<ChildInfo>> { crate::spawn::children(&self.core, ctx).await }
    async fn fire_child(&self, ctx: &AgentCtx, child: &str, reason: &str) -> Result<ChildInfo> { crate::fire::fire_child(&self.core, ctx, child, reason).await }
    fn workflows_offered(&self, ctx: &AgentCtx) -> bool { crate::workflow::offered(&self.core, ctx) }
    async fn start_workflow(&self, ctx: &AgentCtx, spec: WorkflowSpec) -> Result<WorkflowStatus> { crate::workflow::start_workflow(&self.core, ctx, spec).await }
    async fn workflows(&self, ctx: &AgentCtx) -> Result<Vec<WorkflowStatus>> { crate::workflow::workflows(&self.core, ctx).await }
    async fn cancel_workflow(&self, ctx: &AgentCtx, id: &str) -> Result<()> { crate::workflow::cancel_workflow(&self.core, ctx, id).await }
    async fn steer_workflow(&self, ctx: &AgentCtx, id: Option<&str>, steer: Steer) -> Result<WorkflowStatus> { crate::workflow::steer_workflow(&self.core, ctx, id, steer).await }
    fn task_form(&self, ctx: &AgentCtx) -> Option<TaskForm> { crate::workflow::reviews::form(&self.core, ctx) }
    async fn task_report(&self, ctx: &AgentCtx, report: &TaskReport) -> Result<()> { crate::workflow::reviews::file(&self.core, ctx, report) }
    fn web_tools(&self) -> WebAvail { crate::search::avail(&self.core) }
    async fn web_search(&self, ctx: &AgentCtx, query: SearchQuery) -> Result<SearchResults> { crate::search::web_search(&self.core, ctx, query).await }
    async fn web_fetch(&self, ctx: &AgentCtx, req: FetchRequest) -> Result<FetchedPage> { crate::search::web_fetch(&self.core, ctx, req).await }
    async fn load_summary(&self, ctx: &AgentCtx) -> Result<Option<StoredSummary>> { crate::compaction::load_summary(&self.core, ctx).await }
    async fn save_summary(&self, ctx: &AgentCtx, summary: StoredSummary) -> Result<()> { crate::compaction::save_summary(&self.core, ctx, summary).await }
    async fn record_stats(&self, ctx: &AgentCtx, delta: AgentStats) { crate::tuning::record_stats(&self.core, ctx, delta).await }

    async fn memory_search(
        &self,
        ctx: &AgentCtx,
        queries: Vec<String>,
        limit: u32,
        current: Option<MemoryId>,
    ) -> Result<MemorySearchResult> {
        let r = crate::memory::agent_search(&self.core, ctx, queries, limit, current).await.map_err(rpc)?;
        // C2: the Chordinator searches memory before it hands work over.
        self.core.note_memory_search(ctx.agent);
        Ok(r)
    }

    async fn memory_get(&self, ctx: &AgentCtx, id: MemoryId) -> Result<MemoryRecord> {
        crate::memory::agent_get(&self.core, ctx, id).await.map_err(rpc)
    }

    async fn memory_write(&self, ctx: &AgentCtx, record: NewMemory) -> Result<MemoryRecord> {
        crate::memory::agent_write(&self.core, ctx, record).await.map_err(rpc)
    }

    async fn memory_messages(&self, ctx: &AgentCtx, ids: Vec<MessageId>) -> Result<Vec<Message>> {
        crate::memory::agent_messages(&self.core, ctx, ids).await.map_err(rpc)
    }

    // ── media out (crate::media; docs/specs/skills.md section 11) ──

    fn media_enabled(&self) -> bool { true }

    // perception (docs/specs/capabilities.md section 5)

    async fn attachment_media(&self, ctx: &AgentCtx, attachment: &Attachment) -> Result<mlc_llm::MediaInput> {
        crate::perceive::service::attachment_media(&self.core, ctx, attachment).await
    }

    async fn prepare_media(&self, ctx: &AgentCtx, name: &str, data: Vec<u8>) -> Result<mlc_llm::MediaInput> {
        crate::perceive::service::prepare(&self.core, ctx, name, None, data).await
    }

    async fn perceive(&self, ctx: &AgentCtx, req: mlc_agent::PerceiveRequest) -> Result<mlc_agent::Perceived> {
        crate::perceive::service::perceive(&self.core, ctx, req).await
    }

    async fn attachment_by_handle(&self, ctx: &AgentCtx, handle: &str) -> Result<(Attachment, Vec<u8>)> {
        let (core, category, handle) = (self.core.clone(), ctx.category, handle.to_string());
        blocking(move || crate::attachments::by_handle(&core, category, &handle)).await.map_err(rpc)
    }

    async fn attachment_file(&self, ctx: &AgentCtx, attachment: &Attachment) -> Result<PathBuf> {
        let (core, category, agent, a) = (self.core.clone(), ctx.category, ctx.agent, attachment.clone());
        blocking(move || crate::attachments::materialize(&core, category, agent, &a)).await.map_err(rpc)
    }

    async fn read_dirs(&self, ctx: &AgentCtx) -> Vec<PathBuf> {
        let (core, category, agent) = (self.core.clone(), ctx.category, ctx.agent);
        match blocking(move || crate::attachments::ensure_inbox(&core, category, agent)).await {
            Ok(dir) => vec![dir],
            Err(e) => {
                tracing::warn!(agent = %ctx.agent, "the agent's inbox is not readable: {}", e.message);
                Vec::new()
            }
        }
    }

    async fn send_files(&self, ctx: &AgentCtx, req: SendFilesInput) -> Result<mlc_agent::ToolReply> { Ok(crate::send_files::send(&self.core, ctx, req).await) }
    async fn send_media(&self, ctx: &AgentCtx, req: SendMediaInput) -> Result<mlc_agent::ToolReply> { Ok(crate::media::send_media(&self.core, ctx, req).await) }
    async fn convert_media(&self, ctx: &AgentCtx, req: ConvertInput) -> Result<mlc_agent::ToolReply> { Ok(crate::media::convert_media(&self.core, ctx, req).await) }
    async fn remove_background(&self, ctx: &AgentCtx, req: RemoveBackgroundInput) -> Result<RemoveBackgroundReport> { crate::cutout_tool::remove_background(&self.core, ctx, req).await }
    async fn media_tools(&self) -> MediaTools { crate::media::media_tools().await }
    async fn store_media(&self, ctx: &AgentCtx, media: mlc_agent::GeneratedMedia) -> Result<Attachment> { crate::media::store_media(&self.core, ctx, media).await }

    // ── the Chordinator (crate::chordinator) ──

    async fn coordinator_prompt(&self, _ctx: &AgentCtx) -> String {
        let cfg = self.core.cfg.clone();
        blocking(move || Ok(crate::chordinator::role_prompt(&cfg))).await.unwrap_or_else(|_| mlc_agent::prompt::DEFAULT_COORDINATOR_PROMPT.to_string())
    }

    async fn coordinate(&self, ctx: &AgentCtx, action: mlc_agent::CoordinatorAction) -> Result<String> {
        crate::chordinator::coordinate(&self.core, ctx, action).await.map_err(|e| anyhow!(e))
    }

    // ── goals (docs/specs/autonomy.md §3.3; crate::watch) ──

    async fn stop_process(&self, ctx: &AgentCtx, pid: Option<u32>) -> Result<String> { crate::processes::stop(&self.core, ctx.agent, pid).await }

    async fn active_goal(&self, ctx: &AgentCtx) -> Option<String> { crate::watch::active_goal(&self.core, ctx.agent) }

    async fn goal_done(&self, ctx: &AgentCtx, evidence: &str) -> Result<String> { crate::watch::goal_done(&self.core, ctx, evidence).map_err(|e| anyhow!(e)) }

    // ── merges waiting for decisions (crate::merges) ──

    async fn pending_merges(&self, ctx: &AgentCtx) -> Result<Vec<PendingMerge>> {
        crate::merges::agent_merges(&self.core, ctx).await.map_err(rpc)
    }

    async fn show_version(&self, ctx: &AgentCtx, merge: &str, path: &str, candidate: CandidateRef) -> Result<VersionContents> {
        crate::merges::agent_show(&self.core, ctx, merge, path, candidate).await.map_err(rpc)
    }

    async fn resolve_conflict(&self, ctx: &AgentCtx, merge: &str, path: &str, pick: ConflictChoice, why: &str) -> Result<PendingMerge> {
        crate::merges::agent_resolve(&self.core, ctx, merge, path, pick, why).await.map_err(rpc)
    }

    async fn conflict_parts(&self, ctx: &AgentCtx, merge: &str, path: &str) -> Result<ConflictParts> {
        crate::merges::agent_parts(&self.core, ctx, merge, path).await.map_err(rpc)
    }

    async fn finish_merge(&self, ctx: &AgentCtx, merge: &str) -> Result<mlc_agent::FinishedMerge> {
        let (m, o) = crate::merges::agent_finish(&self.core, ctx, merge).await.map_err(rpc)?;
        let land_on = crate::landing::order(&self.core, ctx.agent).map(|o| o.into).filter(|into| m.from.as_ref() == Some(into));
        Ok(mlc_agent::FinishedMerge { head: o.head, waiting: o.pending, conflicts: o.conflicts, land_on })
    }

    // ── bringing branches in and landing (crate::landing) ──

    async fn bring_branch(&self, ctx: &AgentCtx, branch: &str) -> Result<mlc_agent::BroughtIn> { crate::landing::bring(&self.core, ctx, branch).await.map_err(rpc) }
    async fn plan_landing(&self, ctx: &AgentCtx, into: &str) -> Result<mlc_agent::LandingPlan> { crate::landing::plan(&self.core, ctx, into).await.map_err(rpc) }
    async fn land(&self, ctx: &AgentCtx, into: &str) -> Result<mlc_agent::Landed> { crate::landing::land(&self.core, ctx, into).await.map_err(rpc) }

    // usage (docs/specs/usage.md)

    async fn record_meter(&self, ctx: &AgentCtx, meter: mlc_protocol::usage::UsageMeter) { crate::usage::record_meter(&self.core, ctx.agent, meter).await }

    async fn limit_reached(&self, ctx: &AgentCtx, req: mlc_agent::HoldRequest) { crate::usage::limit_reached(&self.core, ctx.agent, req).await }

    async fn spend_check(&self, ctx: &AgentCtx) -> Option<String> { crate::usage::spend_check(&self.core, ctx.agent).await }
}

/// The agent's cargo target dir (`paths::target_dir` under this daemon's data dir).
fn agent_target_dir(core: &Core, ctx: &AgentCtx) -> PathBuf { core.cfg.target_dir(ctx.category, ctx.agent) }

/// The sandbox's private `$TMPDIR` for the agent's workdir (released when a
/// task finishes and when the agent goes offline).
pub(crate) fn sandbox_tmp(cfg: &crate::config::DaemonConfig, ctx: &AgentCtx) -> PathBuf {
    mlc_policy::sandbox::private_tmp(&mlc_policy::ExecRequest {
        workdir: ctx.workdir.clone(),
        state_dir: Some(cfg.sandbox_state_dir()),
        ..Default::default()
    })
}

/// sccache on the daemon's `PATH`, looked up once.
fn sccache() -> Option<&'static Path> {
    static SCCACHE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    SCCACHE.get_or_init(|| on_path("sccache")).as_deref()
}

/// A program on the daemon's `PATH`.
pub(crate) fn on_path(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(program))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Seconds an idle sccache server of an agent lives (sccache's default is 600).
const SCCACHE_IDLE_SECS: &str = "120";

/// `program` in the sandbox of an agent's commands, without a shell. The caller adds arguments and variables.
pub(crate) fn enclosed_program(request: &mlc_policy::ExecRequest, program: &Path) -> Result<tokio::process::Command> {
    #[cfg(target_os = "linux")]
    return Ok(mlc_policy::enclosed::program(request, program)?);
    #[cfg(not(target_os = "linux"))]
    {
        let mut c = tokio::process::Command::new(mlc_policy::sandbox::SANDBOX_EXEC);
        c.arg("-p").arg(mlc_policy::sandbox::profile(request)).arg(program);
        Ok(c)
    }
}

/// Start a program that runs for long, and what it said on stderr if it ended at once. The sandbox of Linux may give up while
/// it is built, when another program's socket goes away just then; `make` is then asked again (`mlc_jail::spawn`).
pub(crate) async fn start_enclosed(make: impl Fn() -> Result<tokio::process::Command>) -> Result<(tokio::process::Child, String)> {
    #[cfg(target_os = "linux")]
    return mlc_jail::spawn(make).await.map(|(child, said)| (child, String::from_utf8_lossy(&said).into_owned()));
    #[cfg(not(target_os = "linux"))]
    Ok((make()?.spawn()?, String::new()))
}

/// What mlcd sets for a command it runs, but for what the sandbox adds (`mlc_policy::sandbox::tool_env`), and the
/// folders of [`build_env`].
pub(crate) fn exec_env(core: &Core, ctx: &AgentCtx) -> (Vec<(String, String)>, Vec<PathBuf>) {
    let (mut env, dirs) = build_env(core, ctx);
    if core.cfg.sandbox {
        crate::languages::shared_env(core, ctx.agent, &mut env);
    }
    (env, dirs)
}

async fn create_dirs(dirs: &[PathBuf]) {
    for d in dirs {
        if let Err(e) = tokio::fs::create_dir_all(d).await {
            tracing::warn!("create {}: {e}", d.display());
        }
    }
}

/// Build environment of an agent command: its own cargo target dir (`crate::builds` packs it when nobody uses it) and,
/// when sccache is installed, a compiler cache shared by all tasks. With it the folders it writes to, which
/// [`create_dirs`] makes before a command runs.
fn build_env(core: &Core, ctx: &AgentCtx) -> (Vec<(String, String)>, Vec<PathBuf>) {
    let target = agent_target_dir(core, ctx);
    let mut env = vec![("CARGO_TARGET_DIR".to_string(), target.to_string_lossy().into_owned())];
    let mut dirs = vec![target];
    if crate::workflow::room::employs(core, ctx.agent) {
        env.push(crate::build_slots::jobs_env(core));
    }
    crate::languages::frugal_env(core, ctx.agent, &mut env);
    if let Some(sccache) = sccache() {
        // Same place `mlc_policy::sandbox::tool_env` points SCCACHE_DIR at.
        let dir = core.cfg.sandbox_state_dir().join("cache").join("sccache");
        env.push(("RUSTC_WRAPPER".into(), sccache.to_string_lossy().into_owned()));
        env.push(("SCCACHE_DIR".into(), dir.to_string_lossy().into_owned()));
        // One server per agent: a server runs inside the sandbox of the agent
        // that started it, so it could not write another agent's target dir.
        // It is attributed to (and released with) that agent.
        env.push(("SCCACHE_SERVER_PORT".into(), sccache_port(ctx.agent).to_string()));
        env.push(("SCCACHE_IDLE_TIMEOUT".into(), SCCACHE_IDLE_SECS.into()));
        dirs.push(dir);
    }
    (env, dirs)
}

/// A stable per-agent sccache server port in 20000..60000.
fn sccache_port(agent: AgentId) -> u16 {
    let h = fnv1a(agent.to_string().as_bytes());
    20_000 + (h % 40_000) as u16
}

/// FNV-1a (stable across runs, unlike `DefaultHasher`'s contract).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
}

/// A UI binary to stage must be a regular file inside the agent's workdir or
/// its cargo target dir (symlinks resolved), and not a credential location.
/// Returns the resolved path.
pub(crate) fn check_ui_binary(core: &Core, ctx: &AgentCtx, binary: &Path) -> Result<PathBuf> {
    use mlc_agent::fs::real_path;
    if !binary.is_absolute() {
        bail!("binary path must be absolute: {}", binary.display());
    }
    let real = real_path(binary);
    if core.is_secret(binary) || core.is_secret(&real) {
        bail!("{} is not allowed (credential location)", binary.display());
    }
    let inside = [ctx.workdir.clone(), agent_target_dir(core, ctx)].iter().any(|d| real.starts_with(real_path(d)));
    if !inside {
        bail!("{} is outside your workspace and your cargo target dir; build the UI there and pass that path", binary.display());
    }
    let md = std::fs::metadata(&real).with_context(|| format!("{}", binary.display()))?;
    if !md.is_file() {
        bail!("{} is not a file", binary.display());
    }
    {
        use std::os::unix::fs::PermissionsExt;
        if md.permissions().mode() & 0o111 == 0 {
            bail!("{} is not executable (is it the built UI binary?)", binary.display());
        }
    }
    Ok(real)
}

/// One request to sub-zero through mlcd's link (`Unavailable` when sub-zero
/// is not connected, e.g. in tests).
async fn sz_call(core: &Arc<Core>, req: SzRequest) -> RpcResult<SzResponse> {
    match crate::subzero::proxy(core, req).await? {
        Response::Subzero(r) => Ok(r),
        other => Err(RpcError::internal(format!("unexpected answer from the sub-zero proxy: {other:?}"))),
    }
}

/// Policy write check on the path the write would really land on: a lexical
/// Deny (credential location) always wins; otherwise the symlink-resolved
/// target decides (so a link inside the workdir pointing outside asks).
pub(crate) fn check_write_resolved(core: &Core, ctx: &AgentCtx, path: &Path) -> PolicyDecision {
    let cctx = command_ctx(ctx);
    if core.is_secret(path) {
        return PolicyDecision::Deny { reason: format!("write {} touches a credential location", path.display()) };
    }
    let lexical = core.policy.check_write(&cctx, path);
    if matches!(lexical, PolicyDecision::Deny { .. }) {
        return lexical;
    }
    // Asked in every mode: with "allow always" for the folder it is granted, and then the sandbox shows it too.
    if lexical == PolicyDecision::Allow && on_closed_drive(core, ctx, path) {
        let dir = path.parent().unwrap_or(path);
        return PolicyDecision::Ask { reason: format!("{} is on {CLOSED_DRIVE}", path.display()), signature: format!("write {}", dir.display()) };
    }
    let real = mlc_agent::fs::real_path(path);
    if real == path { lexical } else { core.policy.check_write(&cctx, &real) }
}

/// Channels of a category, with forum threads.
pub(crate) fn list_channels(core: &Core, category: CategoryId) -> RpcResult<Vec<ChannelListing>> {
    let mut out = Vec::new();
    for channel in core.store.list_channels(category)? {
        let threads = if channel.kind == ChannelKind::Forum { core.store.list_threads(channel.id)? } else { Vec::new() };
        out.push(ChannelListing { channel, threads });
    }
    Ok(out)
}
