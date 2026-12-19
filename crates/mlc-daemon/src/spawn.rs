//! Agents that spawn agents, server side (docs/specs/providers.md §8). **Owner: package N4 (`spawn-impl`).**
//!
//! Enforces [`SpawnLimits`] (depth, live children per agent, live spawned agents per project), creates the child with
//! `Core::spawn_agent_from` as a thread of the project's "spawned" forum (created on first use), records the parent
//! in `AgentMeta`, hands it the task with the parent as `mentioned_by`, and routes the child's `finish_task` summary
//! back to the parent.
//!
//! * **Parent and depth** live in the settings table (`agent.<id>.meta`, [`AgentMeta`]), the same record firing
//!   writes `fired` into. A child is *live* while it is not fired and its actor runs (or it is in error).
//! * **The finish summary** is picked up from the event bus ([`watch`]): the actor posts `**Task finished.** ...` in
//!   the child's room when `finish_task` ends its turn; for a child that message is repeated in the parent's room,
//!   mentioning the parent, and delivered to it (bringing it online if it was turned off). The watcher starts with the
//!   first spawn, `list_children` or tool list of this process, so children that outlive a restart are covered as soon
//!   as any agent runs again. The outcome (`agent.<id>.spawn_result`) feeds `list_children`.
//! * **A media child** (a model that makes images, audio or video and drives no tools, such as
//!   `google-vertex:gemini-3.1-flash-image`) cannot call `finish_task`: each answer it finishes (or fails) is the
//!   report. Its files are written into the parent's working copy under `generated/<child>/` and the parent is told
//!   the paths (the files are attached too; a model only ever reads their names), DECISIONS 224.

use crate::core::Core;
use crate::lifecycle::{is_builtin, is_builtin_name};
use crate::routing::at_name;
use anyhow::{Result, anyhow, bail};
use mlc_agent::AgentCtx;
use mlc_protocol::mention::{self, MentionRole, MentionedAgent};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::broadcast::error::RecvError;

/// What the actor posts when `finish_task` ended a turn (`mlc-agent` `actor.rs`); the summary follows.
const FINISH_PREFIX: &str = "**Task finished.** ";
/// The forum every spawned agent's thread lives in.
const FORUM: &str = "spawned";
/// Longest task, in characters (a model's argument is untrusted input; the child's window is the real limit).
const MAX_TASK_CHARS: usize = 64_000;
/// Longest summary repeated to the parent, in characters.
const MAX_RELAY_CHARS: usize = 16_000;
const MAX_NAME_CHARS: usize = 32;
const MAX_MEMORY_IDS: usize = 16;
/// Model ids shown when a name is not on the provider's list.
const SAMPLE_MODELS: usize = 8;
/// How often a summary that arrived while mlcd was quiesced looks for `Resume` (a quiesce lasts minutes).
const QUIESCED_POLL: std::time::Duration = std::time::Duration::from_millis(200);
/// Where a media child's files go in its parent's working copy: `generated/<child>/<file>`.
const GENERATED_DIR: &str = "generated";

/// Limits are checked and the child is recorded as one step: two spawns at once cannot both pass the same count.
static SPAWN_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ───────────────────────────────── settings ──────────────────────────────────

fn setting_number(core: &Core, key: &str, max: u64) -> Option<u64> {
    match core.store.get_setting(key) {
        Ok(Some(v)) => match v.as_u64() {
            Some(n) => Some(n.min(max)),
            None => {
                tracing::warn!("setting {key} is not a whole number: {v}");
                None
            }
        },
        _ => None,
    }
}

/// The spawn limits: the settings `agents.spawn.*`, defaults where unset or unreadable.
pub(crate) fn limits(core: &Core) -> SpawnLimits {
    let d = SpawnLimits::default();
    let enabled = match core.store.get_setting(settings::SPAWN_ENABLED) {
        Ok(Some(v)) => v.as_bool().unwrap_or_else(|| {
            tracing::warn!("setting {} is not true or false: {v}", settings::SPAWN_ENABLED);
            d.enabled
        }),
        _ => d.enabled,
    };
    SpawnLimits {
        enabled,
        max_depth: setting_number(core, settings::SPAWN_MAX_DEPTH, u8::MAX.into()).map_or(d.max_depth, |n| n as u8),
        max_children: setting_number(core, settings::SPAWN_MAX_CHILDREN, u8::MAX.into()).map_or(d.max_children, |n| n as u8),
        max_live: setting_number(core, settings::SPAWN_MAX_LIVE, u16::MAX.into()).map_or(d.max_live, |n| n as u16),
    }
}

/// Is spawning on at all? Called whenever an agent builds its tool list, which is also what starts the watcher for
/// finish summaries after a restart.
pub(crate) fn enabled(core: &Arc<Core>) -> bool {
    watch(core);
    limits(core).enabled
}

// ───────────────────────────── per-agent records ─────────────────────────────

fn meta_of(core: &Core, id: AgentId) -> AgentMeta { crate::tuning::load_meta(core, id) }

/// The agent's tuning as N3 persists it, else the one in its spec.
fn tuning_of(core: &Core, info: &AgentInfo) -> AgentTuning {
    match core.store.get_setting(&settings::agent_tuning(&info.id)) {
        Ok(Some(v)) => serde_json::from_value(v).unwrap_or_else(|_| info.spec.tuning.clone()),
        _ => info.spec.tuning.clone(),
    }
}

/// What a child last reported, for `list_children`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Outcome {
    summary: String,
    /// The summary is the end of the child's latest task (a new turn clears it).
    done: bool,
    ms: Millis,
}

fn outcome_key(id: AgentId) -> String { format!("agent.{id}.spawn_result") }

fn outcome_of(core: &Core, id: AgentId) -> Option<Outcome> {
    core.store.get_setting(&outcome_key(id)).ok().flatten().and_then(|v| serde_json::from_value(v).ok())
}

fn save_outcome(core: &Core, id: AgentId, o: &Outcome) {
    let Ok(v) = serde_json::to_value(o) else { return };
    if let Err(e) = core.store.set_setting(&outcome_key(id), &v) {
        tracing::warn!("record the result of child {id:?}: {e}");
    }
}

/// Every agent of the project that was spawned by another, with its record.
fn spawned_in(core: &Core, category: CategoryId) -> Vec<(AgentInfo, AgentMeta)> {
    let agents = core.list_agents(Some(category)).unwrap_or_default();
    agents
        .into_iter()
        .filter_map(|a| {
            let m = meta_of(core, a.id);
            m.parent.is_some().then_some((a, m))
        })
        .collect()
}

/// Not let go, and either running or in error (an error is cleared by firing, not by waiting).
fn is_live(core: &Core, info: &AgentInfo, meta: &AgentMeta) -> bool {
    meta.fired.is_none() && core.effective_state(info).lifecycle() != Lifecycle::Offline
}

// ─────────────────────────────── model and names ─────────────────────────────

