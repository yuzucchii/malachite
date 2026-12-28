//! The built-in `@chordinator` (docs/specs/agentic-ui.md, Part 2; owner
//! decision 2: one per project).
//!
//! * **Always present.** On boot and when a project is created, every
//!   category without one gets an agent named `chordinator` in its own
//!   `#chordinator` channel, read-only, on the default provider
//!   ([`default_provider`]). One that is offline or in error is brought back.
//!   It can't be turned off (`crate::lifecycle`), its channel can't be
//!   deleted (`crate::ops::delete_channel`), and it is not counted by the
//!   online cap. People can't spawn another agent with that name.
//! * **Recognised by a record, not only its name.** The id of the agent mlcd
//!   created is kept in the setting `agents.chordinator_of.<category>`. An
//!   agent that is called `chordinator` without being that one (a user agent
//!   from before the name was reserved) is renamed aside (`chordinator-2`,
//!   with a notice in its room) and keeps working as a normal agent, so the
//!   name, which mentions and the coordinator tools go by, stays unique.
//! * **Editable config, kept current.** `$MLC_HOME/agents/chordinator.md`
//!   (its role prompt) and `$MLC_HOME/routing.toml` (the rule for messages
//!   that name no agent, `crate::routing`) are written with their defaults if
//!   missing, and on every start synced with the release's defaults
//!   (`mlc_release::managed`): a copy the user never edited follows the new
//!   default, edits are merged when that is clean, and otherwise the user's
//!   file is kept and the new default is written as `<file>.new`. The prompt
//!   is read when its session starts (each turn for the chat loop).
//! * **What it can do** ([`coordinate`], the `mlc-agent` coordinator tools):
//!   `agent_status` (live state), `agent_on`, `assign_task` (hand-off with
//!   memory ids), `schedule_add|list|remove` (sub-zero, through mlcd's link).
//! * **No double dispatch.** `assign_task` is refused for an agent the
//!   message being answered already reached (`crate::routing::Dispatched`).
//! * **Memory before delegating.** `assign_task` is refused until the
//!   Chordinator has called `memory_search` in the same turn; the memory ids it
//!   passes must be records it may read. The worker gets them in
//!   `mentioned_by.memory`.
//! * **No pre-scan.** Nothing here reads project files, the code index or
//!   embeddings, and the Chordinator gets no repo map: it acts on the message,
//!   the agent list and what it asks memory for.

use crate::agents::text_message;
use crate::config::DaemonConfig;
use crate::core::{Core, RpcResult};
use crate::lifecycle::is_builtin;
use crate::routing::at_name;
use mlc_agent::{AgentCtx, CoordinatorAction};
use mlc_protocol::lifecycle::{CHORDINATOR, DEFAULT_PROVIDER_SETTING};
use mlc_protocol::mention::{MentionRole, MentionedAgent};
use mlc_protocol::routing::{DEFAULT_OPENERS, DEFAULT_VERBS};
use mlc_protocol::schedule::{NewSchedule, ScheduleId, ScheduleTarget};
use mlc_protocol::subzero::{SzRequest, SzResponse};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `$MLC_HOME/agents/chordinator.md` of this daemon.
pub(crate) fn prompt_file(cfg: &DaemonConfig) -> PathBuf { cfg.data_dir.join("agents").join("chordinator.md") }

/// The default `routing.toml`: the rule spelled out, the built-in request
/// lists shown (commented) so people can see and edit them.
pub(crate) fn default_routing_toml() -> String {
    let list = |v: &[&str]| v.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(", ");
    format!(
        r##"# Where a message that names no agent goes (it is read on every message, so edits apply at once).
# Malachite keeps this file up to date: your edits are merged with a new default, and when
# they cannot be merged yours stays untouched and the new default is left beside it as
# routing.toml.new.
#
#   1. its channel has a default agent below -> that agent
#   2. agents live in the room                -> them
#   3. it looks like a request                -> the project's @chordinator
#   4. anything else stays chat
#
# A default agent per channel (`project` is optional: any project when left out):
#
# [[default_agent]]
# project = "my-project"
# channel = "#build"
# agent = "builder"

[requests]
# false: requests that name no agent stay chat.
to_chordinator = true
# A message is a request when its first word is one of `verbs` or it starts with one
# of `openers`. Uncomment a line to replace the built-in list.
# verbs = [{verbs}]
# openers = [{openers}]
"##,
        verbs = list(DEFAULT_VERBS),
        openers = list(DEFAULT_OPENERS),
    )
}

