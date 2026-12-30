//! Request dispatch: one `Request` → one `Response`.

use crate::authorize::authorize_tool;
use crate::backends::{self, API_KEY_SETTING_PREFIX, CUSTOM_PROVIDERS_SETTING};
use crate::core::{Core, RpcResult, blocking, index_err, vcs_err};
use crate::env::DaemonEnv;
use crate::ops;
use mlc_agent::{AgentCtx, agent_tool_defs_for};
use mlc_auth::AuthError;
use mlc_policy::CommandCtx;
use mlc_protocol::*;
use mlc_vcs::MAIN_BRANCH;
use std::sync::Arc;

// A person's own commit (status and commit); a path attribute because `lib.rs` is not this package's to edit.
#[path = "vcs_human.rs"]
pub(crate) mod vcs_human;

fn auth_err(e: AuthError) -> RpcError {
    let code = match &e {
        AuthError::NotConfigured(_) | AuthError::NoOAuth { .. } | AuthError::Config(_) => ErrorCode::BadRequest,
        AuthError::NotSignedIn(_) | AuthError::Unauthorized(_) => ErrorCode::Unauthorized,
        AuthError::Transport(_) | AuthError::Timeout => ErrorCode::Unavailable,
        _ => ErrorCode::Internal,
    };
    RpcError::new(code, e.to_string())
}