/// `provider:model`, where the provider may itself contain a colon (`custom:name`, `hosted:slug`). No colon at all
/// is a model of the parent's provider.
fn parse_model(spec: &str, parent: &AgentSpec) -> Result<(ProviderId, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok((parent.provider.clone(), parent.model.clone()));
    }
    if spec.chars().count() > 200 || spec.chars().any(char::is_control) {
        bail!("`model` is not a model name: write provider:model, for example `openrouter:deepseek/deepseek-v4.1-flash`");
    }
    let (provider, model) = match spec.split_once(':') {
        None => return Ok((parent.provider.clone(), spec.to_string())),
        Some((head @ ("custom" | "hosted"), rest)) => match rest.split_once(':') {
            Some((name, model)) => (format!("{head}:{name}"), model),
            None => bail!("`{spec}` names a provider but no model: write {head}:<name>:<model>"),
        },
        Some((provider, model)) => (provider.to_string(), model),
    };
    let model = model.trim();
    if model.is_empty() {
        bail!("`{spec}` names no model: write provider:model");
    }
    let provider = provider.parse::<ProviderId>().map_err(|e| anyhow!("{e}"))?;
    Ok((provider, model.to_string()))
}

/// A provider has a key the daemon can use (the backend of a keyed catalog provider is registered only with a key,
/// but the built-in ones are always registered).
fn has_usable_key(core: &Core, provider: &ProviderId) -> bool {
    match provider {
        ProviderId::ClaudeCode | ProviderId::Custom(_) => true,
        _ => {
            if matches!(core.auth.status_of(provider).state, AuthState::SignedIn { .. }) {
                return true;
            }
            let keys = core.auth.key_slots(provider);
            keys.has_key() || !keys.detected.is_empty()
        }
    }
}

/// The provider's model id for `wanted`: exact, else the one that differs only in case. A list that is not known
/// (empty) is not a reason to refuse.
async fn resolve_model(core: &Core, provider: &ProviderId, wanted: &str) -> Result<String> {
    let models = crate::backends::list_models(core, Some(provider.clone())).await;
    if models.is_empty() {
        return Ok(wanted.to_string());
    }
    if let Some(m) = models.iter().find(|m| m.id == wanted) {
        return Ok(m.id.clone());
    }
    let lower: Vec<&ModelInfo> = models.iter().filter(|m| m.id.eq_ignore_ascii_case(wanted)).collect();
    if let [one] = lower.as_slice() {
        return Ok(one.id.clone());
    }
    // A provider that cannot list its models (Vertex AI Express) shows a curated list: another id may still exist,
    // and the provider's own answer (404: not available to this key) is clearer than a refusal here.
    if mlc_protocol::providers::entry_of(provider).and_then(|e| e.direct.as_ref()).is_some_and(|d| d.models_path.is_none()) {
        return Ok(wanted.to_string());
    }
    let sample = closest_models(&models, wanted, SAMPLE_MODELS);
    bail!(
        "{provider} has no model `{wanted}` ({} models; the closest: {}). Write provider:model with one of its models.",
        models.len(),
        sample.join(", ")
    )
}

/// The `n` model ids most like `wanted`: the same vendor (`google/` of `google/gemini-2.5-flash`) first, then the most
/// shared name parts (`gemini`, `flash`, `2.5`); ties keep the list's order. A model guessed from memory (an id that
/// was retired) then sees its successors instead of the first models of the alphabet.
fn closest_models<'a>(models: &'a [ModelInfo], wanted: &str, n: usize) -> Vec<&'a str> {
    let parts = |s: &str| -> Vec<String> { s.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric() && c != '.').filter(|p| !p.is_empty()).map(str::to_string).collect() };
    let vendor = |s: &str| s.split_once('/').map(|(v, _)| v.to_ascii_lowercase());
    let (want, want_vendor) = (parts(wanted), vendor(wanted));
    let mut scored: Vec<(usize, usize, &str)> = models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let same_vendor = want_vendor.is_some() && vendor(&m.id) == want_vendor;
            let shared = parts(&m.id).iter().filter(|p| want.contains(p)).count();
            (usize::from(same_vendor) * 100 + shared, i, m.id.as_str())
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(n).map(|(_, _, id)| id).collect()
}

/// Does `model` make media (images, audio, video) instead of driving tools? Its capability facts say so (media
/// output and no tools, capabilities §3); a model the provider does not list is judged by its id. Such a child cannot
/// call `finish_task`.
async fn makes_media(core: &Core, provider: &ProviderId, model: &str) -> bool {
    match crate::tuning::model_info(core, provider, model).await {
        Some(m) => crate::capabilities::tools_fact(&m) != Some(true) && !crate::capabilities::media_out(&m).is_empty(),
        None => {
            let l = model.to_ascii_lowercase();
            ["-image", "nano-banana", "imagen", "gpt-image", "dall-e"].iter().any(|k| l.contains(k))
        }
    }
}

/// A handle nobody in the project has: the sanitized wish, else `helper`; `-2`, `-3` ... when taken.
fn unique_name(core: &Core, category: CategoryId, wanted: Option<&str>) -> String {
    let mut base = mention::handle(wanted.unwrap_or(""));
    if base.chars().count() > MAX_NAME_CHARS {
        base = base.chars().take(MAX_NAME_CHARS).collect::<String>().trim_matches(['-', '.']).to_string();
    }
    if base.is_empty() || is_builtin_name(&base) {
        base = "helper".to_string();
    }
    let taken: Vec<String> = core.list_agents(Some(category)).unwrap_or_default().iter().map(|a| mention::handle(&a.spec.name)).collect();
    let mut candidate = base.clone();
    let mut n = 2u32;
    while taken.contains(&candidate) {
        candidate = format!("{base}-{n}");
        n = n.saturating_add(1);
    }
    candidate
}

fn clean_effort(effort: Option<&str>) -> Result<Option<String>> {
    let Some(e) = effort.map(str::trim).filter(|e| !e.is_empty()) else { return Ok(None) };
    if e.chars().count() > 32 || !e.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
        bail!("`effort` is not an effort level: use none, low, medium, high, xhigh or max");
    }
    Ok(Some(e.to_lowercase()))
}

// ───────────────────────────────── the online cap ─────────────────────────────

/// Would making room for one more agent turn `parent` off? Mirrors the plan of `Core::make_room` (least recently
/// active idle agents beyond the cap go first). The parent is normally busy, running this very tool, and then
/// is never a candidate; this guards an idle caller (a scheduled run, a test) the same way.
fn parent_would_be_evicted(core: &Core, parent: &AgentInfo) -> bool {
    if is_builtin(parent) {
        return false;
    }
    let rts: Vec<_> = core.agents.read().values().cloned().collect();
    let counted: Vec<(AgentInfo, bool)> = rts
        .iter()
        .filter(|rt| rt.handle.is_alive())
        .map(|rt| (rt.handle.info(), rt.handle.has_pending_input()))
        .filter(|(i, _)| (i.state.lifecycle().is_online() || i.state.lifecycle() == Lifecycle::Error) && !is_builtin(i))
        .map(|(i, pending)| {
            let evictable = !pending && i.state.lifecycle() != Lifecycle::Busy;
            (i, evictable)
        })
        .collect();
    let keep = core.max_online().saturating_sub(1);
    let Some(excess) = counted.len().checked_sub(keep).filter(|n| *n > 0) else { return false };
    let mut idle: Vec<&AgentInfo> = counted.iter().filter(|(_, e)| *e).map(|(i, _)| i).collect();
    idle.sort_by_key(|i| core.activity.last_active(i));
    idle.iter().take(excess).any(|i| i.id == parent.id)
}

// ─────────────────────────────────── spawning ────────────────────────────────