/// Keep one default file current (docs/specs/updates.md §11.1): written when missing, replaced when the user
/// never edited it, merged with their edits when that is clean, and otherwise left alone with the new default
/// next to it as `<file>.new`, so an update never silently lags and never overwrites an edit.
fn sync_default(cfg: &DaemonConfig, rel_name: &str, path: &Path, contents: &str) {
    use mlc_release::managed::{Managed, ManagedOutcome};
    match Managed::new(&cfg.data_dir).sync_file(rel_name, path, contents.as_bytes()) {
        Ok(ManagedOutcome::Installed) => tracing::info!("wrote the default {}", path.display()),
        Ok(ManagedOutcome::Updated) => tracing::info!("updated {} to the new default (it had no edits)", path.display()),
        Ok(ManagedOutcome::Merged) => tracing::info!("merged the new default into {} (your edits are kept)", path.display()),
        Ok(ManagedOutcome::Unchanged) => {}
        Ok(ManagedOutcome::Conflict { new_path }) => {
            tracing::warn!("{} has your edits and the default changed: yours is untouched, the new default is {}", path.display(), new_path.display());
        }
        Err(e) => tracing::warn!("sync the default {}: {e}", path.display()),
    }
}

/// Write the default `routing.toml` and `agents/chordinator.md`, and keep them current across releases
/// (see [`sync_default`]).
pub(crate) fn write_defaults(cfg: &DaemonConfig) {
    sync_default(cfg, "routing.toml", &crate::routing::routing_file_in(cfg), &default_routing_toml());
    sync_default(cfg, "agents/chordinator.md", &prompt_file(cfg), &format!("{}\n", mlc_agent::prompt::DEFAULT_COORDINATOR_PROMPT));
}

/// The Chordinator's role prompt: the file, or the built-in text if it is
/// missing, empty or unreadable.
pub(crate) fn role_prompt(cfg: &DaemonConfig) -> String {
    let path = prompt_file(cfg);
    match std::fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => s,
        Ok(_) => mlc_agent::prompt::DEFAULT_COORDINATOR_PROMPT.to_string(),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("read {}: {e}; using the built-in prompt", path.display());
            }
            mlc_agent::prompt::DEFAULT_COORDINATOR_PROMPT.to_string()
        }
    }
}

/// The setting `agents.default_provider`, if set to an available provider.
fn provider_setting(core: &Core) -> Option<ProviderId> {
    let v = core.store.get_setting(DEFAULT_PROVIDER_SETTING).ok().flatten()?;
    let p: ProviderId = match v.as_str().map(str::parse) {
        Some(Ok(p)) => p,
        _ => {
            tracing::warn!("setting {DEFAULT_PROVIDER_SETTING} is not a provider name: {v}");
            return None;
        }
    };
    if core.backend(&p).is_none() {
        tracing::warn!("setting {DEFAULT_PROVIDER_SETTING}: provider {p} is not available");
        return None;
    }
    Some(p)
}

/// Provider for built-in agents: the `agents.default_provider` setting, else
/// the first provider the user is signed in to, else Claude Code when `claude`
/// is installed, else `custom:mock`.
pub(crate) fn default_provider(core: &Core) -> ProviderId {
    if let Some(p) = provider_setting(core) {
        return p;
    }
    // Order: a sign-in or a key of the built-in providers, the claude CLI, and only then a provider that is used through
    // an API key found in the environment or a shell file (OpenRouter, DeepSeek, ...): a key someone exported years ago must
    // not silently become the default model of every new project's coordinator.
    let keyed = |p: &ProviderId| matches!(p, ProviderId::Hosted(_) | ProviderId::OpenRouter);
    let signed_in = |s: &AuthStatus| matches!(s.state, AuthState::SignedIn { .. }) && core.backend(&s.provider).is_some();
    let status = core.auth.status();
    if let Some(s) = status.iter().find(|s| signed_in(s) && !keyed(&s.provider)) {
        return s.provider.clone();
    }
    if crate::backends::claude_backend(&core.cfg).binary().is_some_and(|b| b.is_file()) {
        return ProviderId::ClaudeCode;
    }
    if let Some(s) = status.iter().find(|s| signed_in(s)) {
        return s.provider.clone();
    }
    crate::backends::mock_provider()
}