/// Handle one request. `Hello`, `Subscribe`, `Unsubscribe` and `Shutdown`
/// are connection-level and are answered by the server before reaching here;
/// they are accepted here too (for in-process callers).
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    Ok(match req {
        // ── skills, plans and media (docs/specs/skills.md): D1a and D1b replace this arm with `crate::skills::handle` ──
        req @ (Request::SkillList { .. }
        | Request::SkillShow { .. }
        | Request::SkillInstall { .. }
        | Request::SkillLoad { .. }
        | Request::SkillOverride { .. }
        | Request::SkillRemove { .. }
        | Request::SkillCommands { .. }
        | Request::ListDecisions { .. }
        | Request::AnswerDecision { .. }) => return crate::skills::handle(core, req).await,
        Request::MediaTools => Response::MediaTools(crate::media::media_tools().await),
        // ── autonomy (docs/specs/autonomy.md): watches, goals and nudges; blocked commands; approval timeouts ──
        req @ (Request::WatchAdd { .. }
        | Request::WatchList { .. }
        | Request::WatchRemove { .. }
        | Request::WatchPause { .. }
        | Request::WatchResume { .. }
        | Request::GoalSet { .. }
        | Request::GoalClear { .. }
        | Request::NudgeSet { .. }
        | Request::NudgeOff { .. }) => return crate::watch::handle(core, req).await,
        req @ (Request::GetPolicy | Request::SetBlocks { .. } | Request::ListApprovals | Request::AddApproval { .. } | Request::RevokeApproval { .. }) => {
            return crate::policy_edit::handle(core, req).await;
        }
        req @ Request::WaitForMe { .. } => return crate::approvals::handle(core, req).await,
        // ── usage (docs/specs/usage.md §5) ──
        req @ (Request::UsageStatus { .. }
        | Request::RefreshUsage { .. }
        | Request::ResumeHold { .. }
        | Request::CancelHold { .. }
        | Request::SetSpendCap { .. }
        | Request::SetPauseOnWarning { .. }) => return crate::usage::handle(core, req).await,
        // ── capabilities per model (docs/specs/capabilities.md §7) ──
        Request::HarnessServices => Response::HarnessServices(crate::capabilities::services(core).await),
        Request::ResolveCapabilities { provider, model, agent } => Response::Capabilities(crate::capabilities::resolve_request(core, provider, model, agent).await?),
        // ── memory (docs/specs/memory-retrieval.md) ──
        req @ (Request::MemorySearch { .. }
        | Request::MemoryGet { .. }
        | Request::MemoryWrite { .. }
        | Request::MemoryReview { .. }
        | Request::MemorySeedAliases { .. }
        | Request::MemorySeen { .. }) => return crate::memory::handle(core, req).await,
        Request::Hello { client, build, .. } => {
            // Only logged (debug): a client is never refused for its build (docs/specs/updates.md §3.4).
            crate::hello::note_client(&client, build.as_ref());
            Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: crate::DAEMON_VERSION.into(),
                build: Some(crate::hello::build_info()),
            }
        }
        // ── restarts and updates (docs/specs/updates.md §7.3, §8) ──
        Request::Quiesce { deadline_ms } => return crate::quiesce::quiesce(core, deadline_ms).await,
        Request::Resume => {
            crate::quiesce::resume(core);
            crate::workflow::poke(core);
            Response::Ok
        }
        req @ (Request::UpdateStatus
        | Request::UpdateCheck
        | Request::UpdateDownload
        | Request::UpdateApply { .. }
        | Request::UpdateRollback
        | Request::UpdateCancel) => return crate::updates::handle(core, req).await,
        // ── providers, keys, the catalog (docs/specs/providers.md) ──
        req @ (Request::ListProviders { .. }
        | Request::SetKey { .. }
        | Request::RemoveKey { .. }
        | Request::UseKey { .. }
        | Request::TestKey { .. }
        | Request::SetProviderConfig { .. }
        | Request::ImportDetectedKeys { .. }
        | Request::UseDetectedKey { .. }) => return crate::providers::handle(core, req).await,
        Request::EnableProviderApi { provider } => return crate::google::enable_api(core, provider).await,
        // ── disk space ──
        req @ (Request::Storage { .. } | Request::StorageDetail { .. } | Request::PlanCleaning { .. } | Request::CleanStorage { .. }) => {
            return crate::storage::handle(core, req).await;
        }
        Request::RefreshCatalog => return crate::catalog::refresh(core).await,
        // ── letting agents go, summary on request ──
        req @ (Request::FireAgent { .. } | Request::RehireAgent { .. }) => return crate::fire::handle(core, req).await,
        Request::SummarizeAgent { agent } => return crate::compaction::compact_now(core, agent).await,
        // ── workflows: phases of focused tasks ──
        req @ (Request::StartWorkflow { .. } | Request::ListWorkflows { .. } | Request::SteerWorkflow { .. } | Request::CancelWorkflow { .. }) => return crate::workflow::handle(core, req).await,
        Request::Subscribe { .. } | Request::Unsubscribe { .. } => Response::Ok,
        Request::Shutdown => {
            core.request_shutdown();
            Response::Ok
        }

        // ── sub-zero proxy ──
        Request::Subzero { request } => return crate::subzero::proxy(core, request).await,

        // ── categories ──
        Request::ListCategories => Response::Categories(core.store.list_categories()?),
        Request::CreateCategory { name, root } => {
            let c = core.clone();
            Response::Category(detached(async move {
                let cat = ops::create_category(&c, &name, root).await?;
                // C2: every project has its @chordinator.
                crate::chordinator::welcome(&c, &cat).await;
                Ok(cat)
            })
            .await?)
        }
        Request::RenameCategory { id, name } => {
            let name = name.trim();
            if name.is_empty() {
                return Err(RpcError::bad_request("category name is empty"));
            }
            let cat = core.store.rename_category(id, name)?;
            core.publish(Event::CategoryUpserted(cat.clone()));
            Response::Category(cat)
        }
        Request::DeleteCategory { id } => {
            let c = core.clone();
            detached(async move { ops::delete_category(&c, id).await }).await?;
            Response::Ok
        }

        // ── channels ──
        Request::ListChannels { category } => {
            core.category(category)?;
            Response::Channels(core.store.list_channels(category)?)
        }
        Request::CreateChannel { category, name, kind, topic } => {
            Response::Channel(ops::create_channel(core, category, &name, kind, topic)?)
        }
        Request::RenameChannel { id, name } => {
            let name = name.trim().trim_start_matches('#').trim();
            if name.is_empty() {
                return Err(RpcError::bad_request("channel name is empty"));
            }
            let category = core.channel(id)?.category;
            ops::ensure_channel_name_free(core, category, name, Some(id))?;
            let ch = core.store.rename_channel(id, name)?;
            core.publish(Event::ChannelUpserted(ch.clone()));
            Response::Channel(ch)
        }
        Request::SetChannelIcon { id, icon, color } => {
            use mlc_protocol::appearance::{check_color, check_icon};
            // Not found before not a text channel before an unknown name: the first thing wrong is
            // the one worth saying.
            if core.channel(id)?.kind != ChannelKind::Text {
                return Err(RpcError::bad_request("only text channels can have their icon changed: a forum keeps its own"));
            }
            // Only the parts that were sent are checked; a part left out keeps what is stored.
            let icon = icon.map(|name| check_icon(name.as_deref())).transpose().map_err(RpcError::bad_request)?;
            let color = color.map(|name| check_color(name.as_deref())).transpose().map_err(RpcError::bad_request)?;
            let ch = core.store.set_channel_icon(id, icon.as_ref().map(|n| n.as_deref()), color.as_ref().map(|n| n.as_deref()))?;
            core.publish(Event::ChannelUpserted(ch.clone()));
            Response::Channel(ch)
        }
        Request::DeleteChannel { id } => {
            let c = core.clone();
            detached(async move { ops::delete_channel(&c, id).await }).await?;
            Response::Ok
        }
        Request::ListThreads { forum } => {
            core.channel(forum)?;
            Response::Threads(core.store.list_threads(forum)?)
        }
        Request::CreateThread { forum, title, tags } => Response::Thread(ops::create_thread(core, forum, &title, tags)?),

        // ── messages ──
        Request::History { room, before, limit } => {
            core.room_category(room)?;
            let limit = if limit == 0 { 100 } else { limit.min(1000) };
            Response::Messages(core.history(room, before, limit)?)
        }
        Request::RoomPage { room, before, limit } => {
            core.room_category(room)?;
            let limit = if limit == 0 { 100 } else { limit.min(1000) };
            Response::RoomPage(core.room_page(room, before, limit)?)
        }
        Request::SendMessage { room, text } => Response::Message(core.send_human_message(room, &text)?),
        Request::CancelMessage { id } => {
            let rts: Vec<_> = core.agents.read().values().cloned().collect();
            if let Some(rt) = rts.iter().find(|rt| rt.handle.current_message() == Some(id)) {
                rt.handle.cancel();
                return Ok(Response::Ok);
            }
            let msg = match core.live_message(id) {
                Some(m) => m,
                None => core.store.get_message(id)?.ok_or_else(|| RpcError::not_found(format!("message {id}")))?,
            };
            if msg.status == MessageStatus::Streaming
                && let Author::Agent(a) = msg.author
                && let Some(rt) = core.agent_rt(a)
            {
                rt.handle.cancel();
            }
            Response::Ok
        }

        // ── agents ──
        Request::ListAgents { category } => Response::Agents(core.list_agents(category)?),
        Request::SpawnAgent { category, spec, placement, initial_prompt } => {
            let c = core.clone();
            Response::Agent(detached(async move { c.spawn_agent(category, spec, placement, initial_prompt).await }).await?)
        }
        Request::StopAgent { id } => {
            // C1: StopAgent = AgentOff confirmed (crate::lifecycle).
            match core.agent_off(&AgentRef::Id { id }, true).await?.outcome {
                SwitchOutcome::Refused { reason } => return Err(RpcError::new(ErrorCode::Conflict, reason)),
                _ => Response::Ok,
            }
        }
        Request::SetPermissionMode { agent, mode } => {
            let info = core.store.update_agent(agent, |a| a.spec.permission_mode = mode)?;
            match core.agent_rt(agent).filter(|rt| rt.handle.is_alive()) {
                // The actor emits AgentUpserted with the new mode.
                Some(rt) => {
                    rt.handle.set_mode(mode);
                }
                None => core.publish(Event::AgentUpserted(info)),
            }
            Response::Ok
        }

        // ── permissions ──
        Request::ListPermissions { category } => Response::Permissions(core.store.list_pending_permissions(category)?),
        Request::ResolvePermission { id, allow, scope, reason } => {
            let resolution = if allow { PermissionResolution::Allowed { scope } } else { PermissionResolution::Denied { reason } };
            core.resolve_permission(id, resolution)?;
            Response::Ok
        }
        Request::CheckCommand { category, command } => {
            let cat = core.category(category)?;
            let ctx = CommandCtx::new(AgentId::nil(), category, cat.root, PermissionMode::WorkspaceWrite);
            Response::Decision(core.policy.check_command(&ctx, &command))
        }

        // ── tools (MCP bridge) ──
        Request::ListTools { agent } => {
            let info = core.agent_info(agent)?;
            let env = DaemonEnv::new(core.clone());
            let mut tools = agent_tool_defs_for(&*env, &AgentCtx::from_info(&info), info.spec.provider == ProviderId::ClaudeCode);
            // Native wins (capabilities §8): a tool the model or its backend does itself is not offered twice.
            let suppressed = crate::capabilities::suppressed(core, &info).await;
            tools.retain(|d| !suppressed.iter().any(|s| s.tool == d.name));
            Response::Tools(tools)
        }
        Request::InvokeTool { agent, name, input } => {
            let info = core.agent_info(agent)?;
            if core.effective_state(&info).lifecycle() == Lifecycle::Offline {
                return Err(RpcError::new(ErrorCode::Conflict, format!("{} is offline; its tools are available once it is online again", info.spec.name)));
            }
            // Only the tools offered to the agent (`ListTools`): Claude Code
            // agents get the external set, not `bash`/`write_file` & co, which
            // would bypass Claude Code's own permission flow.
            let env = DaemonEnv::new(core.clone());
            let ctx = AgentCtx::from_info(&info);
            let offered = agent_tool_defs_for(&*env, &ctx, info.spec.provider == ProviderId::ClaudeCode);
            if !offered.iter().any(|d| d.name == name) {
                return Err(RpcError::new(ErrorCode::PermissionDenied, format!("tool `{name}` is not available to this agent")));
            }
            if let Some(why) = crate::capabilities::refusal(core, &info, &name).await {
                return Err(RpcError::new(ErrorCode::PermissionDenied, why));
            }
            // Files and cards a tool produced are posted here: no writer of mlc-agent owns a Claude Code message.
            let done = crate::core::as_call(&name, &input, async {
                let inv = mlc_agent::invoke_tool_full(&*env, &ctx, &name, input.clone()).await;
                crate::media::finish_invocation(core, &ctx, inv)
            });
            Response::ToolOutput(done.await)
        }
        Request::AuthorizeTool { agent, name, input } => authorize_tool(core, agent, &name, input).await?,

        // ── MCP servers ──
        Request::McpServers => Response::McpServers(core.mcp.status()),
        Request::McpAdd { server } => Response::McpServers(crate::mcp_servers::add(core, server).await?),
        Request::McpRemove { name } => Response::McpServers(crate::mcp_servers::remove(core, &name)?),
        Request::McpSet { name, enabled, trust } => Response::McpServers(crate::mcp_servers::set(core, &name, enabled, trust).await?),
        Request::McpRestart { name } => Response::McpServers(crate::mcp_servers::restart(core, &name).await?),

        // ── code index ──
        Request::SearchSymbols { category, query, limit } => {
            let rt = core.cat_rt(category)?;
            Response::Symbols(rt.index()?.search_symbols(&query, limit as usize))
        }
        Request::Grep { category, pattern, limit } => {
            let rt = core.cat_rt(category)?;
            Response::GrepHits(blocking(move || rt.index()?.grep(&pattern, limit as usize).map_err(index_err)).await?)
        }
        Request::RepoMap { category, budget_tokens, focus } => {
            let rt = core.cat_rt(category)?;
            let budget = if budget_tokens == 0 { 2000 } else { budget_tokens };
            let m = blocking(move || Ok(rt.index()?.repo_map(budget, focus.as_deref()))).await?;
            Response::RepoMap { text: m.text, tokens: m.tokens }
        }
        Request::IndexStats { category } => Response::IndexStats(core.cat_rt(category)?.index()?.stats()),
        Request::Reindex { category } => {
            let rt = core.cat_rt(category)?;
            let stats = rt.index()?.refresh_async().await.map_err(index_err)?;
            core.publish(Event::IndexUpdated { category, stats: stats.clone() });
            Response::IndexStats(stats)
        }

        // ── VCS ──
        Request::Branches { category } => {
            let rt = core.cat_rt(category)?;
            Response::Branches(blocking(move || Ok(rt.repo.branches())).await?)
        }
        Request::Log { category, branch, limit } => {
            let rt = core.cat_rt(category)?;
            let branch = branch.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
            Response::Log(blocking(move || rt.repo.log(&branch, limit as usize).map_err(vcs_err)).await?)
        }
        Request::Diff { category, changeset } => {
            let rt = core.cat_rt(category)?;
            Response::Diff(blocking(move || rt.repo.diff(&changeset).map_err(vcs_err)).await?)
        }
        Request::Merge { category, branch, into } => return crate::merges::merge(core, category, branch, into).await,
        Request::ImportT3 { source, path_map, create_projects, only, dry_run } => {
            let c = core.clone();
            let opts = crate::import_t3::Opts { source, path_map, create_projects, only, dry_run };
            Response::T3Imported(detached(async move { crate::import_t3::run(&c, opts).await }).await?)
        }
        Request::ExportGit { category, branch } => {
            let cat = core.category(category)?;
            let rt = core.cat_rt(category)?;
            let branch = branch.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
            let git_ref = format!("refs/heads/malachite/{branch}");
            let sha = blocking(move || rt.repo.export_git(&branch, &cat.root).map_err(vcs_err)).await?;
            tracing::info!("exported category {category} to git commit {sha}");
            Response::Exported { sha, git_ref }
        }

        Request::SyncGit { category, follow } => {
            let c = core.clone();
            return detached(async move { crate::git_sync::handle(&c, category, follow).await }).await;
        }

        // A hub (crate::remote, docs/specs/remotes.md).
        Request::HubLogin { url, token } => {
            crate::remote::login(core, &url, &token)?;
            Response::Ok
        }
        Request::CloneCategory { url, root } => Response::Category(crate::remote::clone(core, &url, root).await?),
        Request::Remote { category, url } => Response::Remote(crate::remote::remote(core, category, url).await?),
        Request::Push { category, branch, changeset, force, signature } => return crate::remote::push(core, category, branch, changeset, force, signature).await,
        Request::Pull { category, branch, force } => return crate::remote::pull(core, category, branch, force).await,

        // Recovery, expressed as intent (docs/VCS_GC_PLAN.md §3.1). Storage
        // upkeep itself is automatic and has no request (`crate::gc`).
        Request::VcsUndo { category, branch } => {
            let branch = branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
            Response::Undone { head: ops::undo(core, category, &branch, None).await? }
        }
        Request::UndoChange { category, branch, change } => {
            let branch = branch.map(|b| b.trim().to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
            Response::Undone { head: ops::undo(core, category, &branch, Some(change)).await? }
        }
        Request::DeletedBranches { category } => {
            let rt = core.cat_rt(category)?;
            Response::DeletedBranches(blocking(move || rt.repo.deleted_branches().map_err(vcs_err)).await?)
        }
        Request::RecoverBranch { category, name } => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(RpcError::bad_request("branch name is empty"));
            }
            let rt = core.cat_rt(category)?;
            Response::BranchRecovered(blocking(move || rt.repo.recover_branch(&name).map_err(vcs_err)).await?)
        }

        // A person commits what they changed in the project folder (docs in `vcs_human.rs`).
        req @ (Request::VcsStatus { .. } | Request::VcsCommit { .. }) => return vcs_human::handle(core, req).await,

        // ── auth / models ──
        Request::AuthStatus => Response::AuthStatus(backends::auth_status(core)),
        Request::Login { provider } => login(core, provider).await?,
        Request::SetApiKey { provider, key } => {
            let status = core.auth.set_api_key(&provider, key.trim()).map_err(auth_err)?;
            core.publish(Event::AuthChanged(status));
            Response::Ok
        }
        Request::Logout { provider } => {
            if !core.auth.providers().contains(&provider) {
                return Err(RpcError::bad_request(format!("{provider} has no Malachite-managed sign-in")));
            }
            let status = core.auth.logout(&provider).map_err(auth_err)?;
            core.publish(Event::AuthChanged(status));
            Response::Ok
        }
        Request::ListModels { provider } => Response::Models(backends::list_models(core, provider).await),

        // ── settings ──
        Request::GetSetting { key } => {
            if key.starts_with(API_KEY_SETTING_PREFIX) {
                // Secrets are write-only.
                Response::Setting(None)
            } else {
                Response::Setting(core.store.get_setting(&key)?)
            }
        }
        Request::SetSetting { key, value } => {
            if let Some(p) = key.strip_prefix(API_KEY_SETTING_PREFIX) {
                let provider: ProviderId = p.parse().map_err(RpcError::bad_request)?;
                let k = value.as_str().unwrap_or("");
                let status = core.auth.set_api_key(&provider, k).map_err(auth_err)?;
                core.publish(Event::AuthChanged(status));
            } else {
                // C1: the online cap must be a whole number of at least 1.
                if key == lifecycle::MAX_ONLINE_SETTING && value.as_u64().is_none_or(|n| n < 1) {
                    return Err(RpcError::bad_request(format!("{} must be a whole number of at least 1", lifecycle::MAX_ONLINE_SETTING)));
                }
                // Capabilities §6: a helper or PDF setting that would not be read as meant.
                crate::capabilities::check_setting(core, &key, &value).await.map_err(RpcError::bad_request)?;
                // Autonomy §5.1, §5.6: approval timeouts, the detach wait and plan pre-approval.
                crate::approvals::check_setting(&key, &value).map_err(RpcError::bad_request)?;
                // pragma.md §2: the workers' model and how many run at once.
                mlc_protocol::pragma::check_setting(&key, &value).map_err(RpcError::bad_request)?;
                mlc_protocol::storage::check_setting(&key, &value).map_err(RpcError::bad_request)?;
                // gemini.md §5: the Google sign-in's project and locations.
                crate::google::check_setting(&key, &value).map_err(RpcError::bad_request)?;
                // build-store.md: how much space builds may take.
                mlc_protocol::buildstore::check_setting(&key, &value).map_err(RpcError::bad_request)?;
                core.store.set_setting(&key, &value)?;
                crate::approvals::setting_changed(core, &key);
                crate::storage::setting_changed(core, &key);
                // A base URL set through the generic request must take effect like the dedicated one does:
                // backends hold the URL they were built with.
                if key == CUSTOM_PROVIDERS_SETTING || (key.starts_with("providers.") && key.ends_with(".base_url")) {
                    backends::reload_backends(core);
                }
                if crate::google::is_setting(&key) {
                    // The project decides whether the sign-in is complete; the row's state changes with it.
                    crate::providers::changed(core, &crate::google::provider()).await;
                }
                if key == lifecycle::MAX_ONLINE_SETTING {
                    core.apply_online_cap().await;
                }
                if key == lifecycle::MAX_ONLINE_SETTING || key.starts_with("agents.pragma.") || key.starts_with("agents.spawn.") {
                    // A running workflow may start more workers now (pragma.md §4.4).
                    crate::workflow::poke(core);
                }
                if key.starts_with(mlc_protocol::buildstore::SETTINGS_PREFIX) {
                    core.builds.look_again();
                }
                if key.starts_with("updates.") {
                    // The update status embeds these settings: an open Updates page must see the change.
                    crate::updates::publish(core);
                }
                core.publish(Event::SettingChanged { key });
            }
            Response::Ok
        }

        // ── merge decisions (crate::merges, docs/VCS_FINGERPRINT_PLAN.md §6) ──
        req @ (Request::PendingMerges { .. }
        | Request::Conflicts { .. }
        | Request::ResolveFile { .. }
        | Request::ShowVersion { .. }
        | Request::FinishMerge { .. }
        | Request::AbortMerge { .. }
        | Request::ConflictParts { .. }
        | Request::VersionText { .. }
        | Request::MergeResult { .. }
        | Request::MergeableBranches { .. }
        | Request::SettleMerge { .. }) => return crate::merges::handle(core, req).await,

        // ── agentic UI (docs/specs/agentic-ui.md); each line replaces its stub ──
        // C1: agent lifecycle (crate::lifecycle).
        Request::AgentOn { agent, deliver } => Response::AgentSwitched(core.agent_on(&agent, deliver).await?),
        Request::AgentOff { agent, confirm_busy } => Response::AgentSwitched(core.agent_off(&agent, confirm_busy).await?),
        Request::AgentStatus { category } => Response::AgentStatuses(core.agent_status(category)?),
        // C2: mentions and the routing rule (crate::routing).
        Request::PostMessage { room, text, attachments } => {
            // Checked against their stored hash (synchronous file reads).
            let parts = if attachments.is_empty() {
                Vec::new()
            } else {
                let c = core.clone();
                blocking(move || crate::attachments::resolve(&c, &attachments)).await?
            };
            Response::Posted(core.post_human(room, &text, parts, false)?)
        }
        // C4: attachments (crate::attachments).
        req @ (Request::AddAttachment { .. } | Request::ReadAttachment { .. }) => return crate::attachments::handle(core, req).await,
        // GUI port: room and agent management (crate::manage).
        req @ (Request::RenameThread { .. }
        | Request::DeleteThread { .. }
        | Request::DeleteMessage { .. }
        | Request::ClearRoom { .. }
        | Request::UpdateAgent { .. }
        | Request::RemoveAgent { .. }) => return crate::manage::handle(core, req).await,
        // Builds on the disk (crate::builds, docs/specs/build-store.md).
        Request::Builds(req) => return crate::builds::handle(core, req).await,
        Request::Languages(req) => return crate::languages::handle(core, req).await,
        // GUI port: forks (crate::fork) and read-only project files (crate::files).
        req @ Request::ForkRoom { .. } => return crate::fork::handle(core, req).await,
        req @ (Request::ListFiles { .. } | Request::ReadFile { .. } | Request::Outline { .. }) => return crate::files::handle(core, req).await,
    })
}