/// The "spawned" forum of the project (created on first use); `None` when the name is taken by something that is
/// not a forum or it cannot be created, and the child gets a channel of its own instead.
fn forum_of(core: &Core, category: CategoryId) -> Option<ChannelId> {
    let channels = core.store.list_channels(category).ok()?;
    if let Some(c) = channels.iter().find(|c| c.name.eq_ignore_ascii_case(FORUM)) {
        return (c.kind == ChannelKind::Forum).then_some(c.id);
    }
    match crate::ops::create_channel(core, category, FORUM, ChannelKind::Forum, Some("Agents that other agents spawned".to_string())) {
        Ok(ch) => Some(ch.id),
        Err(e) => {
            tracing::warn!("cannot create the `{FORUM}` forum: {}", e.message);
            None
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max).collect();
    s.push('…');
    s
}

/// `spawn_agent`: check every limit, create the child, record it, hand it the task.
pub(crate) async fn spawn_child(core: &Arc<Core>, ctx: &AgentCtx, req: SpawnChild) -> Result<ChildInfo> {
    watch(core);
    crate::quiesce::refuse_if_quiesced(core).map_err(|e| anyhow!("{}", e.message))?;
    let lim = limits(core);
    if !lim.enabled {
        bail!("spawning agents is turned off in Settings (agents.spawn.enabled): do the work yourself");
    }
    let task = req.task.trim();
    if task.is_empty() {
        bail!("task is empty: write the complete instruction the new agent should follow");
    }
    if task.chars().count() > MAX_TASK_CHARS {
        bail!("task is too long ({} characters, at most {MAX_TASK_CHARS}): write what the agent needs, point it at files for the rest", task.chars().count());
    }
    let effort = clean_effort(req.effort.as_deref())?;
    if req.memory.len() > MAX_MEMORY_IDS {
        bail!("at most {MAX_MEMORY_IDS} memory records can be handed to a new agent");
    }
    let mut memory = Vec::new();
    for m in &req.memory {
        memory.push(m.trim().parse::<MemoryId>().map_err(|_| anyhow!("`{}` is not a memory record id (mem_...)", clip(m.trim(), 40)))?);
    }

    let _one_at_a_time = SPAWN_LOCK.lock().await;
    let parent = core.agent_info(ctx.agent).map_err(|e| anyhow!("{}", e.message))?;
    let parent_meta = meta_of(core, parent.id);
    let me = at_name(&parent.spec.name);
    if parent_meta.fired.is_some() {
        bail!("{me} was let go and may not spawn agents");
    }
    let parent_tuning = tuning_of(core, &parent);
    if parent_tuning.spawn == Some(false) {
        bail!("{me} may not spawn agents (turned off for this agent): do the work yourself");
    }
    if parent_meta.depth.saturating_add(1) > lim.max_depth {
        bail!(
            "depth limit: {me} is at depth {} and agents may be nested at most {} deep (agents.spawn.max_depth): do this part yourself",
            parent_meta.depth,
            lim.max_depth
        );
    }
    let family = spawned_in(core, parent.category);
    let mine = family.iter().filter(|(a, m)| m.parent == Some(parent.id) && is_live(core, a, m)).count();
    if mine >= usize::from(lim.max_children) {
        bail!(
            "{me} already has {mine} live children (limit {}): wait for their summaries, or let one go with fire_child; list_children shows them",
            lim.max_children
        );
    }
    let live = family.iter().filter(|(a, m)| is_live(core, a, m)).count();
    if live >= usize::from(lim.max_live) {
        bail!("this project already has {live} live spawned agents (limit {}, agents.spawn.max_live): wait for some to finish", lim.max_live);
    }

    // Provider, model, effort: the parent's unless told otherwise.
    let (provider, wanted) = parse_model(req.model.as_deref().unwrap_or(""), &parent.spec)?;
    if core.backend(&provider).is_none() {
        let mut known: Vec<String> = core.backends.read().keys().map(|p| p.to_string()).collect();
        known.sort();
        bail!("provider `{provider}` is not available (it has no key, or there is no such provider); available: {}", known.join(", "));
    }
    if !has_usable_key(core, &provider) {
        bail!("provider `{provider}` has no usable API key: add one under Settings > API keys, or pick another provider");
    }
    let same_provider = provider == parent.spec.provider;
    let model = if same_provider && wanted == parent.spec.model { wanted } else { resolve_model(core, &provider, &wanted).await? };
    let same_model = same_provider && model == parent.spec.model;
    // The key and routing belong to the provider they were chosen for; speed to the model.
    let tuning = AgentTuning {
        guardrails: req.guardrails,
        speed: parent_tuning.speed.filter(|_| same_model),
        compact: None,
        key: parent_tuning.key.clone().filter(|_| same_provider),
        route: parent_tuning.route.clone().filter(|_| same_provider),
        spawn: None,
        // A soul is a person's own: a child starts without one.
        soul: None,
    };
    let name = unique_name(core, parent.category, req.name.as_deref());
    let spec = AgentSpec {
        name: name.clone(),
        provider: provider.clone(),
        model: model.clone(),
        system_prompt: None,
        // A child never has more rights than the agent that made it, except under the Chordinator: it is read-only
        // because it never touches the project itself, and workers made for it must be able to work (on their own
        // branches; nothing reaches `main` without the owner's merge).
        permission_mode: if mlc_protocol::mention::matches(&parent.spec.name, mlc_protocol::lifecycle::CHORDINATOR) && parent.spec.permission_mode == PermissionMode::ReadOnly {
            PermissionMode::WorkspaceWrite
        } else {
            parent.spec.permission_mode
        },
        // Clamped to what the child's model offers by the tuning hook.
        reasoning_effort: effort.or_else(|| parent.spec.reasoning_effort.clone()),
        tuning,
    };

    if parent_would_be_evicted(core, &parent) {
        bail!(
            "the online limit of {} agents is reached and making room would turn {me} off: turn another agent off, or raise {}",
            core.max_online(),
            mlc_protocol::lifecycle::MAX_ONLINE_SETTING
        );
    }
    let placement = match forum_of(core, parent.category) {
        Some(forum) => AgentPlacement::NewForumThread { forum, title: name.clone() },
        None => AgentPlacement::NewChannel,
    };
    // The child starts from the parent's last commit; the task is delivered below, from the parent.
    let mut child = core
        .spawn_agent_from(parent.category, spec, placement, None, false, Some(parent.branch.clone()))
        .await
        .map_err(|e| anyhow!("{}", e.message))?;

    // Read-modify-write under the meta lock: statistics and firing write the same record.
    let depth = parent_meta.depth.saturating_add(1);
    let meta = crate::tuning::update_meta(core, child.id, |m| {
        m.parent = Some(parent.id);
        m.depth = depth;
    });
    child.meta = meta;
    core.publish(Event::AgentUpserted(child.clone()));

    let text = if makes_media(core, &provider, &model).await {
        format!(
            "Task from {me}: {task}\n\nYou have no tools: answer with the file itself (the image, or the audio or video asked for) and one short line about it. Every file in your answer is saved into {me}'s working copy and {me} is told where."
        )
    } else {
        format!(
            "Task from {me}: {task}\n\nYou were started by {me} from its branch `{}` (its last commit; uncommitted work is not in your copy). When you are done, call finish_task: your summary goes to {me}.",
            parent.branch
        )
    };
    let msg = crate::agents::text_message(child.category, child.room, Author::Agent(parent.id), &text);
    core.publish(Event::MessageCreated(msg.clone()));
    let named = vec![MentionedAgent { id: child.id, name: child.spec.name.clone() }];
    if !core.deliver(&child, &msg, &text, MentionRole::Delegated { by: parent.id }, named, memory) {
        bail!(
            "{} was created but could not take its task (it stopped, or the daemon is about to restart); look at its room and send the task again",
            at_name(&child.spec.name)
        );
    }
    tracing::info!("agent {} ({:?}) spawned {} ({:?}) as {provider}:{model}", parent.spec.name, parent.id, child.spec.name, child.id);
    Ok(ChildInfo { agent: child.id, name: child.spec.name, provider: provider.to_string(), model, status: "working".into(), summary: None })
}

// ─────────────────────────────────── children ────────────────────────────────

fn status_of(core: &Core, info: &AgentInfo, meta: &AgentMeta, outcome: Option<&Outcome>) -> &'static str {
    if meta.fired.is_some() {
        return "fired";
    }
    match core.effective_state(info) {
        AgentState::Failed { .. } => "failed",
        AgentState::Thinking | AgentState::RunningTool { .. } => "working",
        AgentState::AwaitingPermission { .. } => "waiting",
        AgentState::Finished { .. } => "finished",
        AgentState::Idle | AgentState::Stopped => {
            if outcome.is_some_and(|o| o.done) {
                "finished"
            } else {
                "idle"
            }
        }
    }
}