/// The model a new `@chordinator` gets when nobody chose one (autonomy.md §8.2): on the `claude` CLI the small
/// `haiku`, since coordinating is reading digests and handing work out; other providers keep their default (empty).
/// The owner can pick any model afterwards.
pub(crate) fn coordinator_model(provider: &ProviderId) -> &'static str {
    match provider {
        ProviderId::ClaudeCode => "haiku",
        _ => "",
    }
}

/// Every category has its `@chordinator` (boot).
pub(crate) async fn ensure_all(core: &Arc<Core>) {
    if !core.cfg.chordinator {
        return;
    }
    let cats = match core.store.list_categories() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("list categories: {e}");
            return;
        }
    };
    for cat in cats {
        if let Err(e) = ensure(core, cat.id).await {
            tracing::warn!("@chordinator of {}: {}", cat.name, e.message);
        }
    }
}

/// Setting that records which agent is the `@chordinator` of `category`.
pub(crate) fn marker_key(category: CategoryId) -> String { format!("agents.chordinator_of.{category}") }

/// The agent recorded as `category`'s `@chordinator`, if any.
pub(crate) fn marked(core: &Core, category: CategoryId) -> Option<AgentId> {
    let v = core.store.get_setting(&marker_key(category)).ok().flatten()?;
    serde_json::from_value(v).ok()
}

/// Rename an agent that is called `chordinator` but is not the built-in one
/// (`chordinator-2`, …): it stays a normal agent with its room, work and
/// state, and the name stays the built-in's alone.
async fn set_aside(core: &Arc<Core>, info: AgentInfo) -> RpcResult<()> {
    let taken: Vec<String> = core.list_agents(Some(info.category))?.iter().map(|a| mlc_protocol::mention::handle(&a.spec.name)).collect();
    let name = (2..).map(|n| format!("{}-{n}", info.spec.name)).find(|n| !taken.contains(&mlc_protocol::mention::handle(n))).expect("a free name");
    let live = core.agent_rt(info.id).is_some_and(|rt| rt.handle.is_alive());
    if live {
        core.stop_agent(info.id).await?;
    }
    let renamed = core.store.update_agent(info.id, |a| a.spec.name = name.clone())?;
    core.publish(Event::AgentUpserted(renamed.clone()));
    if live && let Err(e) = core.restore_one(renamed.clone()).await {
        tracing::warn!("agent {name} ({:?}) after its rename: {e}", info.id);
    }
    let text = format!(
        "This agent is now called {}: {} is the name of the project's built-in coordinator. Its work, branch and history stay.",
        at_name(&name),
        at_name(CHORDINATOR)
    );
    core.publish(Event::MessageCreated(text_message(info.category, info.room, Author::System, &text)));
    tracing::info!("agent {:?} called {} renamed to {name}: the name belongs to the built-in coordinator", info.id, info.spec.name);
    Ok(())
}

/// A new project gets its `@chordinator`, unless that is switched off.
pub(crate) async fn welcome(core: &Arc<Core>, cat: &Category) {
    if core.cfg.chordinator
        && let Err(e) = ensure(core, cat.id).await
    {
        tracing::warn!("@chordinator of {}: {}", cat.name, e.message);
    }
}