async fn login(core: &Arc<Core>, provider: ProviderId) -> RpcResult<Response> {
    if provider == ProviderId::ClaudeCode {
        return Err(RpcError::bad_request("Claude Code uses your own `claude` login: run `claude` in a terminal to sign in"));
    }
    if provider.is_grok_cli() {
        return Err(RpcError::bad_request("Grok uses your own `grok login`: run it in a terminal to sign in"));
    }
    if !core.auth.providers().contains(&provider) {
        return Err(RpcError::bad_request(format!("{provider} has no sign-in")));
    }
    let pending = core.auth.login(&provider).await.map_err(auth_err)?;
    let url = pending.url.clone();
    let core2 = core.clone();
    tokio::spawn(async move {
        let status = match pending.fut.await {
            Ok(s) => s,
            Err(AuthError::Cancelled) => core2.auth.status_of(&provider),
            Err(e) => {
                tracing::warn!("login to {provider} failed: {e}");
                AuthStatus { provider: provider.clone(), state: AuthState::Error { message: e.to_string() } }
            }
        };
        core2.publish(Event::AuthChanged(status));
    });
    Ok(Response::AuthUrl { url })
}

/// Run a lifecycle mutation in its own task: if the requesting client
/// disconnects (its request tasks are aborted) the mutation still runs to
/// completion or rolls back, instead of stopping halfway.
pub(crate) async fn detached<T: Send + 'static>(fut: impl std::future::Future<Output = RpcResult<T>> + Send + 'static) -> RpcResult<T> {
    tokio::spawn(fut).await.map_err(|e| RpcError::internal(format!("request task failed: {e}")))?
}