fn child_info(core: &Core, info: &AgentInfo, meta: &AgentMeta) -> ChildInfo {
    let outcome = outcome_of(core, info.id);
    let summary = match (core.effective_state(info), &outcome) {
        (AgentState::Finished { summary }, _) if !summary.trim().is_empty() => Some(summary),
        (_, Some(o)) if !o.summary.is_empty() => Some(o.summary.clone()),
        _ => None,
    };
    ChildInfo {
        agent: info.id,
        name: info.spec.name.clone(),
        provider: info.spec.provider.to_string(),
        model: info.spec.model.clone(),
        status: status_of(core, info, meta, outcome.as_ref()).to_string(),
        summary,
    }
}

/// `list_children`: the agents `ctx.agent` spawned, oldest first.
pub(crate) async fn children(core: &Arc<Core>, ctx: &AgentCtx) -> Result<Vec<ChildInfo>> {
    watch(core);
    let mut mine: Vec<(AgentInfo, AgentMeta)> = spawned_in(core, ctx.category).into_iter().filter(|(_, m)| m.parent == Some(ctx.agent)).collect();
    mine.sort_by_key(|(a, _)| a.created_ms);
    Ok(mine.iter().map(|(a, m)| child_info(core, a, m)).collect())
}

// ───────────────────────── the finish summary, back to the parent ─────────────

/// Cores that already have a watcher on their bus (weak: a dropped core ends its watcher).
static WATCHERS: Mutex<Vec<Weak<Core>>> = Mutex::new(Vec::new());

/// Start (once per core) the task that carries a child's finish summary to its parent.
fn watch(core: &Arc<Core>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let mut all = WATCHERS.lock();
    all.retain(|w| w.strong_count() > 0);
    if all.iter().any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(core))) {
        return;
    }
    all.push(Arc::downgrade(core));
    let rx = core.bus.subscribe();
    runtime.spawn(watcher(Arc::downgrade(core), rx));
}

async fn watcher(core: Weak<Core>, mut rx: tokio::sync::broadcast::Receiver<Event>) {
    // Whether each child's latest summary is still its latest word (a new turn clears it); read once per agent.
    let mut done: HashMap<AgentId, bool> = HashMap::new();
    loop {
        let event = match rx.recv().await {
            Ok(e) => e,
            Err(RecvError::Lagged(n)) => {
                tracing::warn!("the spawn watcher missed {n} events; a finish summary may not have reached its parent");
                continue;
            }
            Err(RecvError::Closed) => return,
        };
        let Some(core) = core.upgrade() else { return };
        if core.is_shutting_down() {
            continue;
        }
        match &event {
            Event::MessageCreated(m) => {
                if let Some((child, parent, summary)) = finish_of(&core, m) {
                    done.insert(child.id, true);
                    save_outcome(&core, child.id, &Outcome { summary: summary.clone(), done: true, ms: now_ms() });
                    tokio::spawn(relay(core.clone(), child, parent, summary));
                }
            }
            Event::MessageFinished { id, room, status: MessageStatus::Complete | MessageStatus::Failed { .. }, .. } => {
                // A media child's answer is its report (it has no finish_task); whether it is one is decided off the
                // watcher's loop, since it may ask the provider for its model list.
                if let Some((child, parent)) = reply_of_child(&core, *id, *room) {
                    // `relay_media` may record a result: the next turn reads it again.
                    done.remove(&child.id);
                    tokio::spawn(relay_media(core.clone(), child, parent, *id));
                }
            }
            Event::AgentUpserted(info) if info.state.lifecycle() == Lifecycle::Busy => {
                // A turn began: whatever it said last is no longer the end of the story.
                let was_done = *done.entry(info.id).or_insert_with(|| outcome_of(&core, info.id).is_some_and(|o| o.done));
                if was_done && let Some(mut o) = outcome_of(&core, info.id) {
                    o.done = false;
                    save_outcome(&core, info.id, &o);
                    done.insert(info.id, false);
                }
            }
            _ => {}
        }
    }
}

/// A child's finish message (author, room and prefix all checked: nobody else's text is relayed).
fn finish_of(core: &Core, m: &Message) -> Option<(AgentInfo, AgentId, String)> {
    let Author::Agent(id) = m.author else { return None };
    let text = m.text();
    let summary = text.strip_prefix(FINISH_PREFIX)?;
    let child = core.agent_info(id).ok()?;
    if child.room != m.room {
        return None;
    }
    let parent = meta_of(core, id).parent?;
    Some((child, parent, clip(summary.trim(), MAX_RELAY_CHARS)))
}

/// Post "`@parent` your helper `@child` finished: ..." in the parent's room and wake the parent with it.
async fn relay(core: Arc<Core>, child: AgentInfo, parent: AgentId, summary: String) {
    let Ok(parent) = core.agent_info(parent) else { return };
    if meta_of(&core, parent.id).fired.is_some() {
        return;
    }
    // After the parent's name come words, not another mention: a leading address block is cut from what the
    // parent reads, and "@child finished" is the part it needs.
    let text = format!("{} your helper {} finished: {summary}", at_name(&parent.spec.name), at_name(&child.spec.name));
    let msg = crate::agents::text_message(parent.category, parent.room, Author::Agent(child.id), &text);
    post_and_wake(&core, &child, &parent, msg).await;
}

/// A finished (or failed) answer of a spawned child in its own room: `(child, parent)`.
fn reply_of_child(core: &Core, id: MessageId, room: Room) -> Option<(AgentInfo, AgentId)> {
    let m = core.store.get_message(id).ok().flatten()?;
    let Author::Agent(aid) = m.author else { return None };
    let child = core.agent_info(aid).ok()?;
    if child.room != room || m.room != room || m.text().starts_with(FINISH_PREFIX) {
        return None;
    }
    let parent = meta_of(core, aid).parent?;
    Some((child, parent))
}