/// `category` has its `@chordinator`, online: created if missing, brought
/// back if offline or in error, moved off the `custom:mock` fallback once a
/// real default provider exists (or onto the provider the setting names).
/// Other agents with that name are renamed aside ([`set_aside`]).
pub(crate) async fn ensure(core: &Arc<Core>, category: CategoryId) -> RpcResult<AgentInfo> {
    let _guard = core.provisioning.lock().await;
    let mark = marked(core, category);
    let mut existing = None;
    for a in core.list_agents(Some(category))?.into_iter().filter(is_builtin) {
        if existing.is_none() && Some(a.id) == mark {
            existing = Some(a);
        } else {
            set_aside(core, a).await?;
        }
    }
    let Some(mut info) = existing else {
        let provider = default_provider(core);
        let spec = AgentSpec {
            name: CHORDINATOR.to_string(),
            model: coordinator_model(&provider).to_string(),
            provider,
            system_prompt: None,
            permission_mode: PermissionMode::ReadOnly,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let info = core.spawn_agent_as(category, spec, AgentPlacement::NewChannel, None, true).await?;
        let id = serde_json::to_value(info.id).map_err(|e| RpcError::internal(e.to_string()))?;
        core.store.set_setting(&marker_key(category), &id)?;
        tracing::info!("created @chordinator ({:?}) in category {category}", info.id);
        return Ok(info);
    };
    let want = default_provider(core);
    let follow = provider_setting(core).is_some() || info.spec.provider == crate::backends::mock_provider() || core.backend(&info.spec.provider).is_none();
    if follow && want != info.spec.provider {
        let model = match core.backend(&want) {
            _ if !coordinator_model(&want).is_empty() => coordinator_model(&want).to_string(),
            Some(b) => core.default_model(&want, &b).await,
            None => String::new(),
        };
        let was_online = core.effective_state(&info).lifecycle().is_online();
        if was_online {
            core.stop_agent(info.id).await?;
        }
        info = core.store.update_agent(info.id, |a| {
            a.spec.provider = want.clone();
            a.spec.model = model.clone();
        })?;
        tracing::info!("@chordinator of category {category} now uses {want}");
    }
    if !core.effective_state(&info).lifecycle().is_online() {
        core.agent_on(&AgentRef::Id { id: info.id }, None).await?;
        info = core.agent_info(info.id)?;
    }
    Ok(info)
}

/// "3 min ago" style age of `ms`.
pub(crate) fn ago(ms: Millis) -> String {
    let s = now_ms().saturating_sub(ms) / 1000;
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

fn sz_err(e: RpcError) -> String {
    if e.code == ErrorCode::Unavailable { format!("schedules are handled by sub-zero, which is not reachable right now ({})", e.message) } else { e.message }
}

/// Shortest interval an agent's schedule may have. The owner (CLI, composer) is not limited.
const AGENT_MIN_INTERVAL_MINUTES: i64 = 5;

/// The shortest time between two runs of `expr` (minutes), looked at over a week and a day from a fixed Monday so
/// weekday patterns count too (`*/2 9 * * 3`). Stops at the first gap under [`AGENT_MIN_INTERVAL_MINUTES`]. `None`
/// when it runs at most once in that span.
fn shortest_gap_minutes(expr: &mlc_protocol::cron::CronExpr) -> Option<i64> {
    use mlc_protocol::cron::CivilTime;
    let start = CivilTime::new(2027, 1, 4, 0, 0);
    let end = start.to_unix(0) / 60 + 8 * 24 * 60;
    let (mut t, mut prev, mut shortest) = (start, None::<i64>, None::<i64>);
    while let Some(next) = expr.next_after(&t) {
        let at = next.to_unix(0) / 60;
        if at > end {
            break;
        }
        if let Some(p) = prev {
            let gap = at - p;
            shortest = Some(shortest.map_or(gap, |s| s.min(gap)));
            if gap < AGENT_MIN_INTERVAL_MINUTES {
                break;
            }
        }
        prev = Some(at);
        t = next;
    }
    shortest
}

async fn sz(core: &Arc<Core>, req: SzRequest) -> Result<SzResponse, String> {
    match crate::subzero::proxy(core, req).await.map_err(sz_err)? {
        Response::Subzero(r) => Ok(r),
        other => Err(format!("unexpected answer from sub-zero: {other:?}")),
    }
}

impl Core {
    /// Note that `agent` called `memory_search` in its current turn.
    pub(crate) fn note_memory_search(&self, agent: AgentId) {
        if let Some(rt) = self.agent_rt(agent) {
            self.searched.lock().insert(agent, rt.handle.turn());
        }
    }

    /// Did `agent` call `memory_search` in its current turn?
    fn searched_this_turn(&self, agent: AgentId) -> bool {
        let Some(rt) = self.agent_rt(agent) else { return false };
        self.searched.lock().get(&agent).is_some_and(|t| *t == rt.handle.turn())
    }

    /// `#name` or `@name` (or a bare channel name) → a schedule target in `category`.
    fn schedule_target(&self, category: CategoryId, target: Option<&str>) -> RpcResult<ScheduleTarget> {
        let Some(t) = target.map(str::trim).filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("none")) else {
            return Ok(ScheduleTarget::None);
        };
        if let Some(name) = t.strip_prefix('@') {
            let info = self.resolve_agent(&AgentRef::Name { category, name: name.to_string() })?;
            return Ok(ScheduleTarget::Agent { agent: AgentRef::Id { id: info.id } });
        }
        let name = t.trim_start_matches('#');
        let ch = self
            .store
            .list_channels(category)?
            .into_iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| RpcError::not_found(format!("no channel #{name} in this project")))?;
        Ok(ScheduleTarget::Channel { channel: ch.id })
    }

    fn target_label(&self, t: &ScheduleTarget) -> String {
        match t {
            ScheduleTarget::None => "the system channel".into(),
            ScheduleTarget::Channel { channel } => self.channel(*channel).map(|c| format!("#{}", c.name)).unwrap_or_else(|_| "a deleted channel".into()),
            ScheduleTarget::Agent { agent } => match self.resolve_agent(agent) {
                Ok(a) => at_name(&a.spec.name),
                Err(_) => "a removed agent".into(),
            },
        }
    }

    /// Hand the Chordinator's current request to a worker (`assign_task`).
    async fn assign(self: &Arc<Self>, ctx: &AgentCtx, agent: &str, task: &str, memory: Vec<MemoryId>) -> RpcResult<String> {
        let me = ctx.agent;
        let rt = self.agent_rt(me).ok_or_else(|| RpcError::new(ErrorCode::Conflict, "@chordinator is not running"))?;
        let target = self.resolve_agent(&AgentRef::Name { category: ctx.category, name: agent.to_string() })?;
        let at = at_name(&target.spec.name);
        if target.id == me {
            return Err(RpcError::bad_request("that is you: hand the work to a worker agent"));
        }
        if !self.searched_this_turn(me) {
            return Err(RpcError::bad_request(
                "search memory first: call memory_search with a few queries about this request, then hand it over with the ids of the records that matter (an empty list if none applies)",
            ));
        }
        for id in &memory {
            crate::memory::agent_get(self, ctx, *id).await.map_err(|e| RpcError::bad_request(format!("memory record {id:?}: {}", e.message)))?;
        }
        let source = rt.handle.current_input();
        let already = || {
            RpcError::new(
                ErrorCode::Conflict,
                format!("{at} already has this message (it was mentioned in it or got it already) and does the work: don't hand it over again, only coordinate"),
            )
        };
        if let Some(src) = source
            && self.dispatched.has(src, target.id)
        {
            return Err(already());
        }
        let state = self.effective_state(&target);
        if !self.can_take(&target, &state) {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("{at} is {}: bring it online with agent_on first", state.lifecycle().label()),
            ));
        }
        // Claim the message for the worker now (not after the hand-off is
        // posted): of two parallel calls (Claude Code can make them), only one
        // gets through. Released again if the hand-off doesn't happen.
        if let Some(src) = source
            && !self.dispatched.claim(src, target.id)
        {
            return Err(already());
        }
        let unclaim = || {
            if let Some(src) = source {
                self.dispatched.release(src, target.id);
            }
        };
        if !self.may_forward(me, target.id) {
            unclaim();
            return Err(RpcError::new(ErrorCode::Conflict, format!("too many hand-offs to {at} in a short time; wait for it to answer")));
        }
        // While quiesced for an update no turn may start; refuse before the hand-off is shown in the room.
        if let Err(e) = crate::quiesce::refuse_if_quiesced(self) {
            unclaim();
            return Err(e);
        }
        let ids: Vec<String> = memory.iter().map(|m| format!("{m:?}")).collect();
        let shown = if ids.is_empty() { task.to_string() } else { format!("{task}\n\nMemory: {}", ids.join(", ")) };
        let handoff = text_message(target.category, target.room, Author::Agent(me), &shown);
        self.publish(Event::MessageCreated(handoff.clone()));
        let mentioned = vec![MentionedAgent { id: target.id, name: target.spec.name.clone() }];
        if !self.deliver(&target, &handoff, task, MentionRole::Delegated { by: me }, mentioned, memory) {
            unclaim();
            return Err(RpcError::new(ErrorCode::Conflict, format!("{at} went offline before it got the hand-off; bring it online with agent_on and try again")));
        }
        // The coordinator is told when the worker finishes, fails, runs out of credit or waits for the owner, until
        // this task ends (docs/specs/autonomy.md §8.1).
        crate::watch::auto_subscribe(self, me, &target, task);
        let room = self.room_label(target.room).unwrap_or_else(|| "its room".into());
        Ok(format!("Handed to {at} (in {room}) with {} memory record(s). You are told when it finishes or gets stuck.", ids.len()))
    }

    /// What kind of work the agent's model can do, when that is not "text and code": an image model makes images
    /// from prompts and must not be given coding, shell or npm work; a model without tool calling cannot run
    /// commands or edit files. Empty for an ordinary coding model.
    pub(crate) async fn capability_note(&self, provider: &ProviderId, model: &str) -> String {
        let Some(m) = crate::tuning::model_info(self, provider, model).await else { return String::new() };
        // Its capability facts (capabilities §3): what it makes, whether it calls tools.
        let kinds = crate::capabilities::media_out(&m);
        if !kinds.is_empty() {
            format!(" - a {} MODEL: it generates {} from prompts and saves nothing but media; never give it coding, shell, npm or file-editing work", kinds.join("/"), kinds.join("/"))
        } else if crate::capabilities::tools_fact(&m) == Some(false) {
            " - no tool calling: it cannot run commands or edit files, only answer in text".to_string()
        } else {
            String::new()
        }
    }

    /// `/agent status` as text for the Chordinator.
    async fn status_text(&self, category: CategoryId) -> RpcResult<String> {
        let rows = self.agent_status(Some(category))?;
        let mut out = String::new();
        for e in rows {
            let name = at_name(&e.agent.spec.name);
            let mut line = format!("- {name}: {}", e.lifecycle.label());
            if !e.builtin {
                line.push_str(&format!(" [{}:{}{}]", e.agent.spec.provider, e.agent.spec.model, self.capability_note(&e.agent.spec.provider, &e.agent.spec.model).await));
            }
            if let Some(t) = &e.current_task {
                line.push_str(&format!(", working on \"{t}\""));
            }
            if let AgentState::Failed { error } = &e.agent.state {
                line.push_str(&format!(" ({error})"));
            }
            if e.builtin {
                line.push_str(" (you)");
            } else {
                line.push_str(&format!(", last active {}", ago(e.last_active_ms)));
            }
            if let Some(room) = self.room_label(e.agent.room) {
                line.push_str(&format!(", room {room}"));
            }
            out.push_str(&line);
            out.push('\n');
        }
        Ok(if out.is_empty() { "No agents in this project.".into() } else { out })
    }
}

/// Carry out a coordinator tool call (only for the built-in Chordinator).
pub(crate) async fn coordinate(core: &Arc<Core>, ctx: &AgentCtx, action: CoordinatorAction) -> Result<String, String> {
    let info = core.agent_info(ctx.agent).map_err(|e| e.message)?;
    if !is_builtin(&info) {
        return Err("only @chordinator can do this".into());
    }
    let cat = ctx.category;
    match action {
        CoordinatorAction::Status => core.status_text(cat).await.map_err(|e| e.message),
        CoordinatorAction::AgentOn { agent, deliver } => {
            let r = AgentRef::Name { category: cat, name: agent.trim().trim_start_matches('@').to_string() };
            let target = core.resolve_agent(&r).map_err(|e| e.message)?;
            let had = deliver.is_some_and(|m| core.dispatched.has(m, target.id));
            let sw = core.agent_on(&AgentRef::Id { id: target.id }, deliver).await.map_err(|e| e.message)?;
            let at = at_name(&target.spec.name);
            let mut text = match sw.outcome {
                SwitchOutcome::Done { evicted } => {
                    let mut t = format!("{at} is online.");
                    if !evicted.is_empty() {
                        let names: Vec<String> = evicted.iter().filter_map(|id| core.agent_info(*id).ok()).map(|a| at_name(&a.spec.name)).collect();
                        t.push_str(&format!(" To stay within the online limit, {} went offline.", names.join(", ")));
                    }
                    t
                }
                SwitchOutcome::Unchanged => format!("{at} was already online."),
                SwitchOutcome::NeedsConfirm { reason } | SwitchOutcome::Refused { reason } => return Err(reason),
            };
            if deliver.is_some() {
                text.push_str(if had { " It already had that message." } else { " It got the message." });
            }
            Ok(text)
        }
        CoordinatorAction::Assign { agent, task, memory } => core.assign(ctx, &agent, &task, memory).await.map_err(|e| e.message),
        CoordinatorAction::ScheduleAdd { cron: when, command, target, label } => {
            let target = core.schedule_target(cat, target.as_deref()).map_err(|e| e.message)?;
            // `when` is English or a cron (autonomy.md §1.6); what the agent reads back is always English.
            let now = mlc_protocol::when::local(now_ms());
            let cron = match mlc_protocol::when::parse_at(&when, &now).map_err(|e| e.0)? {
                mlc_protocol::when::When::Once { .. } => {
                    return Err("a schedule repeats: say how often (\"every weekday at 9:30\"). To get something done once, hand it to an agent with assign_task.".into());
                }
                w => w.to_cron(&now).map_err(|e| e.0)?,
            };
            let when_text = (when.trim() != cron).then(|| when.trim().to_string());
            let schedule = NewSchedule { cron, command, target, label, once_at_ms: None, when_text };
            let expr = schedule.validate().map_err(|e| e.to_string())?;
            if let Some(gap) = shortest_gap_minutes(&expr).filter(|g| *g < AGENT_MIN_INTERVAL_MINUTES) {
                return Err(format!(
                    "\"{}\" runs every {gap} minute{}: schedules made by an agent run at most every {AGENT_MIN_INTERVAL_MINUTES} minutes. A schedule is for a recurring job; it never runs a command once (that one would post every minute until someone removes it). To run something now, hand it to an agent with assign_task.",
                    mlc_protocol::when::describe_cron_local(&schedule.cron, now_ms()),
                    if gap == 1 { "" } else { "s" }
                ));
            }
            match sz(core, SzRequest::ScheduleAdd { schedule }).await? {
                SzResponse::Schedule(s) => Ok(format!(
                    "Schedule #{} \"{}\" added: runs `{}` {}, output to {}.",
                    s.id,
                    s.label,
                    s.command,
                    mlc_protocol::when::describe_cron_local(&s.cron, now_ms()),
                    core.target_label(&s.target)
                )),
                other => Err(format!("unexpected answer from sub-zero: {other:?}")),
            }
        }
        CoordinatorAction::ScheduleList => match sz(core, SzRequest::ScheduleList).await? {
            SzResponse::Schedules(v) if v.is_empty() => Ok("No schedules.".into()),
            SzResponse::Schedules(v) => Ok(v
                .iter()
                .map(|s| {
                    let state = if s.enabled { "active" } else { "paused" };
                    let last = match (&s.last_run_ms, &s.last_status) {
                        (Some(ms), Some(st)) => format!(", last run {} ({})", ago(*ms), if st.ok { "ok".to_string() } else { format!("exit {:?}", st.exit_code) }),
                        _ => String::new(),
                    };
                    format!(
                        "- #{} \"{}\": runs `{}` {} → {} ({state}{last})",
                        s.id,
                        s.label,
                        s.command,
                        mlc_protocol::when::describe_cron_local(&s.cron, now_ms()),
                        core.target_label(&s.target)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")),
            other => Err(format!("unexpected answer from sub-zero: {other:?}")),
        },
        CoordinatorAction::ScheduleRemove { id } => {
            sz(core, SzRequest::ScheduleRemove { id: ScheduleId(id) }).await?;
            Ok(format!("Schedule #{id} removed."))
        }
        // Goals, nudges and subscriptions (docs/specs/autonomy.md §3.3, §8.1): the watch service.
        action @ (CoordinatorAction::GoalSet { .. }
        | CoordinatorAction::GoalClear { .. }
        | CoordinatorAction::NudgeSet { .. }
        | CoordinatorAction::NudgeOff { .. }
        | CoordinatorAction::WatchList { .. }
        | CoordinatorAction::NudgeAgent { .. }
        | CoordinatorAction::WatchAdd { .. }
        | CoordinatorAction::WatchRemove { .. }) => crate::watch::coordinate(core, ctx, action).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_schedule_interval_is_measured_from_the_pattern() {
        let gap = |c: &str| shortest_gap_minutes(&mlc_protocol::cron::CronExpr::parse(c).unwrap());
        assert_eq!(gap("* * * * *"), Some(1));
        assert_eq!(gap("*/2 9 * * *"), Some(2), "frequent within one hour of the day");
        assert_eq!(gap("*/2 9 * * 3"), Some(2), "frequent on one weekday only");
        assert_eq!(gap("*/5 * * * *"), Some(5));
        assert_eq!(gap("0,3 * * * *"), Some(3), "uneven: the shortest gap counts");
        assert_eq!(gap("0 9 * * *"), Some(24 * 60));
        assert_eq!(gap("0 9 * * 1"), Some(7 * 24 * 60), "weekly");
        assert_eq!(gap("0 9 1 1 *"), None, "once in the span looked at");
        assert!(gap("* * * * *").is_some_and(|g| g < AGENT_MIN_INTERVAL_MINUTES));
        assert!(gap("*/15 * * * *").is_some_and(|g| g >= AGENT_MIN_INTERVAL_MINUTES));
    }

    #[test]
    fn default_routing_file_parses_to_the_built_in_rule() {
        let cfg: mlc_protocol::routing::RoutingConfig = toml::from_str(&default_routing_toml()).unwrap();
        assert_eq!(cfg, mlc_protocol::routing::RoutingConfig::default());
        // The commented lists are the built-in ones, uncommented they parse.
        let uncommented = default_routing_toml().replace("# verbs = ", "verbs = ").replace("# openers = ", "openers = ");
        let cfg: mlc_protocol::routing::RoutingConfig = toml::from_str(&uncommented).unwrap();
        assert_eq!(cfg, mlc_protocol::routing::RoutingConfig::default());
    }

    #[test]
    fn defaults_are_written_once_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig::with_data_dir(dir.path());
        write_defaults(&cfg);
        let routing = cfg.data_dir.join("routing.toml");
        assert!(std::fs::read_to_string(&routing).unwrap().contains("to_chordinator = true"));
        assert!(role_prompt(&cfg).contains("@chordinator"));
        std::fs::write(&routing, "# mine\n").unwrap();
        std::fs::write(prompt_file(&cfg), "You are my coordinator.\n").unwrap();
        write_defaults(&cfg);
        assert_eq!(std::fs::read_to_string(&routing).unwrap(), "# mine\n");
        assert_eq!(role_prompt(&cfg), "You are my coordinator.\n");
        // An emptied prompt falls back to the built-in one (the file stays as it is).
        std::fs::write(prompt_file(&cfg), "  \n").unwrap();
        assert!(role_prompt(&cfg).contains("assign_task"));
        assert_eq!(std::fs::read_to_string(prompt_file(&cfg)).unwrap(), "  \n");
    }

    #[test]
    fn handles_of_the_builtin() {
        assert_eq!(mlc_protocol::mention::handle(CHORDINATOR), "chordinator");
    }
}