/// A media child's answer to its parent: its files written into the parent's working copy (`generated/<child>/`),
/// the paths and the child's words posted in the parent's room with the files attached, and the parent woken.
async fn relay_media(core: Arc<Core>, child: AgentInfo, parent: AgentId, message: MessageId) {
    if !makes_media(&core, &child.spec.provider, &child.spec.model).await {
        return;
    }
    let Ok(Some(msg)) = core.store.get_message(message) else { return };
    let Ok(parent) = core.agent_info(parent) else { return };
    if meta_of(&core, parent.id).fired.is_some() {
        return;
    }
    let files: Vec<Attachment> = msg.parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.clone()) } else { None }).collect();
    let (dir, root, folder, read_only) = (crate::attachments::dir(&core), parent.workdir.clone(), mention::handle(&child.spec.name), parent.spec.permission_mode == PermissionMode::ReadOnly);
    let to_save = files.clone();
    let saved = tokio::task::spawn_blocking(move || save_files(&dir, &root, &folder, &to_save, read_only)).await.unwrap_or_default();
    if saved.iter().any(|(_, r)| r.is_ok()) {
        core.touch_agent_index(parent.id);
    }

    let words = clip(msg.text().trim(), MAX_RELAY_CHARS);
    let (who, kid) = (at_name(&parent.spec.name), at_name(&child.spec.name));
    let mut text = match (&msg.status, files.is_empty()) {
        (MessageStatus::Failed { error }, _) => format!("{who} your helper {kid} failed: {}", clip(error.trim(), 2000)),
        (_, true) => format!("{who} your helper {kid} finished without a file: {}", if words.is_empty() { "(no answer)" } else { words.as_str() }),
        (_, false) => format!("{who} your helper {kid} finished: {}", if words.is_empty() { "(no text)" } else { words.as_str() }),
    };
    if !saved.is_empty() {
        text.push_str("\n\nFiles in your working copy:");
        for (a, r) in &saved {
            match r {
                Ok(path) => text.push_str(&format!("\n- {path} ({}, {})", a.mime, mlc_protocol::attachment::human_size(a.size))),
                Err(why) => text.push_str(&format!("\n- {}: not saved ({why}); it is attached to this message", a.name)),
            }
        }
    }
    save_outcome(&core, child.id, &Outcome { summary: text.clone(), done: true, ms: now_ms() });
    let mut out = crate::agents::text_message(parent.category, parent.room, Author::Agent(child.id), &text);
    out.parts.extend(files.into_iter().map(|attachment| Part::Attachment { attachment }));
    post_and_wake(&core, &child, &parent, out).await;
}

/// A file name that is safe to create: letters, digits, `.`, `-`, `_`; no leading dot; a short stem, the extension
/// kept.
fn safe_file_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' }).collect();
    let clean = clean.trim_start_matches(['.', '-']);
    let (stem, ext) = match clean.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() && e.len() <= 8 => (s, Some(e)),
        _ => (clean, None),
    };
    let stem: String = stem.chars().take(80).collect();
    let stem = if stem.is_empty() { "file".to_string() } else { stem };
    match ext {
        Some(e) => format!("{stem}.{e}"),
        None => stem,
    }
}

/// `parts` below `root`, created one at a time; anything that is not a plain directory (a symlink planted in the
/// working copy) is refused, and the result must still be inside `root`.
fn plain_dir(root: &std::path::Path, parts: &[&str]) -> std::io::Result<std::path::PathBuf> {
    use std::io::{Error, ErrorKind};
    let root = root.canonicalize()?;
    let mut dir = root.clone();
    for p in parts {
        dir.push(p);
        match std::fs::symlink_metadata(&dir) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return Err(Error::new(ErrorKind::AlreadyExists, format!("{p} in the working copy is not a plain folder"))),
            Err(e) if e.kind() == ErrorKind::NotFound => std::fs::create_dir(&dir)?,
            Err(e) => return Err(e),
        }
    }
    let real = dir.canonicalize()?;
    if !real.starts_with(&root) {
        return Err(Error::new(ErrorKind::PermissionDenied, "the folder leads out of the working copy"));
    }
    Ok(real)
}

/// Write `data` as a new file in `dir`: `name`, else `name-2`, `name-3` ... (never over an existing file or link).
fn write_new(dir: &std::path::Path, name: &str, data: &[u8]) -> std::io::Result<String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s, format!(".{e}")),
        None => (name, String::new()),
    };
    for n in 1..=500u32 {
        let candidate = if n == 1 { name.to_string() } else { format!("{stem}-{n}{ext}") };
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(dir.join(&candidate)) {
            Ok(mut f) => {
                f.write_all(data)?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "too many files of that name"))
}

/// Each attachment written into `root/generated/<folder>/`: the path relative to `root`, or why not.
fn save_files(dir: &std::path::Path, root: &std::path::Path, folder: &str, files: &[Attachment], read_only: bool) -> Vec<(Attachment, std::result::Result<String, String>)> {
    if files.is_empty() {
        return Vec::new();
    }
    let folder = safe_file_name(folder);
    let target = if read_only { Err("you are read-only".to_string()) } else { plain_dir(root, &[GENERATED_DIR, &folder]).map_err(|e| e.to_string()) };
    files
        .iter()
        .map(|a| {
            let r = target.clone().and_then(|t| {
                let (_, data) = crate::attachments::read(dir, &a.id).map_err(|e| e.message)?;
                let name = write_new(&t, &safe_file_name(&a.name), &data).map_err(|e| e.to_string())?;
                Ok(format!("{GENERATED_DIR}/{folder}/{name}"))
            });
            if let Err(why) = &r {
                tracing::warn!("a file of {folder} was not saved into the parent's working copy: {why}");
            }
            (a.clone(), r)
        })
        .collect()
}

/// Show `msg` (posted in the parent's room as the child) and wake the parent with it.
async fn post_and_wake(core: &Arc<Core>, child: &AgentInfo, parent: &AgentInfo, msg: Message) {
    core.publish(Event::MessageCreated(msg.clone()));
    // While quiesced for an update no turn may start. Like an agent's hand-off (`quiesce::hold_forward`), the summary
    // is shown now and the parent is woken at `Resume`; a restart ends the wait with the process.
    while crate::quiesce::is_quiesced(core) {
        if core.is_shutting_down() {
            return;
        }
        tokio::time::sleep(QUIESCED_POLL).await;
    }
    // The same guard as agent-to-agent forwards: a child that finishes in a loop cannot wake its parent in one.
    if !core.may_forward(child.id, parent.id) {
        return;
    }
    let Ok(parent) = core.agent_info(parent.id) else { return };
    let state = core.effective_state(&parent);
    if core.can_take(&parent, &state) {
        core.deliver_existing(&parent, &msg);
        return;
    }
    match core.agent_on(&AgentRef::Id { id: parent.id }, Some(msg.id)).await {
        Ok(AgentSwitch { outcome: SwitchOutcome::Refused { reason }, .. }) => {
            tracing::warn!("{} is offline and could not be brought back for the summary of {}: {reason}", parent.spec.name, child.spec.name)
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("bring {} back for the summary of {}: {}", parent.spec.name, child.spec.name, e.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Daemon, DaemonConfig, DaemonHandle};
    use mlc_protocol::lifecycle::MAX_ONLINE_SETTING;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Once;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(30);

    struct Fixture {
        _dir: tempfile::TempDir,
        daemon: DaemonHandle,
        core: Arc<Core>,
        category: CategoryId,
    }

    fn mock_spec(name: &str) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: Some("high".into()),
            tuning: Default::default(),
        }
    }

    async fn fixture() -> Fixture {
        static HOME: Once = Once::new();
        let dir = tempfile::Builder::new().prefix("mlc-spawn").tempdir().unwrap();
        HOME.call_once(|| {
            let home = tempfile::Builder::new().prefix("mlc-spawn-home").tempdir().unwrap().keep();
            // SAFETY: set once; nothing in this crate's unit tests reads another value.
            unsafe { std::env::set_var("MLC_HOME", home) };
        });
        let project: PathBuf = dir.path().join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let daemon = Daemon::start(cfg).await.expect("daemon starts");
        let core = daemon.core.clone();
        // Key lookups of the code under test must not read the real home.
        core.auth.set_shell_home(Some(dir.path().join("home")));
        let category = match daemon.request(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
            Response::Category(c) => c.id,
            other => panic!("{other:?}"),
        };
        Fixture { _dir: dir, daemon, core, category }
    }

    impl Fixture {
        async fn agent(&self, name: &str) -> AgentInfo {
            let req = Request::SpawnAgent { category: self.category, spec: mock_spec(name), placement: AgentPlacement::NewChannel, initial_prompt: None };
            match self.daemon.request(req).await.unwrap() {
                Response::Agent(a) => a,
                other => panic!("{other:?}"),
            }
        }

        fn set(&self, key: &str, value: serde_json::Value) { self.core.store.set_setting(key, &value).unwrap(); }

        fn history(&self, room: Room) -> Vec<Message> { self.core.history(room, None, 100).unwrap() }

        async fn until(&self, what: &str, mut f: impl FnMut(&Fixture) -> bool) {
            let started = std::time::Instant::now();
            while !f(self) {
                assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    fn ask(task: &str) -> SpawnChild { SpawnChild { name: None, task: task.into(), model: None, effort: None, guardrails: None, memory: vec![] } }

    fn ctx(info: &AgentInfo) -> AgentCtx { AgentCtx::from_info(info) }

    fn refusal(r: Result<ChildInfo>) -> String { r.expect_err("must be refused").to_string() }

    fn said_by(f: &Fixture, room: Room, agent: AgentId) -> bool { f.history(room).iter().any(|m| m.author == Author::Agent(agent)) }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_is_recorded_placed_in_the_spawned_forum_and_given_its_task() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        // The parent's committed work is what the child starts from.
        std::fs::write(parent.workdir.join("note.txt"), "from the parent\n").unwrap();
        let ws = f.core.workspace_for(&ctx(&parent)).await.unwrap();
        ws.commit(Author::Agent(parent.id), "note").await.unwrap().expect("a commit");

        let mut req = ask("Find out why the build is slow.");
        req.name = Some("Scout!".into());
        req.guardrails = Some(GuardrailPreset::Moderate);
        let child = spawn_child(&f.core, &ctx(&parent), req).await.unwrap();
        assert_eq!((child.name.as_str(), child.provider.as_str(), child.model.as_str()), ("scout", "custom:mock", "mock"));

        let info = f.core.agent_info(child.agent).unwrap();
        let meta: AgentMeta = serde_json::from_value(f.core.store.get_setting(&settings::agent_meta(&child.agent)).unwrap().unwrap()).unwrap();
        assert_eq!((meta.parent, meta.depth), (Some(parent.id), 1));
        // The chosen guardrails (the effort is the parent's, clamped to what the model offers: none for the mock).
        assert_eq!(info.spec.tuning.guardrails, Some(GuardrailPreset::Moderate));
        // A thread of the project's forum named "spawned".
        let forum = f.core.store.list_channels(f.category).unwrap().into_iter().find(|c| c.name == "spawned").expect("forum made");
        assert_eq!(forum.kind, ChannelKind::Forum);
        assert_eq!(info.room.channel, forum.id);
        assert!(info.room.thread.is_some());
        assert!(info.workdir.join("note.txt").is_file(), "starts from the parent's branch head");

        // The task arrived from the parent, and the child took a turn on it (the mock echoes).
        f.until("the child's reply", |f| said_by(f, info.room, info.id)).await;
        let task = f.history(info.room).into_iter().find(|m| m.author == Author::Agent(parent.id)).expect("the task message");
        assert!(task.text().starts_with("Task from @boss: Find out why the build is slow."), "{}", task.text());

        // A second spawn reuses the forum.
        spawn_child(&f.core, &ctx(&parent), ask("again")).await.unwrap();
        assert_eq!(f.core.store.list_channels(f.category).unwrap().iter().filter(|c| c.name == "spawned").count(), 1);

        let listed = children(&f.core, &ctx(&parent)).await.unwrap();
        assert_eq!(listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["scout", "helper"]);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_limit_refuses_with_its_own_message() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let c = ctx(&parent);

        f.set(settings::SPAWN_ENABLED, json!(false));
        assert!(refusal(spawn_child(&f.core, &c, ask("x")).await).contains("turned off in Settings"));
        assert!(!enabled(&f.core));
        f.set(settings::SPAWN_ENABLED, json!(true));
        assert!(enabled(&f.core));

        assert!(refusal(spawn_child(&f.core, &c, ask("   ")).await).contains("task is empty"));

        // Depth: max_depth 0 allows nobody; a child of a child at depth 2 is one too many.
        f.set(settings::SPAWN_MAX_DEPTH, json!(0));
        assert!(refusal(spawn_child(&f.core, &c, ask("x")).await).contains("depth limit"));
        f.set(settings::SPAWN_MAX_DEPTH, json!(2));
        let kid = spawn_child(&f.core, &c, ask("level one")).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        let grandkid = spawn_child(&f.core, &ctx(&kid_info), ask("level two")).await.unwrap();
        let grandkid_info = f.core.agent_info(grandkid.agent).unwrap();
        assert!(refusal(spawn_child(&f.core, &ctx(&grandkid_info), ask("level three")).await).contains("depth limit"));

        // Children per agent: the parent has one live child, the limit is one.
        f.set(settings::SPAWN_MAX_CHILDREN, json!(1));
        let msg = refusal(spawn_child(&f.core, &c, ask("x")).await);
        assert!(msg.contains("already has 1 live children (limit 1)"), "{msg}");
        // Another agent has its own count; the project total (2 spawned agents live) caps it.
        let other = f.agent("other").await;
        f.set(settings::SPAWN_MAX_LIVE, json!(2));
        let msg = refusal(spawn_child(&f.core, &ctx(&other), ask("x")).await);
        assert!(msg.contains("2 live spawned agents (limit 2"), "{msg}");
        f.set(settings::SPAWN_MAX_LIVE, json!(3));
        spawn_child(&f.core, &ctx(&other), ask("fits")).await.unwrap();

        // A parent that may not spawn, and one that was fired.
        let mut forbidden = f.agent("careful").await;
        forbidden.spec.tuning.spawn = Some(false);
        f.set(&settings::agent_tuning(&forbidden.id), serde_json::to_value(&forbidden.spec.tuning).unwrap());
        f.set(settings::SPAWN_MAX_LIVE, json!(24));
        assert!(refusal(spawn_child(&f.core, &ctx(&forbidden), ask("x")).await).contains("may not spawn"));
        let fired = f.agent("gone").await;
        let meta = AgentMeta { fired: Some(Fired { reason: "slow".into(), by: None, ms: now_ms() }), ..Default::default() };
        f.set(&settings::agent_meta(&fired.id), serde_json::to_value(meta).unwrap());
        assert!(refusal(spawn_child(&f.core, &ctx(&fired), ask("x")).await).contains("was let go"));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_fired_child_does_not_count_as_live() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        f.set(settings::SPAWN_MAX_CHILDREN, json!(1));
        let kid = spawn_child(&f.core, &ctx(&parent), ask("one")).await.unwrap();
        assert!(refusal(spawn_child(&f.core, &ctx(&parent), ask("two")).await).contains("live children"));
        let meta = AgentMeta { parent: Some(parent.id), depth: 1, fired: Some(Fired { reason: "slow".into(), by: None, ms: now_ms() }), ..Default::default() };
        f.set(&settings::agent_meta(&kid.agent), serde_json::to_value(meta).unwrap());
        spawn_child(&f.core, &ctx(&parent), ask("two")).await.unwrap();
        let listed = children(&f.core, &ctx(&parent)).await.unwrap();
        assert_eq!(listed[0].status, "fired");
        assert_ne!(listed[1].status, "fired");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_finish_summary_reaches_the_parent_with_a_mention_and_wakes_it() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let kid = spawn_child(&f.core, &ctx(&parent), ask("Count the files.")).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        f.until("the child's first turn", |f| said_by(f, kid_info.room, kid_info.id)).await;
        assert_eq!(children(&f.core, &ctx(&parent)).await.unwrap()[0].summary, None);

        // What the actor posts when finish_task ended the child's turn.
        f.core.post_agent_message(&ctx(&kid_info), kid_info.room, &format!("{FINISH_PREFIX}Counted 7 files; none are generated."));
        let relayed = |f: &Fixture| f.history(parent.room).into_iter().find(|m| m.author == Author::Agent(kid_info.id));
        f.until("the summary in the parent's room", |f| relayed(f).is_some()).await;
        assert_eq!(relayed(&f).unwrap().text(), "@boss your helper @helper finished: Counted 7 files; none are generated.");
        // The parent was woken by it: the mock echoes what it receives.
        f.until("the parent's turn on the summary", |f| {
            f.history(parent.room).iter().any(|m| m.author == Author::Agent(parent.id) && m.text().contains("Counted 7 files"))
        })
        .await;
        let listed = children(&f.core, &ctx(&parent)).await.unwrap();
        assert_eq!(listed[0].status, "finished");
        assert_eq!(listed[0].summary.as_deref(), Some("Counted 7 files; none are generated."));

        // The text of an agent nobody spawned, and a prefix in the wrong room, are not relayed.
        let stranger = f.agent("stranger").await;
        f.core.post_agent_message(&ctx(&stranger), stranger.room, &format!("{FINISH_PREFIX}I am nobody's child."));
        f.core.post_agent_message(&ctx(&kid_info), parent.room, &format!("{FINISH_PREFIX}wrong room"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let relays = f.history(parent.room).iter().filter(|m| m.author == Author::Agent(kid_info.id) && m.text().contains("your helper")).count();
        assert_eq!(relays, 1);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_summary_posted_while_quiesced_wakes_the_parent_at_resume() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let kid = spawn_child(&f.core, &ctx(&parent), ask("Count the files.")).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        f.until("the child's first turn", |f| said_by(f, kid_info.room, kid_info.id)).await;
        let parent_answered = |f: &Fixture| f.history(parent.room).iter().any(|m| m.author == Author::Agent(parent.id) && m.text().contains("Counted 7 files"));

        // An update quiesces mlcd while the child finishes: the summary is shown, the parent is not woken yet.
        assert!(matches!(f.daemon.request(Request::Quiesce { deadline_ms: 0 }).await.unwrap(), Response::Quiesced { .. }));
        f.core.post_agent_message(&ctx(&kid_info), kid_info.room, &format!("{FINISH_PREFIX}Counted 7 files."));
        f.until("the summary in the parent's room", |f| f.history(parent.room).iter().any(|m| m.author == Author::Agent(kid_info.id))).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!parent_answered(&f), "no turn starts while quiesced");

        // The activation was refused or rolled back: like a held hand-off, the parent is woken now.
        f.daemon.request(Request::Resume).await.unwrap();
        f.until("the parent's turn on the summary after Resume", parent_answered).await;
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_summary_wakes_a_parent_that_was_turned_off() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let kid = spawn_child(&f.core, &ctx(&parent), ask("Do it.")).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        f.core.turn_off(parent.id, None).await.unwrap();
        f.core.post_agent_message(&ctx(&kid_info), kid_info.room, &format!("{FINISH_PREFIX}All done."));
        f.until("the parent back online and answering", |f| {
            f.core.effective_state(&f.core.agent_info(parent.id).unwrap()).lifecycle().is_online()
                && f.history(parent.room).iter().any(|m| m.author == Author::Agent(parent.id) && m.text().contains("All done."))
        })
        .await;
        f.daemon.shutdown().await;
    }

    #[test]
    fn a_retired_model_id_is_answered_with_its_relatives() {
        let ids = ["aion-labs/aion-3.5", "anthropic/claude-x", "google/gemini-2.5-flash-image", "google/gemini-3.5-flash", "google/gemini-3.5-flash-lite", "openai/gpt-y"];
        let models: Vec<ModelInfo> = ids.iter().map(|id| ModelInfo { provider: ProviderId::OpenRouter, id: id.to_string(), display_name: id.to_string(), context_window: 0, supports_reasoning: false, caps: Default::default() }).collect();
        let got = closest_models(&models, "google/gemini-2.5-flash", 3);
        assert_eq!(got, ["google/gemini-2.5-flash-image", "google/gemini-3.5-flash", "google/gemini-3.5-flash-lite"]);
        assert_eq!(closest_models(&models, "zzz", 2), ["aion-labs/aion-3.5", "anthropic/claude-x"], "nothing alike: the list's order");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_providers_and_models_are_refused_and_known_ones_chosen() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let c = ctx(&parent);
        let with = |m: &str| SpawnChild { model: Some(m.into()), ..ask("x") };
        let msg = refusal(spawn_child(&f.core, &c, with("nonesuch:thing")).await);
        assert!(msg.contains("unknown provider"), "{msg}");
        // A catalog provider nobody configured has no backend.
        let msg = refusal(spawn_child(&f.core, &c, with("hosted:zzz-no-such-provider:m")).await);
        assert!(msg.contains("is not available"), "{msg}");
        let msg = refusal(spawn_child(&f.core, &c, with("custom:mock:gigantic")).await);
        assert!(msg.contains("has no model `gigantic`") && msg.contains("mock"), "{msg}");
        let msg = refusal(spawn_child(&f.core, &c, with("custom:mock")).await);
        assert!(msg.contains("no model"), "{msg}");
        let bad_effort = SpawnChild { effort: Some("very high!".into()), ..ask("x") };
        assert!(refusal(spawn_child(&f.core, &c, bad_effort).await).contains("effort"));
        let bad_memory = SpawnChild { memory: vec!["nope".into()], ..ask("x") };
        assert!(refusal(spawn_child(&f.core, &c, bad_memory).await).contains("memory record id"));
        assert!(children(&f.core, &c).await.unwrap().is_empty(), "a refusal creates nothing");

        // The right provider, a model of its list in other letters, and an effort level.
        let ok = SpawnChild { model: Some("custom:mock:MOCK".into()), effort: Some("Low".into()), ..ask("x") };
        let kid = spawn_child(&f.core, &c, ok).await.unwrap();
        assert_eq!((kid.provider.as_str(), kid.model.as_str()), ("custom:mock", "mock"));
        f.daemon.shutdown().await;
    }

    #[test]
    fn a_model_spec_names_its_provider_even_when_the_provider_has_a_colon() {
        let parent = mock_spec("p");
        let p = |s: &str| parse_model(s, &parent).map(|(p, m)| (p.to_string(), m));
        assert_eq!(p("").unwrap(), ("custom:mock".into(), "mock".into()));
        assert_eq!(p("fast-one").unwrap(), ("custom:mock".into(), "fast-one".into()));
        assert_eq!(p("openrouter:deepseek/deepseek-r1:free").unwrap(), ("openrouter".into(), "deepseek/deepseek-r1:free".into()));
        assert_eq!(p("custom:lab:big").unwrap(), ("custom:lab".into(), "big".into()));
        assert_eq!(p("openai:gpt-5").unwrap(), ("openai".into(), "gpt-5".into()));
        assert!(p("hosted:z-ai").is_err() && p("openai:").is_err() && p("zzz:model").is_err());
        assert!(p(&"m".repeat(300)).is_err() && p("a\nb:c").is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn names_are_sanitized_and_made_unique() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let c = ctx(&parent);
        f.set(settings::SPAWN_MAX_CHILDREN, json!(20));
        f.set(MAX_ONLINE_SETTING, json!(30));
        let named = |n: Option<&str>| SpawnChild { name: n.map(str::to_string), ..ask("x") };
        let long = "long-".repeat(20);
        let mut got = Vec::new();
        for n in [Some("scout"), Some("Scout"), Some("@scout"), Some("Re view: auth (CI)"), Some("chordinator"), Some("!!!"), None, Some(long.as_str())] {
            got.push(spawn_child(&f.core, &c, named(n)).await.unwrap().name);
        }
        assert_eq!(&got[..7], ["scout", "scout-2", "scout-3", "re-view-auth-ci", "helper", "helper-2", "helper-3"]);
        assert!(got[7].chars().count() <= MAX_NAME_CHARS && !got[7].ends_with('-'), "{}", got[7]);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_online_cap_never_turns_the_parent_off_to_make_room() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let other = f.agent("other").await;
        // Two online, cap two: a third needs one idle agent off, and the parent is the least recently active.
        f.set(MAX_ONLINE_SETTING, json!(2));
        tokio::time::sleep(Duration::from_millis(20)).await;
        f.core.activity.touch(&f.core.store, other.id);
        let msg = refusal(spawn_child(&f.core, &ctx(&parent), ask("x")).await);
        assert!(msg.contains("would turn @boss off"), "{msg}");
        assert!(f.core.effective_state(&f.core.agent_info(parent.id).unwrap()).lifecycle().is_online());
        assert!(children(&f.core, &ctx(&parent)).await.unwrap().is_empty());
        // The other agent is the more recent one: the parent is what makes room for its child.
        spawn_child(&f.core, &ctx(&other), ask("fits")).await.unwrap();
        f.daemon.shutdown().await;
    }

    /// `custom:painter` lists one model, `pic`, that makes images and drives no tools; every answer is a PNG and a
    /// line of text.
    struct Painter;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde";

    #[async_trait::async_trait]
    impl mlc_llm::ChatBackend for Painter {
        fn provider(&self) -> ProviderId { ProviderId::Custom("painter".into()) }
        async fn models(&self) -> mlc_llm::LlmResult<Vec<ModelInfo>> {
            let mut pic = ModelInfo { provider: self.provider(), id: "pic".into(), display_name: "Pic".into(), context_window: 32_000, supports_reasoning: false, caps: Default::default() };
            pic.caps.tools = Some(false);
            pic.caps.output_modalities = vec!["image".into(), "text".into()];
            Ok(vec![pic])
        }
        async fn stream(&self, req: mlc_llm::ChatRequest) -> mlc_llm::LlmResult<futures::stream::BoxStream<'static, mlc_llm::LlmResult<mlc_llm::ChatEvent>>> {
            use mlc_llm::ChatEvent as E;
            let asked = req.turns.iter().any(|m| m.content.iter().any(|c| matches!(c, mlc_llm::Content::Text { text } if text.contains("banana"))));
            let events = vec![
                Ok(E::TextDelta { text: if asked { "A ripe banana on a plate.".into() } else { "Nothing to draw.".into() } }),
                Ok(E::Media { mime: "image/png".into(), name: None, data: PNG.to_vec() }),
                Ok(E::Done { stop: mlc_llm::StopReason::EndTurn }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_image_childs_files_land_in_the_parents_working_copy_and_the_parent_is_told_where() {
        let f = fixture().await;
        f.core.backends.write().insert(ProviderId::Custom("painter".into()), mlc_llm::Backend::Chat(Arc::new(Painter)));
        let parent = f.agent("cook").await;
        let req = SpawnChild { name: Some("banana".into()), model: Some("custom:painter:pic".into()), ..ask("Draw a banana for the menu page.") };
        let child = spawn_child(&f.core, &ctx(&parent), req).await.unwrap();
        let info = f.core.agent_info(child.agent).unwrap();
        // The child is told it has no tools and that its files go to the parent (not to call finish_task).
        let task = f.history(info.room).into_iter().find(|m| m.author == Author::Agent(parent.id)).expect("the task message").text();
        assert!(task.contains("You have no tools") && !task.contains("finish_task"), "{task}");

        let report = |f: &Fixture| f.history(parent.room).into_iter().find(|m| m.author == Author::Agent(child.agent) && m.text().contains("Files in your working copy"));
        f.until("the report in the parent's room", |f| report(f).is_some()).await;
        let report = report(&f).unwrap();
        let text = report.text();
        assert!(text.starts_with("@cook your helper @banana finished: A ripe banana on a plate."), "{text}");
        let line = text.lines().find(|l| l.starts_with("- generated/banana/")).unwrap_or_else(|| panic!("no path in {text}"));
        let rel = line.trim_start_matches("- ").split(' ').next().unwrap();
        assert!(rel.ends_with(".png") && line.contains("(image/png, "), "{line}");
        assert_eq!(std::fs::read(parent.workdir.join(rel)).unwrap(), PNG, "the bytes the model sent, as a file in the parent's copy");
        assert!(report.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.mime == "image/png")), "the file is attached too");
        // No bytes in the words a model reads.
        assert!(!text.contains("PNG\r\n") && text.len() < 600, "{text}");
        // The parent was woken with the report (the mock echoes what it got).
        f.until("the parent's turn on the report", |f| f.history(parent.room).iter().any(|m| m.author == Author::Agent(parent.id) && m.text().contains("generated/banana/"))).await;
        let listed = children(&f.core, &ctx(&parent)).await.unwrap();
        assert!(listed.iter().any(|c| c.name == "banana"), "{listed:?}");

        // A second picture never overwrites the first; a planted link is not followed.
        let dir = parent.workdir.join("generated/banana");
        let before: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        let stored = crate::attachments::add_as(&crate::attachments::dir(&f.core), AttachmentSource::Bytes { name: before[0].to_string_lossy().into_owned(), data: PNG.to_vec() }, 1 << 20, Some("image/png")).unwrap();
        let again = save_files(&crate::attachments::dir(&f.core), &parent.workdir, "banana", std::slice::from_ref(&stored), false);
        let path = again[0].1.clone().unwrap();
        assert_ne!(std::path::Path::new(&path).file_name().unwrap(), before[0].as_os_str(), "a new name: {path}");
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), parent.workdir.join("generated/evil")).unwrap();
        let refused = save_files(&crate::attachments::dir(&f.core), &parent.workdir, "evil", &[stored], false);
        assert!(refused[0].1.as_ref().is_err_and(|e| e.contains("not a plain folder")), "{refused:?}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        f.daemon.shutdown().await;
    }
}
