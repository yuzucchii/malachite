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
//!   the paths and the prompt (the files are attached too, so a parent that sees images sees them), DECISIONS 224.
//! * **Requests** (`ask_child`, and `spawn_agent` on an image model): the parent's words and working-copy files go to
//!   a child of its own as a message in the child's room, handed over with `deliver` (an offline child is brought
//!   online). An image child's requests are kept in a ledger and answered one version at a time; the files are named
//!   `save_as` or `generated/<child>/<NNN>[-vK].<ext>`, and one report per request goes back (the tool's result when
//!   the parent waits). A second `spawn_agent` on the same image model asks the child the parent already has. See
//!   "requests to a child" below.

use crate::core::Core;
use crate::lifecycle::{is_builtin, is_builtin_name};
use crate::routing::at_name;
use anyhow::{Result, anyhow, bail};
use mlc_agent::AgentCtx;
use mlc_protocol::mention::{self, MentionRole, MentionedAgent};
use mlc_protocol::tuning::{settings, ASK_WAIT_DEFAULT_S, MAX_REQUEST_FILES, MAX_VARIANTS};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::broadcast::error::RecvError;

/// What the actor posts when `finish_task` ended a turn (`mlc-agent` `actor.rs`); the summary follows.
const FINISH_PREFIX: &str = "**Task finished.** ";
/// Is this the message that says an agent finished its task?
pub(crate) fn is_finish(text: &str) -> bool { text.starts_with(FINISH_PREFIX) }

/// The message that ends a task, as the actor posts it.
pub(crate) fn finish_text(summary: &str) -> String { format!("{FINISH_PREFIX}{summary}") }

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

/// Another agent (or a workflow) waits for the finish of the turn `id` began at `since`, and the watcher has seen none.
pub(crate) fn owes_finish(core: &Core, id: AgentId, since: Millis) -> bool { meta_of(core, id).parent.is_some() && outcome_of(core, id).is_none_or(|o| o.ms < since) }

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
pub(crate) fn has_usable_key(core: &Core, provider: &ProviderId) -> bool {
    match provider {
        ProviderId::ClaudeCode | ProviderId::Custom(_) => true,
        // ADK agents run on the Google sign-in and the local runtime, never a key (gemini.md §9).
        p if crate::adk::is_adk(p) => matches!(crate::adk::auth_state(&core.cfg, &core.auth), AuthState::SignedIn { .. }),
        p if p.is_grok_cli() => crate::grok::usable(),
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
pub(crate) async fn resolve_model(core: &Core, provider: &ProviderId, wanted: &str) -> Result<String> {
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
pub(crate) async fn makes_media(core: &Core, provider: &ProviderId, model: &str) -> bool {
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

pub(crate) fn clean_effort(effort: Option<&str>) -> Result<Option<String>> {
    let Some(e) = effort.map(str::trim).filter(|e| !e.is_empty()) else { return Ok(None) };
    if e.chars().count() > 32 || !e.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
        bail!("`effort` is not an effort level: use none, low, medium, high, xhigh or max");
    }
    if is_pragma(Some(e)) {
        bail!("`effort` cannot be pragma: only the owner puts an agent on Pragma, and an agent you start does not start agents of its own. Use none, low, medium, high, xhigh or max");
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
    let counted = core.counted_online(None);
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

/// A child's tuning. The key and routing belong to the provider they were chosen for; speed to the model.
fn child_tuning(parent: &AgentTuning, same_provider: bool, same_model: bool, guardrails: Option<GuardrailPreset>, spawn: Option<bool>) -> AgentTuning {
    AgentTuning {
        guardrails,
        speed: parent.speed.filter(|_| same_model),
        compact: None,
        key: parent.key.clone().filter(|_| same_provider),
        route: parent.route.clone().filter(|_| same_provider),
        spawn,
        // A soul is a person's own: a child starts without one.
        soul: None,
    }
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
    let variants = variant_count(req.variants)?;
    if req.files.len() > MAX_REQUEST_FILES {
        bail!("at most {MAX_REQUEST_FILES} files can go with one request ({} given)", req.files.len());
    }
    let save_as = req.save_as.as_deref().map(check_save_as).transpose()?;

    let one_at_a_time = SPAWN_LOCK.lock().await;
    let parent = core.agent_info(ctx.agent).map_err(|e| anyhow!("{}", e.message))?;
    let parent_meta = meta_of(core, parent.id);
    let me = at_name(&parent.spec.name);
    if parent_meta.fired.is_some() {
        bail!("{me} was let go and may not spawn agents");
    }
    if parent_meta.workflow.is_some() {
        bail!("{me} does one task of a workflow and may not start agents: do your task yourself, and say in finish_task what is left");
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

    // Provider, model, effort: the parent's unless told otherwise. The agents of one on Pragma run on the model the owner
    // chose in Settings; a named model that makes media is used as asked (docs/specs/pragma.md §2).
    let asked = req.model.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let (mut provider, mut wanted) = parse_model(asked.unwrap_or(""), &parent.spec)?;
    let mut note = None;
    if crate::pragma::is_on(core, &parent) && (asked.is_none() || !makes_media(core, &provider, &wanted).await) {
        let (p, m) = crate::pragma::worker_model(core, &parent).await.map_err(|e| anyhow!("{e}"))?;
        if let Some(a) = asked.filter(|_| p != provider || !m.eq_ignore_ascii_case(&wanted)) {
            note = Some(format!("The owner chose the model of your agents ({p}:{m}): {a} was not used."));
        }
        (provider, wanted) = (p, m);
    }
    if core.backend(&provider).is_none() {
        let mut known: Vec<String> = core.backends.read().keys().map(|p| p.to_string()).collect();
        known.sort();
        bail!("provider `{provider}` is not available (it has no key, or there is no such provider); available: {}", known.join(", "));
    }
    if !has_usable_key(core, &provider) {
        if crate::adk::is_adk(&provider) {
            bail!("provider `{provider}` cannot run yet: {}", crate::adk::note(core));
        }
        if provider.is_grok_cli() {
            bail!("provider `{provider}` cannot run yet: {}", crate::grok::note());
        }
        bail!("provider `{provider}` has no usable API key: add one under Settings > Providers, or pick another provider");
    }
    let same_provider = provider == parent.spec.provider;
    let model = if same_provider && wanted == parent.spec.model { wanted } else { resolve_model(core, &provider, &wanted).await? };
    let same_model = same_provider && model == parent.spec.model;
    let media = makes_media(core, &provider, &model).await;
    if !media && (save_as.is_some() || variants > 1 || req.remove_background == Some(true)) {
        bail!("save_as, variants and remove_background are for agents on a model that makes images; {provider}:{model} is not one");
    }
    let files = store_files(core, ctx, &req.files).await?;
    let opts = RequestOpts { text: task.to_string(), files, save_as, variants, cut: req.remove_background == Some(true), memory: memory.clone() };
    let wait = req.wait.unwrap_or(media);

    // One image agent per model is enough: a second spawn on the same model (with no other name) is the next request
    // to the one the parent already has, so its references, names and history stay in one place.
    if media && let Some((kid, _)) = family
        .iter()
        .filter(|(a, m)| m.parent == Some(parent.id) && m.fired.is_none() && a.spec.provider == provider && a.spec.model == model)
        .filter(|(a, _)| req.name.as_deref().is_none_or(|n| mention::matches(&a.spec.name, n)))
        .max_by_key(|(a, m)| (is_live(core, a, m), a.created_ms))
    {
        let kid = kid.clone();
        drop(one_at_a_time);
        tracing::info!("agent {} ({:?}) asked its image agent {} again instead of spawning another", parent.spec.name, parent.id, kid.spec.name);
        return Ok(ask_media(core, &parent, &kid, opts, false, wait.then_some(ASK_WAIT_DEFAULT_S)).await.info);
    }
    // The agents of a running workflow have limits of their own (`workflow::room`).
    let counts = |a: &AgentInfo, m: &AgentMeta| is_live(core, a, m) && !(m.workflow.is_some() && crate::workflow::room::employs(core, a.id));
    let mine = family.iter().filter(|(a, m)| m.parent == Some(parent.id) && counts(a, m)).count();
    if mine >= usize::from(lim.max_children) {
        bail!(
            "{me} already has {mine} live children (limit {}): wait for their summaries, or let one go with fire_child; list_children shows them",
            lim.max_children
        );
    }
    let live = family.iter().filter(|(a, m)| counts(a, m)).count();
    if live >= usize::from(lim.max_live) {
        bail!("this project already has {live} live spawned agents (limit {}, agents.spawn.max_live): wait for some to finish", lim.max_live);
    }
    let tuning = child_tuning(&parent_tuning, same_provider, same_model, req.guardrails, None);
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
        // A child never inherits Pragma: without an effort of its own it runs at its model's default.
        reasoning_effort: effort.or_else(|| parent.spec.reasoning_effort.clone().filter(|e| !is_pragma(Some(e)))),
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
    let meta = AgentMeta { parent: Some(parent.id), depth: parent_meta.depth.saturating_add(1), ..Default::default() };
    let child = core
        .spawn_agent_for(parent.category, spec, placement, None, false, Some(parent.branch.clone()), meta)
        .await
        .map_err(|e| anyhow!("{}", e.message))?;

    tracing::info!("agent {} ({:?}) spawned {} ({:?}) as {provider}:{model}", parent.spec.name, parent.id, child.spec.name, child.id);
    if media {
        // Its task is its first request: references, names, versions and the wait work as for ask_child.
        drop(one_at_a_time);
        return Ok(ask_media(core, &parent, &child, opts, true, wait.then_some(ASK_WAIT_DEFAULT_S)).await.info);
    }
    let text = format!(
        "Task from {me}: {task}{}\n\nYou were started by {me} from its branch `{}` (its last commit; uncommitted work is not in your copy). When you are done, call finish_task: your summary goes to {me}.",
        attached_line(&opts.files),
        parent.branch
    );
    let mut msg = crate::agents::text_message(child.category, child.room, Author::Agent(parent.id), &text);
    msg.parts.extend(opts.files.iter().cloned().map(|attachment| Part::Attachment { attachment }));
    let n = next_request_number(core, child.id);
    let rx = wait.then(|| finish_waiter(child.id, n, msg.id));
    core.publish(Event::MessageCreated(msg.clone()));
    let named = vec![MentionedAgent { id: child.id, name: child.spec.name.clone() }];
    if !core.deliver(&child, &msg, &text, MentionRole::Delegated { by: parent.id }, named, memory) {
        drop_finish_waiter(child.id, n);
        bail!(
            "{} was created but could not take its task (it stopped, or the daemon is about to restart); look at its room and send the task again",
            at_name(&child.spec.name)
        );
    }
    drop(one_at_a_time);
    let info = ChildInfo { agent: child.id, name: child.spec.name.clone(), provider: provider.to_string(), model, status: "working".into(), summary: None, note };
    let Some(rx) = rx else { return Ok(info) };
    let report = wait_for_worker(core, &child, n, rx, ASK_WAIT_DEFAULT_S).await;
    let text = if report.complete {
        report.words.clone()
    } else {
        format!("Not finished after {ASK_WAIT_DEFAULT_S} s: its summary will come as a message.")
    };
    Ok(waited_info(info, &report, text))
}

// ──────────────────────────────── a workflow's workers ───────────────────────────

/// The worker of one workflow task (docs/specs/pragma.md §4.3).
pub(crate) struct WorkerSpec {
    pub workflow: WorkflowId,
    /// The task's name; the worker gets it as its own (`-2` ... when it is taken).
    pub task: String,
    pub provider: ProviderId,
    pub model: String,
    pub effort: Option<String>,
    pub guardrails: Option<GuardrailPreset>,
    /// The branch its own starts from; `None`: the orchestrator's.
    pub from: Option<String>,
}

/// Why there is no worker.
pub(crate) enum NoWorker {
    /// Not now: a restart for an update, spawning turned off. Try again later.
    Room(String),
    Failed(String),
}

/// What the owner always allows an orchestrator, the agents of its workflow may too: he is not asked once for each of forty.
pub(crate) fn act_for_orchestrator(policy: &mlc_policy::Policy, agent: &AgentInfo) {
    if let (Some(_), Some(orchestrator)) = (&agent.meta.workflow, agent.meta.parent) {
        policy.act_for(agent.id, orchestrator);
    }
}

/// Create the worker of a workflow task: a thread in the "spawned" forum and a branch made from the orchestrator's
/// branch. It is recorded as that task's worker and gets no message here (the engine saves who it is first). It may
/// not start agents, and no limit but the workflow's counts it (`workflow::room`, asked before this).
pub(crate) async fn spawn_worker(core: &Arc<Core>, owner: AgentId, w: WorkerSpec) -> std::result::Result<AgentInfo, NoWorker> {
    let room = |why: String| Err(NoWorker::Room(why));
    let failed = |why: String| Err(NoWorker::Failed(why));
    if crate::quiesce::is_quiesced(core) {
        return room(crate::quiesce::REFUSAL.to_string());
    }
    let effort = clean_effort(w.effort.as_deref()).map_err(|e| NoWorker::Failed(e.to_string()))?;
    let _one_at_a_time = SPAWN_LOCK.lock().await;
    let lim = limits(core);
    if !lim.enabled || lim.max_depth == 0 {
        return room(format!("spawning agents is turned off in Settings ({})", settings::SPAWN_ENABLED));
    }
    let parent = core.agent_info(owner).map_err(|e| NoWorker::Failed(e.message))?;
    let parent_meta = meta_of(core, parent.id);
    let me = at_name(&parent.spec.name);
    if parent_meta.fired.is_some() {
        return failed(format!("{me} was let go"));
    }
    let parent_tuning = tuning_of(core, &parent);
    if parent_tuning.spawn == Some(false) {
        return room(format!("{me} may not spawn agents (turned off in its settings)"));
    }
    if core.backend(&w.provider).is_none() {
        return failed(format!("provider `{}` is not available", w.provider));
    }
    if !has_usable_key(core, &w.provider) {
        return failed(format!("provider `{}` has no usable API key or sign-in", w.provider));
    }
    let same_provider = w.provider == parent.spec.provider;
    let same_model = same_provider && w.model == parent.spec.model;
    let name = unique_name(core, parent.category, Some(&w.task));
    let spec = AgentSpec {
        name: name.clone(),
        provider: w.provider,
        model: w.model,
        system_prompt: None,
        permission_mode: parent.spec.permission_mode,
        reasoning_effort: effort,
        tuning: child_tuning(&parent_tuning, same_provider, same_model, w.guardrails, Some(false)),
    };
    let placement = match forum_of(core, parent.category) {
        Some(forum) => AgentPlacement::NewForumThread { forum, title: name },
        None => AgentPlacement::NewChannel,
    };
    // What it is for is stored with it: a crash leaves either no worker, or one the next mlcd finds and uses.
    let meta = AgentMeta {
        parent: Some(parent.id),
        depth: parent_meta.depth.saturating_add(1),
        workflow: Some(WorkflowRole { id: w.workflow.clone(), task: w.task.clone() }),
        ..Default::default()
    };
    let worker = core.spawn_agent_for(parent.category, spec, placement, None, false, Some(w.from.clone().unwrap_or_else(|| parent.branch.clone())), meta).await.map_err(|e| match e.code {
        ErrorCode::Conflict => NoWorker::Room(e.message),
        _ => NoWorker::Failed(e.message),
    })?;
    act_for_orchestrator(&core.policy, &worker);
    tracing::info!("workflow {}: {} ({:?}) is the worker of task {}, on {}:{}", w.workflow, worker.spec.name, worker.id, w.task, worker.spec.provider, worker.spec.model);
    Ok(worker)
}

/// This message is in its room (or that cannot be read now). One that was chosen and not posted yet is not.
pub(crate) fn was_posted(core: &Core, message: MessageId) -> bool { !matches!(core.store.get_message(message), Ok(None)) }

/// The summary of the last task `info` finished, as its room has it (with `after`: since that message, so none while that
/// is not posted).
pub(crate) fn last_finish(core: &Core, info: &AgentInfo, after: Option<MessageId>) -> Option<String> {
    if after.is_some_and(|a| !was_posted(core, a)) {
        return None;
    }
    let msgs = core.history(info.room, None, 100).ok()?;
    let m = msgs.iter().rev().take_while(|m| Some(m.id) != after).find(|m| m.author == Author::Agent(info.id) && m.text().starts_with(FINISH_PREFIX))?;
    m.text().strip_prefix(FINISH_PREFIX).map(|s| clip(s.trim(), MAX_RELAY_CHARS))
}

// ──────────────────────────────── requests to a child ───────────────────────────
//
// `ask_child` (and `spawn_agent` on a model that makes images) sends a child a request: a message in the child's room,
// authored by the parent, with the parent's files attached, handed over by `deliver` (so the files reach the model)
// and the child brought online first when it was turned off. An image child's requests wait in a per-child ledger
// and are handed over one at a time, one version (variant) at a time: the child's answer to the request in hand is
// recognised when it is created (the actor's current input, [`note_answer`]), its files are saved under the request's
// names, and when every version is in, one report goes to the parent: as the tool's result when it waits (the report is then only
// shown in its room), else as a message that wakes it. A report that answers the parent's own request is not counted
// against the forward limit (it cannot loop). Every change of the ledger is stored (`spawn.requests.<child>`, [`keep`]):
// after a restart or a crash the requests go on where they were ([`restore_requests`], [`resume_requests`]). Only the
// waits are over then, so the report comes as a message. A request that is reported as not done is not done later: it is
// taken back from the child's hold and from what the child was asked ([`take_back`]).

/// The start of what an image child is told after each request; the prompt shown to people leaves it out.
const MEDIA_SUFFIX_START: &str = "You have no tools: answer with the file itself";
/// Longest prompt repeated with a report.
const PROMPT_CHARS: usize = 500;

fn media_suffix(me: &str) -> String {
    format!(
        "{MEDIA_SUFFIX_START} (the image, or the audio or video asked for) and one short line about it. Every file in your answer is saved into {me}'s working copy and {me} is told where."
    )
}

/// A request, checked: the words, the stored files, where results go, how many versions.
#[derive(Serialize, Deserialize)]
struct RequestOpts {
    text: String,
    files: Vec<Attachment>,
    save_as: Option<String>,
    variants: u8,
    cut: bool,
    memory: Vec<MemoryId>,
}

/// One request to an image child in the ledger.
#[derive(Serialize, Deserialize)]
struct Pending {
    n: u32,
    parent: AgentId,
    parent_name: String,
    category: CategoryId,
    room: Room,
    /// `spawn_agent`'s task ("Task from"), else "Request N from".
    first: bool,
    opts: RequestOpts,
    /// Versions handed over so far.
    sent: u8,
    /// The request message of the version in hand, and the child's answer to it once it was created.
    asked: Option<MessageId>,
    reply: Option<MessageId>,
    /// Being handed over (the child may be coming online): a stop seen meanwhile is not a failure.
    #[serde(skip)]
    delivering: bool,
    /// The child waits for a limit in the middle of the version in hand; what it answers when it goes on counts.
    paused: bool,
    /// The child was let go: report what there is.
    abandoned: bool,
    saved: Vec<SavedFile>,
    attachments: Vec<Attachment>,
    failed: Vec<String>,
    words: Vec<String>,
    notes: Vec<String>,
    /// The message of its report, chosen before it is posted: one that is posted already is not made again.
    #[serde(default)]
    report: Option<MessageId>,
    #[serde(skip)]
    waiter: Option<tokio::sync::oneshot::Sender<(ChildReport, String)>>,
}

impl Pending {
    fn label(&self, k: u8) -> String { if self.opts.variants > 1 { format!("version {k}: ") } else { String::new() } }
}

type Ledger = HashMap<AgentId, std::collections::VecDeque<Pending>>;
static LEDGER: std::sync::LazyLock<Mutex<Ledger>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// The stored ledgers: `spawn.requests.<child>`.
const REQUESTS_PREFIX: &str = "spawn.requests.";
/// A ledger is read and stored as one step, so that an older one never replaces a newer one. Taken before [`LEDGER`].
static KEPT: Mutex<()> = Mutex::new(());

/// Store the child's ledger as it is now.
fn keep(core: &Core, child: AgentId) {
    let _one = KEPT.lock();
    let rows = LEDGER.lock().get(&child).filter(|q| !q.is_empty()).map(|q| serde_json::to_value((child, q)));
    let key = format!("{REQUESTS_PREFIX}{child}");
    let stored = match rows {
        Some(v) => v.map_err(mlc_store::StoreError::from).and_then(|v| core.store.set_setting(&key, &v)),
        None => core.store.delete_setting(&key).map(|_| ()),
    };
    if let Err(e) = stored {
        tracing::warn!("the open requests to {child:?} could not be stored (a restart would lose them): {e}");
    }
}

/// Parents waiting for a worker child's finish summary: (request number, the request message, where it goes). Only
/// the finish of the turn that answered that request message resolves it.
type FinishWaiters = HashMap<AgentId, Vec<(u32, MessageId, tokio::sync::oneshot::Sender<String>)>>;
static FINISH_WAITERS: std::sync::LazyLock<Mutex<FinishWaiters>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// For each worker with a waiter: the input of the turn each finish summary was posted in (its text, the message the
/// turn answered), noted when the summary is posted, while the turn's input is still set.
type FinishInputs = HashMap<AgentId, std::collections::VecDeque<(String, Option<MessageId>)>>;
static FINISH_INPUTS: std::sync::LazyLock<Mutex<FinishInputs>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// Wakes of a parent by reports to its own requests it did not wait for, per (child, parent): at most
/// [`REQUEST_WAKE_MAX`] within [`REQUEST_WAKE_WINDOW`], so that a parent that asks again on every report cannot loop
/// forever on paid generations.
type RequestWakes = HashMap<(AgentId, AgentId), std::collections::VecDeque<std::time::Instant>>;
static REQUEST_WAKES: std::sync::LazyLock<Mutex<RequestWakes>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
const REQUEST_WAKE_MAX: usize = 10;
const REQUEST_WAKE_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
/// Request numbers are read and written as one step.
static SEQ_LOCK: Mutex<()> = Mutex::new(());

fn requests_key(id: AgentId) -> String { format!("agent.{id}.requests") }

/// The next request number of `child` (from 1; kept across restarts, so names never repeat).
fn next_request_number(core: &Core, child: AgentId) -> u32 {
    let _one = SEQ_LOCK.lock();
    let n = core.store.get_setting(&requests_key(child)).ok().flatten().and_then(|v| v.as_u64()).unwrap_or(0).min(u32::MAX as u64 - 1) as u32 + 1;
    if let Err(e) = core.store.set_setting(&requests_key(child), &serde_json::json!(n)) {
        tracing::warn!("record the request count of {child:?}: {e}");
    }
    n
}

fn variant_count(v: Option<u8>) -> Result<u8> {
    match v {
        None => Ok(1),
        Some(n) if (1..=MAX_VARIANTS).contains(&n) => Ok(n),
        Some(n) => bail!("variants must be 1 to {MAX_VARIANTS} (got {n})"),
    }
}

/// `save_as`, checked: a path inside the working copy (relative, no `..`, no hidden folders such as `.git`), its file
/// name made safe. Returned with `/` between the parts.
fn check_save_as(p: &str) -> Result<String> {
    let p = p.trim();
    if p.is_empty() {
        bail!("save_as is empty: give a path in your working copy, like art/eye.png");
    }
    if p.starts_with('/') || p.starts_with('~') {
        bail!("save_as must be a path inside your working copy, relative like art/eye.png (got {})", clip(p, 80));
    }
    if p.chars().count() > 300 || p.chars().any(char::is_control) || p.contains('\\') {
        bail!("save_as is not a usable path: write it like art/eye.png");
    }
    let parts: Vec<&str> = p.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    let Some((file, dirs)) = parts.split_last() else { bail!("save_as names no file: write it like art/eye.png") };
    if parts.contains(&"..") || dirs.iter().any(|d| d.starts_with('.')) {
        bail!("save_as may not use `..` or hidden folders such as .git: {}", clip(p, 80));
    }
    let name = safe_file_name(file);
    Ok(dirs.iter().copied().chain(std::iter::once(name.as_str())).collect::<Vec<_>>().join("/"))
}

/// Store the parent's files (working-copy paths) as attachments, with every check `send_media` makes.
async fn store_files(core: &Arc<Core>, ctx: &AgentCtx, paths: &[String]) -> Result<Vec<Attachment>> {
    if paths.len() > MAX_REQUEST_FILES {
        bail!("at most {MAX_REQUEST_FILES} files can go with one request ({} given)", paths.len());
    }
    for p in paths {
        crate::builds::reach(core, ctx, &ctx.workdir.join(p.trim())).await?;
    }
    let (c, x, paths) = (core.clone(), ctx.clone(), paths.to_vec());
    tokio::task::spawn_blocking(move || {
        paths.iter().map(|p| crate::media::store_workspace_file(&c, &x, p, None).map(|(a, _)| a).map_err(|e| anyhow!("files: {e}"))).collect::<Result<Vec<_>>>()
    })
    .await
    .map_err(|e| anyhow!("files could not be read: {e}"))?
}

/// "Attached: a.png, b.png (...)" after a request's words, or nothing.
fn attached_line(files: &[Attachment]) -> String {
    if files.is_empty() {
        return String::new();
    }
    format!("\n\nAttached: {} (references to work from).", files.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", "))
}

/// The message version `k` of request `p` is.
fn request_text(p: &Pending, k: u8) -> String {
    let me = at_name(&p.parent_name);
    let head = if p.first { format!("Task from {me}: ") } else { format!("Request {} from {me}: ", p.n) };
    let version = if p.opts.variants > 1 { format!("\n\n{}", mlc_protocol::tuning::version_line(k, p.opts.variants)) } else { String::new() };
    format!("{head}{}{version}{}\n\n{}", p.opts.text, attached_line(&p.opts.files), media_suffix(&me))
}

/// The parent's words of a request or task message, on one line (the daemon's framing taken off), for "Prompt: ".
fn prompt_of(text: &str) -> String {
    let mut t = text;
    for cut in [MEDIA_SUFFIX_START, "You were started by ", "\n\nVersion ", "\n\nAttached: "] {
        if let Some(i) = t.find(cut) {
            t = &t[..i];
        }
    }
    let t = t.trim();
    let t = match t.split_once(" from @") {
        Some((head, rest)) if (head == "Task" || head.strip_prefix("Request ").is_some_and(|n| n.parse::<u32>().is_ok())) => {
            rest.split_once(": ").map_or(rest, |(_, words)| words)
        }
        _ => t,
    };
    clip(&t.split_whitespace().collect::<Vec<_>>().join(" "), PROMPT_CHARS)
}

/// The prompt an answer outside of the ledger replies to: what its turn was for, else the latest message before it in
/// the child's room that is not the child's own.
fn prompt_before(core: &Core, room: Room, reply: MessageId, child: AgentId) -> Option<String> {
    let input = answered(child, reply).and_then(|id| core.store.get_message(id).ok().flatten());
    if let Some(m) = input.filter(|m| m.author != Author::System) {
        return Some(prompt_of(&m.text())).filter(|p| !p.is_empty());
    }
    let msgs = core.history(room, Some(reply), 20).ok()?;
    msgs.iter().rev().find(|m| m.author != Author::Agent(child) && !matches!(m.author, Author::System)).map(|m| prompt_of(&m.text())).filter(|p| !p.is_empty())
}

/// One line of a report for a saved file: `- path (image/png, 864×1184, no transparency, 1.1 MB)`.
fn file_line(f: &SavedFile) -> String {
    let mut parts = vec![f.mime.clone()];
    if f.width > 0 && f.height > 0 {
        parts.push(format!("{}×{}", f.width, f.height));
    }
    match f.alpha {
        Some(true) => parts.push("has transparency".into()),
        Some(false) => parts.push("no transparency".into()),
        None => {}
    }
    parts.push(mlc_protocol::attachment::human_size(f.size));
    let mut s = format!("- {} ({})", f.path, parts.join(", "));
    if let Some(raw) = &f.raw_path {
        s.push_str(&format!("; the uncut original is {raw}"));
    }
    s
}

/// What an image child's request gave: the report, and the child as `spawn_agent` shows it.
struct Asked {
    info: ChildInfo,
    report: ChildReport,
}

/// The child as a caller that waited sees it: finished with the report as its summary, or still working.
fn waited_info(info: ChildInfo, report: &ChildReport, text: String) -> ChildInfo {
    ChildInfo { status: if report.complete { "finished".into() } else { "working".into() }, summary: Some(text), ..info }
}

fn empty_report(info: ChildInfo, n: u32) -> ChildReport {
    ChildReport { child: info, request: n, complete: false, files: Vec::new(), failed: Vec::new(), words: String::new(), attachments: Vec::new(), pending: 0, worker: false }
}

/// The child as `list_children` shows it, read now.
fn fresh_info(core: &Core, child: &AgentInfo) -> ChildInfo {
    let info = core.agent_info(child.id).unwrap_or_else(|_| child.clone());
    child_info(core, &info, &meta_of(core, child.id))
}

/// Queue a request to an image child, hand it over when it is its turn, and wait for the report when `wait` (seconds).
async fn ask_media(core: &Arc<Core>, parent: &AgentInfo, child: &AgentInfo, opts: RequestOpts, first: bool, wait: Option<u32>) -> Asked {
    let n = next_request_number(core, child.id);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let pending = Pending {
        n,
        parent: parent.id,
        parent_name: parent.spec.name.clone(),
        category: child.category,
        room: child.room,
        first,
        opts,
        sent: 0,
        asked: None,
        reply: None,
        delivering: false,
        paused: false,
        abandoned: false,
        saved: Vec::new(),
        attachments: Vec::new(),
        failed: Vec::new(),
        words: Vec::new(),
        notes: Vec::new(),
        report: None,
        waiter: wait.map(|_| tx),
    };
    LEDGER.lock().entry(child.id).or_default().push_back(pending);
    // In a task of its own: the parent may be stopped while the child comes online, and then this function is gone.
    let moved = tokio::spawn({
        let (core, id) = (core.clone(), child.id);
        async move { advance(&core, id).await }
    });
    if let Err(e) = moved.await {
        tracing::warn!("handing request {n} to {:?}: {e}", child.id);
    }
    let Some(secs) = wait else {
        let info = ChildInfo { status: "working".into(), summary: None, ..fresh_info(core, child) };
        return Asked { report: empty_report(info.clone(), n), info };
    };
    let mut rx = rx;
    let got = match tokio::time::timeout(std::time::Duration::from_secs(secs.into()), &mut rx).await {
        Ok(Ok(r)) => Some(r),
        Ok(Err(_)) => None,
        Err(_) => {
            // Closed first: a report sent from now on falls back to a message that wakes the parent.
            rx.close();
            rx.try_recv().ok()
        }
    };
    match got {
        Some((report, text)) => Asked { info: waited_info(report.child.clone(), &report, text), report },
        None => {
            let mut report = empty_report(fresh_info(core, child), n);
            let mut why = format!("Not finished after {secs} s: {} is still on request {n}", at_name(&child.spec.name));
            if let Some(p) = LEDGER.lock().get(&child.id).and_then(|q| q.iter().find(|p| p.n == n)) {
                report.files = p.saved.clone();
                report.attachments = p.attachments.clone();
                report.failed = p.failed.clone();
                report.words = p.words.join("\n");
                // Versions not answered yet: the one in hand (if any) and those not handed over.
                let answered = p.sent.saturating_sub(u8::from(p.asked.is_some()));
                report.pending = p.opts.variants.saturating_sub(answered).max(1);
                if p.paused {
                    why = format!("Not finished: {} waits for a limit of its provider and goes on with request {n} by itself", at_name(&child.spec.name));
                }
            }
            let text = format!("{why}; its report will come as a message.");
            Asked { info: ChildInfo { status: "working".into(), summary: Some(text), ..report.child.clone() }, report }
        }
    }
}

/// Does the agent have requests that are not reported yet?
pub(crate) fn has_requests(child: AgentId) -> bool { LEDGER.lock().get(&child).is_some_and(|q| !q.is_empty()) }

/// Hand `msg` to the child as its parent's request, bringing it online first when it is not. After a failed turn its
/// actor still runs, and may have more to do: it is not started again.
async fn deliver_to_child(core: &Arc<Core>, child: AgentId, parent: AgentId, msg: &Message, memory: Vec<MemoryId>) -> std::result::Result<(), String> {
    if meta_of(core, child).fired.is_some() {
        return Err("it was let go".into());
    }
    if core.agent_rt(child).is_none_or(|rt| !rt.handle.is_alive()) {
        match core.agent_on(&AgentRef::Id { id: child }, None).await {
            Ok(AgentSwitch { outcome: SwitchOutcome::Refused { reason }, .. }) => return Err(reason),
            Ok(_) => {}
            Err(e) => return Err(e.message),
        }
    }
    let info = core.agent_info(child).map_err(|e| e.message)?;
    let named = vec![MentionedAgent { id: info.id, name: info.spec.name.clone() }];
    if !core.deliver(&info, msg, &msg.text(), MentionRole::Delegated { by: parent }, named, memory) {
        return Err("it stopped, or the daemon is about to restart".into());
    }
    let hold = core.agent_info(child).ok().and_then(|i| i.meta.hold);
    if hold.is_some_and(|h| h.queued.len() >= mlc_protocol::usage::MAX_QUEUED && !h.queued.contains(&msg.id)) {
        return Err(format!("it waits for a limit and already has {} messages waiting", mlc_protocol::usage::MAX_QUEUED));
    }
    Ok(())
}

/// Move the child's ledger on: hand over the next version, or report a request whose versions are all in.
async fn advance(core: &Arc<Core>, child: AgentId) {
    enum Step {
        Wait,
        Ready,
        Send(Box<Message>, AgentId, Vec<MemoryId>),
        Report(Box<Pending>),
    }
    loop {
        // Nobody could take a request or a report now: the next mlcd goes on from what is stored.
        if core.is_shutting_down() {
            return keep(core, child);
        }
        let step = {
            let mut l = LEDGER.lock();
            let Some(q) = l.get_mut(&child) else { return };
            match q.front_mut() {
                None => {
                    l.remove(&child);
                    drop(l);
                    return keep(core, child);
                }
                Some(p) if p.report.is_some() => Step::Report(Box::new(q.pop_front().expect("a front"))),
                Some(p) if p.abandoned => {
                    p.report = Some(MessageId::new());
                    Step::Ready
                }
                Some(p) if p.asked.is_some() => Step::Wait,
                // Nothing may start now: `resume_quiesced` goes on.
                Some(p) if p.sent < p.opts.variants && crate::quiesce::is_quiesced(core) => Step::Wait,
                Some(p) if p.sent < p.opts.variants => {
                    p.sent += 1;
                    let text = request_text(p, p.sent);
                    let mut msg = crate::agents::text_message(p.category, p.room, Author::Agent(p.parent), &text);
                    msg.parts.extend(p.opts.files.iter().cloned().map(|attachment| Part::Attachment { attachment }));
                    p.asked = Some(msg.id);
                    p.reply = None;
                    p.delivering = true;
                    let memory = if p.sent == 1 { p.opts.memory.clone() } else { Vec::new() };
                    Step::Send(Box::new(msg), p.parent, memory)
                }
                Some(p) => {
                    p.report = Some(MessageId::new());
                    Step::Ready
                }
            }
        };
        keep(core, child);
        match step {
            Step::Wait => return,
            Step::Ready => {}
            Step::Report(p) => report(core, child, *p).await,
            Step::Send(msg, parent, memory) => {
                core.publish(Event::MessageCreated((*msg).clone()));
                if hand_over(core, child, parent, &msg, memory).await {
                    return;
                }
            }
        }
    }
}

/// Give the child the message of the version in hand. False: it could not take it, which is noted on the request.
async fn hand_over(core: &Arc<Core>, child: AgentId, parent: AgentId, msg: &Message, memory: Vec<MemoryId>) -> bool {
    let handed = loop {
        let quiesced = crate::quiesce::is_quiesced(core);
        let handed = deliver_to_child(core, child, parent, msg, memory.clone()).await;
        if handed.is_ok() || !(quiesced || crate::quiesce::is_quiesced(core)) {
            break handed;
        }
        // No turn may start: it stays in hand, and `resume_quiesced` hands it over. That clears the flag first and then
        // looks here, so either it finds the request or the flag is seen cleared.
        let mut l = LEDGER.lock();
        let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()).filter(|p| p.asked == Some(msg.id)) else { return true };
        if crate::quiesce::is_quiesced(core) {
            p.delivering = false;
            return true;
        }
    };
    let name = core.agent_info(child).map(|i| at_name(&i.spec.name)).unwrap_or_else(|_| "the helper".into());
    let mut l = LEDGER.lock();
    let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()).filter(|p| p.asked == Some(msg.id)) else { return true };
    p.delivering = false;
    match handed {
        Ok(()) => true,
        // It stays in hand, and the next mlcd hands it over again.
        Err(_) if core.is_shutting_down() => true,
        Err(why) => {
            let label = p.label(p.sent);
            p.failed.push(format!("{label}{name} could not take the request: {why}"));
            p.asked = None;
            false
        }
    }
}

/// At the start of mlcd, before any agent goes on: read the requests that were open. `cut`: the agents that are told to
/// go on with a turn that was cut.
pub(crate) fn restore_requests(core: &Arc<Core>, cut: &std::collections::BTreeSet<AgentId>) {
    let rows = core.store.list_settings(REQUESTS_PREFIX).unwrap_or_else(|e| {
        tracing::warn!("the open requests to image agents could not be read: {e}");
        Vec::new()
    });
    if rows.is_empty() {
        return;
    }
    watch(core);
    for (key, v) in rows {
        let read = serde_json::from_value::<(AgentId, std::collections::VecDeque<Pending>)>(v);
        let (child, mut q) = match read {
            Ok(r) if core.agent_info(r.0).is_ok() => r,
            other => {
                if let Err(e) = other {
                    tracing::warn!("{key} is unreadable: {e}");
                }
                let _ = core.store.delete_setting(&key);
                continue;
            }
        };
        let stored = |id: MessageId| core.store.get_message(id).ok().flatten();
        while q.front().and_then(|p| p.report).is_some_and(|id| stored(id).is_some()) {
            q.pop_front();
        }
        if let Some(p) = q.front_mut()
            && let Some(asked) = p.asked
        {
            let cut = cut.contains(&child);
            if stored(asked).is_none() {
                // It was never posted.
                (p.asked, p.reply, p.paused) = (None, None, false);
                p.sent = p.sent.saturating_sub(1);
            } else {
                let over = p.reply.and_then(stored).is_some_and(|m| match &m.status {
                    MessageStatus::Complete => true,
                    MessageStatus::Failed { error } => !error.starts_with(INTERRUPTED),
                    // A stop of mlcd ends a turn like this, and so does the owner.
                    MessageStatus::Cancelled => !cut,
                    MessageStatus::Streaming => false,
                });
                if !over {
                    p.reply = None;
                    p.paused |= cut;
                }
            }
        }
        LEDGER.lock().insert(child, q);
        keep(core, child);
    }
}

/// How a message ends that a crash of mlcd left open (`Daemon::start`).
pub(crate) const INTERRUPTED: &str = "interrupted: the daemon stopped";

/// The agents are back, and those in `told` were told to go on: whatever else is open in the ledgers moves on.
pub(crate) fn resume_requests(core: &Arc<Core>, told: &std::collections::BTreeSet<AgentId>) {
    let children: Vec<AgentId> = LEDGER.lock().keys().copied().filter(|c| core.agent_info(*c).is_ok()).collect();
    for child in children {
        let stored = |id: MessageId| core.store.get_message(id).ok().flatten();
        let held = crate::usage::goes_on(core, child).is_some();
        let parked = core.agent_info(child).ok().and_then(|i| i.meta.hold).map(|h| h.queued).unwrap_or_default();
        let then = {
            let mut l = LEDGER.lock();
            let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()) else { continue };
            match (p.asked, p.reply) {
                (Some(_), Some(reply)) => match stored(reply) {
                    Some(m) => Then::Done(reply, m.status),
                    None => continue,
                },
                // Its answer comes when it goes on, or when its limit is reset.
                (Some(asked), None) if told.contains(&child) || (p.paused && held) || parked.contains(&asked) => continue,
                (Some(asked), None) => match stored(asked) {
                    Some(msg) => again(p, msg),
                    None => continue,
                },
                (None, _) => Then::Advance,
            }
        };
        go_on(core, child, then);
    }
}

/// How the ledger of a child moves on after a stop.
enum Then {
    /// The version in hand was answered.
    Done(MessageId, MessageStatus),
    /// The version in hand did not reach the child, or its turn was cut: hand it over (again).
    Again(Box<Message>, AgentId, Vec<MemoryId>),
    Advance,
}

/// Hand `msg`, the version of `p` in hand, over again.
fn again(p: &mut Pending, msg: Message) -> Then {
    (p.paused, p.delivering) = (false, true);
    let memory = if p.sent == 1 { p.opts.memory.clone() } else { Vec::new() };
    Then::Again(Box::new(msg), p.parent, memory)
}

fn go_on(core: &Arc<Core>, child: AgentId, then: Then) {
    let core = core.clone();
    tokio::spawn(async move {
        match then {
            Then::Done(reply, status) => complete_version(core, child, reply, status).await,
            Then::Advance => advance(&core, child).await,
            Then::Again(msg, parent, memory) => {
                if !hand_over(&core, child, parent, &msg, memory).await {
                    advance(&core, child).await;
                }
            }
        }
    });
}

/// `Resume` after a quiesce: the requests that could not be handed over meanwhile are.
pub(crate) fn resume_quiesced(core: &Arc<Core>) {
    let children: Vec<AgentId> = LEDGER.lock().keys().copied().filter(|c| core.agent_info(*c).is_ok()).collect();
    for child in children {
        let then = {
            let mut l = LEDGER.lock();
            let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()) else { continue };
            match p.asked {
                None => Then::Advance,
                Some(asked) if p.reply.is_none() && !p.delivering && !p.paused && !core.dispatched.has(asked, child) => match core.store.get_message(asked) {
                    Ok(Some(msg)) => again(p, msg),
                    _ => continue,
                },
                Some(_) => continue,
            }
        };
        go_on(core, child, then);
    }
}

/// What `parent`, whose turn a restart cut, is told of its requests that go on without it; empty when none does.
pub(crate) fn still_open(core: &Core, parent: AgentId) -> String {
    let mut open: Vec<(AgentId, u32)> = LEDGER.lock().iter().flat_map(|(c, q)| q.iter().filter(|p| p.parent == parent && !p.abandoned).map(|p| (*c, p.n))).collect();
    open.sort();
    let list: Vec<String> = open.iter().filter_map(|(c, n)| Some(format!("request {n} to {}", at_name(&core.agent_info(*c).ok()?.spec.name)))).collect();
    if list.is_empty() { String::new() } else { format!("\n\nStill being worked on: {}. Do not ask again: each report comes to you as a message.", list.join(", ")) }
}

/// The message each of an agent's newest answers is for, until it is relayed ([`relay_media`]).
type Answers = HashMap<AgentId, std::collections::VecDeque<(MessageId, MessageId)>>;
static ANSWERS: std::sync::LazyLock<Mutex<Answers>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// An agent begins the message `m` (from its actor, whose input is what `m` answers; the watcher would see it later,
/// when the agent may be at its next request). If it is the answer of an image child to the request in hand, note it.
pub(crate) fn note_answer(core: &Core, m: &Message) {
    let Author::Agent(child) = m.author else { return };
    let Some(input) = core.agent_rt(child).and_then(|rt| rt.handle.current_input()) else { return };
    {
        let mut all = ANSWERS.lock();
        let q = all.entry(child).or_default();
        q.push_back((m.id, input));
        while q.len() > 16 {
            q.pop_front();
        }
    }
    if !has_requests(child) {
        return;
    }
    // Told to go on, but not with one request alone (or with nothing): what it says is about the one in hand too.
    let goes_on = || core.store.get_message(input).ok().flatten().is_some_and(|m| m.author == Author::System && mlc_protocol::usage::is_continue_notice(&m.text()));
    {
        let mut l = LEDGER.lock();
        let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()) else { return };
        let Some(asked) = p.asked.filter(|_| p.room == m.room && p.reply.is_none()) else { return };
        if input != asked && !(p.paused && goes_on()) {
            return;
        }
        p.reply = Some(m.id);
        p.paused = false;
    }
    keep(core, child);
}

/// The message `reply` of `agent` is for.
fn answered(agent: AgentId, reply: MessageId) -> Option<MessageId> { ANSWERS.lock().get(&agent)?.iter().find(|(r, _)| *r == reply).map(|(_, input)| *input) }

/// The child whose request in hand `id` answers.
fn answering(id: MessageId) -> Option<AgentId> { LEDGER.lock().iter().find(|(_, q)| q.front().is_some_and(|p| p.reply == Some(id))).map(|(c, _)| *c) }

/// The watcher saw an agent change: a child let go gives up its requests; one that stopped or failed before
/// answering the version in hand fails that version.
fn stalled(core: &Arc<Core>, info: &AgentInfo) {
    if !LEDGER.lock().contains_key(&info.id) {
        return;
    }
    if core.effective_state(info).lifecycle() != Lifecycle::Offline {
        return fail_in_hand(core, info);
    }
    // It counts as offline from the moment somebody begins to stop it. When the lock is free its actor has stored what
    // it was asked, and it is seen whether it stays off: a setting that changes only starts it again.
    let (core, info) = (core.clone(), info.clone());
    tokio::spawn(async move {
        let _guard = core.lifecycle.lock().await;
        if !core.is_shutting_down() {
            fail_in_hand(&core, &info);
        }
    });
}

/// End the version in hand when the child, as it is now, does not answer it any more.
fn fail_in_hand(core: &Arc<Core>, info: &AgentInfo) {
    let fired = meta_of(core, info.id).fired.is_some();
    let state = core.effective_state(info);
    let stopped = match &state {
        // The turn that failed was another one, and the request is in its mailbox: it goes on with it.
        AgentState::Failed { .. } => !core.agent_rt(info.id).is_some_and(|rt| rt.handle.is_alive() && rt.handle.has_pending_input()),
        s => s.lifecycle() == Lifecycle::Offline,
    };
    let mut moved = false;
    let mut lost = None;
    {
        let mut l = LEDGER.lock();
        let Some(q) = l.get_mut(&info.id) else { return };
        let kid = at_name(&info.spec.name);
        if fired {
            lost = q.front().and_then(|p| Some((p.asked?, p.paused)));
            for p in q.iter_mut() {
                p.abandoned = true;
                p.asked = None;
                p.failed.push(format!("{kid} was let go before it answered"));
            }
            moved = true;
        } else if let Some(p) = q.front_mut()
            && stopped
            && let Some(asked) = p.asked
            && p.reply.is_none()
            && !p.delivering
        {
            lost = Some((asked, std::mem::take(&mut p.paused)));
            p.asked = None;
            match &state {
                AgentState::Failed { error } => {
                    let label = p.label(p.sent);
                    p.failed.push(format!("{label}{kid} stopped before answering (it failed: {})", clip(error.trim(), 500)));
                }
                // Turned off mid-request: that holds; the child is not brought back for the rest.
                _ => give_up(q, &format!("{kid} was turned off"), true),
            }
            moved = true;
        }
    }
    // It is reported as not done, so it is not done later either: not when a limit resets, nor when the child is back.
    if let Some((asked, paused)) = lost {
        take_back(core, info.id, asked, paused);
    }
    if moved {
        keep(core, info.id);
        tokio::spawn({
            let (core, id) = (core.clone(), info.id);
            async move { advance(&core, id).await }
        });
    }
}

/// The request `asked` is reported as not done: `child` does not do it later, neither by itself nor with the next one.
/// (`paused`: it was stopped in it; what else it has to go on with stays.) True: it waited for the end of a hold.
fn take_back(core: &Core, child: AgentId, asked: MessageId, paused: bool) -> bool {
    crate::resume::withdraw_request(core, child, asked);
    let idle = paused && !crate::resume::has_unfinished(core, child);
    crate::usage::withdraw(core, child, &[asked], idle)
}

/// A parent waits for a child that is paused no longer than this; it is told of a longer pause at once.
const PAUSE_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// The answer `reply` ended at a limit before a file came: the version in hand is not over, the child goes on with it.
fn paused(core: &Core, child: AgentId, reply: MessageId) -> bool {
    let Some(left) = crate::usage::goes_on(core, child) else { return false };
    let mut l = LEDGER.lock();
    let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()).filter(|p| p.reply == Some(reply)) else { return true };
    p.reply = None;
    p.paused = true;
    if left.is_none_or(|d| d > PAUSE_WAIT) {
        p.waiter = None;
    }
    drop(l);
    keep(core, child);
    true
}

/// The hold of an agent ended without continuing, and `dropped` are the messages that waited on it: an image child does
/// not finish the version in hand, or never gets it.
pub(crate) fn pause_cancelled(core: &Arc<Core>, child: AgentId, dropped: &[MessageId]) {
    unanswered(core, child, |p| {
        let was = if p.paused { "was paused at" } else { "waited for" };
        (p.paused || p.asked.is_some_and(|m| dropped.contains(&m))).then(|| format!("it {was} a limit, and the owner ended the pause without continuing"))
    });
}

/// `message` was deleted: a request that waits for its child to be free of a limit or back online, or that a limit has
/// stopped halfway, is not done any more.
pub(crate) fn request_deleted(core: &Arc<Core>, message: MessageId) {
    let child = LEDGER.lock().iter().find_map(|(c, q)| q.front().filter(|p| p.asked == Some(message) && p.reply.is_none()).map(|p| (*c, p.paused)));
    if let Some((child, paused)) = child
        && (paused || crate::usage::withdraw(core, child, &[message], false))
    {
        let when = if paused { "finished" } else { "read" };
        unanswered(core, child, |p| (p.asked == Some(message)).then(|| format!("its message was deleted before it was {when}")));
    }
}

/// The version in hand of `child` will not be answered, for the reason `why` gives (none: it still may be).
fn unanswered(core: &Arc<Core>, child: AgentId, why: impl FnOnce(&Pending) -> Option<String>) {
    let (asked, paused) = {
        let mut l = LEDGER.lock();
        let Some(p) = l.get_mut(&child).and_then(|q| q.front_mut()) else { return };
        let Some(why) = why(p) else { return };
        let label = p.label(p.sent);
        p.failed.push(format!("{label}{why}"));
        (p.asked.take(), std::mem::take(&mut p.paused))
    };
    if let Some(asked) = asked {
        take_back(core, child, asked, paused);
    }
    keep(core, child);
    let core = core.clone();
    tokio::spawn(async move { advance(&core, child).await });
}

/// The conversation of `child` was cleared (`Core::lifecycle` is held): the request it had not answered is gone with it.
pub(crate) fn conversation_cleared(core: &Arc<Core>, child: AgentId) {
    let Ok(info) = core.agent_info(child) else { return };
    {
        let mut l = LEDGER.lock();
        let Some(q) = l.get_mut(&child) else { return };
        let Some(p) = q.front_mut().filter(|p| p.asked.is_some() && p.reply.is_none() && !p.delivering) else { return };
        (p.asked, p.paused) = (None, false);
        give_up(q, &format!("the conversation of {} was cleared", at_name(&info.spec.name)), true);
    }
    keep(core, child);
    let core = core.clone();
    tokio::spawn(async move { advance(&core, child).await });
}

/// Is the child off because somebody turned it off? Not for the moment in which a setting of it changes, nor because the
/// online cap needed its place (it is brought back for its requests).
async fn turned_off(core: &Core, child: AgentId) -> bool {
    let _guard = core.lifecycle.lock().await;
    !core.is_shutting_down() && !core.activity.was_evicted(child) && core.agent_info(child).is_ok_and(|i| core.effective_state(&i).lifecycle() == Lifecycle::Offline)
}

/// A version is answered (complete, failed or cancelled): save its files under the request's names, note the
/// words and failures, and move on.
async fn complete_version(core: Arc<Core>, child: AgentId, reply: MessageId, status: MessageStatus) {
    let msg = core.store.get_message(reply).ok().flatten();
    let Some((asked, parent, n, k, variants, save_as, cut)) = LEDGER
        .lock()
        .get(&child)
        .and_then(|q| q.front())
        .filter(|p| p.reply == Some(reply))
        .map(|p| (p.asked, p.parent, p.n, p.sent, p.opts.variants, p.opts.save_as.clone(), p.opts.cut))
    else {
        return;
    };
    let files: Vec<Attachment> = msg
        .as_ref()
        .map(|m| m.parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.clone()) } else { None }).collect())
        .unwrap_or_default();
    if files.is_empty() && status == MessageStatus::Complete && paused(&core, child, reply) {
        return;
    }
    let words = msg.as_ref().map(|m| clip(m.text().trim(), MAX_RELAY_CHARS)).unwrap_or_default();
    let mut saved = Vec::new();
    let mut notes = Vec::new();
    if let (Ok(parent), Ok(kid)) = (core.agent_info(parent), core.agent_info(child)) {
        let (dir, root, folder, read_only) = (crate::attachments::dir(&core), parent.workdir.clone(), mention::handle(&kid.spec.name), parent.spec.permission_mode == PermissionMode::ReadOnly);
        let to_save = files.clone();
        let names = Naming { save_as, n, k, variants };
        saved = tokio::task::spawn_blocking(move || save_named(&dir, &root, &folder, &names, &to_save, read_only)).await.unwrap_or_default();
        if saved.iter().any(|(_, r)| r.is_ok()) {
            core.touch_agent_index(parent.id);
        }
        if cut {
            for (a, r) in saved.iter_mut() {
                if let Ok(f) = r
                    && f.mime.starts_with("image/")
                {
                    match remove_background_of_saved(&core, &parent, f).await {
                        Ok(note) => {
                            notes.extend(note);
                            // The parent, the chat and the Gallery see the cut, not the opaque original.
                            match cut_attachment(&core, &parent, f) {
                                Ok(c) => *a = c,
                                Err(why) => tracing::warn!("the cut {} could not be attached: {why}", f.path),
                            }
                        }
                        Err(why) => notes.push(format!("{}: the background was not removed ({why})", f.path)),
                    }
                }
            }
        }
    }
    if let Some(asked) = asked.filter(|_| status == MessageStatus::Cancelled) {
        take_back(&core, child, asked, false);
    }
    // Asked now: saving and cutting takes its time, and nobody looked at the child meanwhile.
    let off = turned_off(&core, child).await;
    {
        let mut l = LEDGER.lock();
        let Some(q) = l.get_mut(&child) else { return };
        let kid = core.agent_info(child).map(|i| at_name(&i.spec.name)).unwrap_or_else(|_| "the helper".into());
        let cancelled = matches!(status, MessageStatus::Cancelled);
        if cancelled && q.front().is_some_and(|p| p.reply == Some(reply)) {
            // The owner stopped it: no more versions, nothing queued after it is handed over.
            give_up(q, &format!("{kid} was stopped by the owner"), true);
        }
        let Some(p) = q.front_mut().filter(|p| p.reply == Some(reply)) else { return };
        let label = p.label(k);
        match &status {
            MessageStatus::Failed { error } => p.failed.push(format!("{label}the model failed: {}", clip(error.trim(), 2000))),
            MessageStatus::Cancelled => {}
            _ if files.is_empty() => p.failed.push(format!("{label}it answered without a file")),
            _ => {}
        }
        for (a, r) in saved {
            match r {
                Ok(f) => p.saved.push(f),
                Err(why) => p.failed.push(format!("{label}{} was not saved ({why}); it is attached to the report", a.name)),
            }
            p.attachments.push(a);
        }
        if !words.is_empty() {
            p.words.push(if variants > 1 { format!("v{k}: {words}") } else { words });
        }
        p.notes.extend(notes);
        p.asked = None;
        p.reply = None;
        if off && !cancelled {
            give_up(q, &format!("{kid} was turned off"), false);
        }
    }
    keep(&core, child);
    advance(&core, child).await;
}

/// The owner stopped the child or turned it off mid-request: the version in hand fails (`in_hand`; else it is answered),
/// the versions not made and every request queued after it are given up and reported, so that nothing brings the child
/// back on its own.
fn give_up(q: &mut std::collections::VecDeque<Pending>, why: &str, in_hand: bool) {
    for (i, p) in q.iter_mut().enumerate() {
        let left = p.opts.variants.saturating_sub(p.sent);
        if i > 0 {
            p.failed.push(format!("{why}: this request was not handed over"));
        } else if in_hand {
            let label = p.label(p.sent);
            let rest = if left > 0 { format!("; the other {left} versions were not made") } else { String::new() };
            p.failed.push(format!("{label}{why} before it finished{rest}"));
        } else if left > 0 {
            p.failed.push(format!("{why}: the other {left} versions were not made"));
        } else {
            // It has all its versions.
            continue;
        }
        p.abandoned = true;
    }
}

/// The cut PNG of `file` (in `parent`'s working copy) stored as an attachment of `parent`'s project.
fn cut_attachment(core: &Core, parent: &AgentInfo, file: &SavedFile) -> std::result::Result<Attachment, String> {
    let data = std::fs::read(parent.workdir.join(&file.path)).map_err(|e| e.to_string())?;
    let name = file.path.rsplit('/').next().unwrap_or(&file.path).to_string();
    let dir = crate::attachments::dir(core);
    let a = crate::attachments::add_as(&dir, AttachmentSource::Bytes { name, data }, crate::attachments::max_bytes(core), Some("image/png")).map_err(|e| e.message)?;
    crate::attachments::remember(&dir, parent.category, &a.id);
    Ok(a)
}

/// Where the files of one answer go: `save_as` (`<stem>[-vK].<ext of the bytes>`) or `generated/<child>/<NNN>[-vK].<ext>`.
struct Naming {
    save_as: Option<String>,
    n: u32,
    k: u8,
    variants: u8,
}

impl Naming {
    /// The folders below the working copy, and the stem of the file name.
    fn place(&self, folder: &str) -> (Vec<String>, String) {
        let version = if self.variants > 1 { format!("-v{}", self.k) } else { String::new() };
        match &self.save_as {
            Some(p) => {
                let mut parts: Vec<String> = p.split('/').map(str::to_string).collect();
                let file = parts.pop().unwrap_or_default();
                let stem = match file.rsplit_once('.') {
                    Some((s, _)) if !s.is_empty() => s.to_string(),
                    _ => file,
                };
                (parts, format!("{stem}{version}"))
            }
            None => (vec![GENERATED_DIR.to_string(), safe_file_name(folder)], format!("{:03}{version}", self.n)),
        }
    }
}

/// The extension a file is saved with: what its bytes are (a JPEG is `.jpg` whatever was asked for).
fn real_ext(a: &Attachment) -> String {
    mlc_protocol::media::extension_for_mime(&a.mime)
        .map(str::to_string)
        .or_else(|| a.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())))
        .unwrap_or_else(|| "bin".into())
}

/// The facts of a file written into a working copy.
fn saved_file(path: String, a: &Attachment, data: &[u8]) -> SavedFile {
    let (width, height, alpha) = crate::media::image_facts(data).unwrap_or((0, 0, None));
    SavedFile { path, mime: a.mime.clone(), size: data.len() as u64, width, height, alpha, raw_path: None }
}

/// Each file of one answer written under its request's name (never over an existing file: `-2`, `-3` ...).
fn save_named(dir: &std::path::Path, root: &std::path::Path, folder: &str, names: &Naming, files: &[Attachment], read_only: bool) -> Vec<(Attachment, std::result::Result<SavedFile, String>)> {
    if files.is_empty() {
        return Vec::new();
    }
    let (parts, stem) = names.place(folder);
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    let target = if read_only { Err("you are read-only".to_string()) } else { plain_dir(root, &refs).map_err(|e| e.to_string()) };
    files
        .iter()
        .map(|a| {
            let r = target.clone().and_then(|t| {
                let (_, data) = crate::attachments::read(dir, &a.id).map_err(|e| e.message)?;
                let name = write_new(&t, &format!("{stem}.{}", real_ext(a)), &data).map_err(|e| e.to_string())?;
                let rel = if parts.is_empty() { name } else { format!("{}/{name}", parts.join("/")) };
                Ok(saved_file(rel, a, &data))
            });
            if let Err(why) = &r {
                tracing::warn!("a file of {folder} was not saved into the parent's working copy: {why}");
            }
            (a.clone(), r)
        })
        .collect()
}

/// `remove_background` on a saved output of an image child (`ask_child` / `spawn_agent` with `remove_background`).
/// It keeps the original as `<stem>-raw.<ext>`, writes the cut as `<stem>.png` and updates `file` (path, mime, size,
/// alpha, `raw_path`); on an error the image stays as it came and the report says why. `Some(note)`: the cut kept
/// almost all or almost nothing, which the report says.
pub(crate) async fn remove_background_of_saved(core: &Arc<Core>, parent: &AgentInfo, file: &mut SavedFile) -> std::result::Result<Option<String>, String> {
    crate::cutout_tool::cut_saved(core, parent, file).await
}

/// Every version of a request is in: one report to the parent.
async fn report(core: &Arc<Core>, child: AgentId, mut p: Pending) {
    let Ok(kid_info) = core.agent_info(child) else { return };
    let Ok(parent) = core.agent_info(p.parent) else { return };
    if meta_of(core, parent.id).fired.is_some() {
        return;
    }
    let (who, kid) = (at_name(&parent.spec.name), at_name(&kid_info.spec.name));
    let words = p.words.join("\n");
    let mut text = if p.attachments.is_empty() && !p.failed.is_empty() {
        let said = if words.is_empty() { String::new() } else { format!("\nIt said: {words}") };
        format!("{who} your helper {kid} failed: {}{said}", p.failed.join("; "))
    } else if p.attachments.is_empty() {
        format!("{who} your helper {kid} finished without a file: {}", if words.is_empty() { "(no answer)" } else { words.as_str() })
    } else {
        format!("{who} your helper {kid} finished: {}", if words.is_empty() { "(no text)" } else { words.as_str() })
    };
    let prompt = prompt_of(&p.opts.text);
    if !prompt.is_empty() {
        text.push_str(&format!("\nPrompt: {prompt}"));
    }
    if !p.saved.is_empty() {
        text.push_str("\n\nFiles in your working copy:");
        for f in &p.saved {
            text.push('\n');
            text.push_str(&file_line(f));
        }
    }
    if !p.attachments.is_empty() && !p.failed.is_empty() {
        text.push_str("\n\nDid not work:");
        for f in &p.failed {
            text.push_str(&format!("\n- {f}"));
        }
    }
    for note in &p.notes {
        text.push_str(&format!("\nNote: {note}"));
    }
    save_outcome(core, child, &Outcome { summary: text.clone(), done: true, ms: now_ms() });
    let report = ChildReport {
        child: child_info(core, &kid_info, &meta_of(core, child)),
        request: p.n,
        complete: p.failed.is_empty(),
        files: p.saved.clone(),
        failed: p.failed.clone(),
        words,
        attachments: p.attachments.clone(),
        pending: 0,
        worker: false,
    };
    let mut out = crate::agents::text_message(parent.category, parent.room, Author::Agent(child), &text);
    out.id = p.report.unwrap_or(out.id);
    out.parts.extend(p.attachments.iter().cloned().map(|attachment| Part::Attachment { attachment }));
    // A parent that waits gets it as its tool's result: shown in its room, no new turn.
    if let Some(tx) = p.waiter.take()
        && tx.send((report, text.clone())).is_ok()
    {
        core.publish(Event::MessageCreated(out));
        return;
    }
    // Not waited for: it wakes the parent, which may ask again. Past the cap the owner sees it and the parent sleeps.
    if !may_wake_for_request(child, parent.id) {
        let note = format!(
            "\n\n(Not passed on to {who}: {kid} already woke it {REQUEST_WAKE_MAX} times in {} minutes. Write to {who} to go on.)",
            REQUEST_WAKE_WINDOW.as_secs() / 60
        );
        let mut shown = crate::agents::text_message(parent.category, parent.room, Author::Agent(child), &format!("{text}{note}"));
        shown.id = out.id;
        shown.parts.extend(p.attachments.iter().cloned().map(|attachment| Part::Attachment { attachment }));
        core.publish(Event::MessageCreated(shown));
        return;
    }
    post_and_wake(core, &kid_info, &parent, out, true).await;
}

/// May a report to a request `parent` did not wait for wake it? Counted per (child, parent).
fn may_wake_for_request(child: AgentId, parent: AgentId) -> bool {
    let now = std::time::Instant::now();
    let mut all = REQUEST_WAKES.lock();
    let q = all.entry((child, parent)).or_default();
    while q.front().is_some_and(|t| now.duration_since(*t) > REQUEST_WAKE_WINDOW) {
        q.pop_front();
    }
    if q.len() >= REQUEST_WAKE_MAX {
        return false;
    }
    q.push_back(now);
    true
}

/// `ask_child`: a new request, with files, to a live child of the caller; waits for the report when asked to (image
/// children by default).
pub(crate) async fn ask_child(core: &Arc<Core>, ctx: &AgentCtx, req: AskChild) -> Result<ChildReport> {
    watch(core);
    crate::quiesce::refuse_if_quiesced(core).map_err(|e| anyhow!("{}", e.message))?;
    let parent = core.agent_info(ctx.agent).map_err(|e| anyhow!("{}", e.message))?;
    let me = at_name(&parent.spec.name);
    if meta_of(core, parent.id).fired.is_some() {
        bail!("{me} was let go and may not ask helpers");
    }
    let token = req.agent.trim().trim_start_matches('@');
    if token.is_empty() {
        bail!("say which of your helpers to ask, as @name (list_children shows them)");
    }
    let text = req.text.trim();
    if text.is_empty() {
        bail!("text is empty: write the request");
    }
    if text.chars().count() > MAX_TASK_CHARS {
        bail!("text is too long ({} characters, at most {MAX_TASK_CHARS})", text.chars().count());
    }
    let variants = variant_count(req.variants)?;
    if req.files.len() > MAX_REQUEST_FILES {
        bail!("at most {MAX_REQUEST_FILES} files can go with one request ({} given)", req.files.len());
    }
    let save_as = req.save_as.as_deref().map(check_save_as).transpose()?;
    let mine: Vec<(AgentInfo, AgentMeta)> = spawned_in(core, parent.category).into_iter().filter(|(_, m)| m.parent == Some(parent.id)).collect();
    let Some((child, meta)) = mine.into_iter().find(|(a, _)| mention::matches(&a.spec.name, token)) else {
        if core.list_agents(Some(parent.category)).unwrap_or_default().iter().any(|a| mention::matches(&a.spec.name, token)) {
            bail!("@{token} is not your helper: ask_child reaches only agents you spawned (list_children shows them); others get text with post_message and files with send_files");
        }
        bail!("you have no helper @{token} (list_children shows yours)");
    };
    let kid = at_name(&child.spec.name);
    if meta.fired.is_some() {
        bail!("{kid} was let go (fire_child) and takes no more requests: spawn a new one");
    }
    let media = makes_media(core, &child.spec.provider, &child.spec.model).await;
    let cut = req.remove_background == Some(true);
    if !media && (save_as.is_some() || variants > 1 || cut) {
        bail!("{kid} is not an image agent: save_as, variants and remove_background are only for agents that make images");
    }
    let files = store_files(core, ctx, &req.files).await?;
    let opts = RequestOpts { text: text.to_string(), files, save_as, variants, cut, memory: Vec::new() };
    if media {
        let wait = req.wait.unwrap_or(true).then(|| req.wait_seconds());
        return Ok(ask_media(core, &parent, &child, opts, false, wait).await.report);
    }

    // A worker: its finish_task summary is the answer.
    let n = next_request_number(core, child.id);
    let body = format!("Request {n} from {me}: {text}{}\n\nWhen you are done, call finish_task: your summary goes to {me}.", attached_line(&opts.files));
    let mut msg = crate::agents::text_message(child.category, child.room, Author::Agent(parent.id), &body);
    msg.parts.extend(opts.files.iter().cloned().map(|attachment| Part::Attachment { attachment }));
    let rx = req.wait.unwrap_or(false).then(|| finish_waiter(child.id, n, msg.id));
    core.publish(Event::MessageCreated(msg.clone()));
    if let Err(why) = deliver_to_child(core, child.id, parent.id, &msg, Vec::new()).await {
        drop_finish_waiter(child.id, n);
        bail!("{kid} could not take the request: {why}");
    }
    let mut report = match rx {
        None => ChildReport { pending: 1, ..empty_report(fresh_info(core, &child), n) },
        Some(rx) => wait_for_worker(core, &child, n, rx, req.wait_seconds()).await,
    };
    report.worker = true;
    Ok(report)
}

/// Wait for the finish summary of the worker's turn on request message `request` (request number `n`).
fn finish_waiter(child: AgentId, n: u32, request: MessageId) -> tokio::sync::oneshot::Receiver<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    FINISH_WAITERS.lock().entry(child).or_default().push((n, request, tx));
    rx
}

fn drop_finish_waiter(child: AgentId, n: u32) {
    let mut w = FINISH_WAITERS.lock();
    if let Some(v) = w.get_mut(&child) {
        v.retain(|(m, _, _)| *m != n);
        if v.is_empty() {
            w.remove(&child);
        }
    }
}

/// The finish summary `text` of `agent` is being posted (from its actor's `finish_task`, its turn's input still
/// set): note which request it answers, for a parent that waits on one.
pub(crate) fn note_finish(core: &Core, agent: AgentId, text: &str) {
    // An agent of a workflow may answer the owner, and that is not the end of its task.
    if !is_finish(text) || !(FINISH_WAITERS.lock().contains_key(&agent) || core.agent_info(agent).is_ok_and(|i| i.meta.workflow.is_some())) {
        return;
    }
    let input = core.agent_rt(agent).and_then(|rt| rt.handle.current_input());
    let mut all = FINISH_INPUTS.lock();
    let q = all.entry(agent).or_default();
    q.push_back((text.to_string(), input));
    while q.len() > 16 {
        q.pop_front();
    }
}

/// The request message the finish `text` of `agent` answers: as noted when it was posted, else the turn's input now.
fn finish_input(core: &Core, agent: AgentId, text: &str) -> Option<MessageId> {
    {
        let mut all = FINISH_INPUTS.lock();
        if let Some(q) = all.get_mut(&agent)
            && let Some(i) = q.iter().position(|(t, _)| t == text)
        {
            let (_, input) = q.remove(i).expect("found");
            q.drain(..i);
            if q.is_empty() {
                all.remove(&agent);
            }
            return input;
        }
    }
    core.agent_rt(agent).and_then(|rt| rt.handle.current_input())
}

/// The waiter of the request a finish answers, taken out; none when it answers something else.
fn take_finish_waiter(child: AgentId, input: Option<MessageId>) -> Option<tokio::sync::oneshot::Sender<String>> {
    let input = input?;
    let mut w = FINISH_WAITERS.lock();
    let v = w.get_mut(&child)?;
    let i = v.iter().position(|(_, m, _)| *m == input)?;
    let (_, _, tx) = v.remove(i);
    if v.is_empty() {
        w.remove(&child);
    }
    Some(tx)
}

async fn wait_for_worker(core: &Arc<Core>, child: &AgentInfo, n: u32, mut rx: tokio::sync::oneshot::Receiver<String>, secs: u32) -> ChildReport {
    let got = match tokio::time::timeout(std::time::Duration::from_secs(secs.into()), &mut rx).await {
        Ok(r) => r.ok(),
        Err(_) => {
            // No longer waited for: the summary comes as a message that wakes the parent.
            drop_finish_waiter(child.id, n);
            rx.close();
            rx.try_recv().ok()
        }
    };
    let mut report = empty_report(fresh_info(core, child), n);
    match got {
        Some(summary) => {
            report.complete = true;
            report.words = summary;
        }
        // Words left empty: the parent is told the answer is not here yet and comes as a message.
        None => report.pending = 1,
    }
    report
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
        note: None,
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

/// Start (once per core) the task that carries a child's finish summary to its parent (or to its workflow).
pub(crate) fn watch(core: &Arc<Core>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let mut all = WATCHERS.lock();
    all.retain(|w| w.strong_count() > 0);
    if all.iter().any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(core))) {
        return;
    }
    all.push(Arc::downgrade(core));
    let rx = core.signals.subscribe();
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
                    // A workflow's worker reports to its workflow: the orchestrator gets one report at the end.
                    // Except one it waits for itself (`ask_child`).
                    let noted = child.meta.workflow.is_some() || FINISH_WAITERS.lock().contains_key(&child.id);
                    let input = if noted { finish_input(&core, child.id, &m.text()) } else { None };
                    let waiter = take_finish_waiter(child.id, input);
                    if crate::workflow::takes(&core, &child, &summary, input, waiter.is_some()) && waiter.is_none() {
                        continue;
                    }
                    tokio::spawn(relay(core.clone(), child, parent, summary, waiter));
                }
            }
            Event::MessageFinished { id, status, .. } if let Some(child) = answering(*id) => {
                // The answer to a request of the ledger: saved under the request's names, reported with the rest.
                done.remove(&child);
                tokio::spawn(complete_version(core.clone(), child, *id, status.clone()));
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
            Event::AgentUpserted(info) if info.state.lifecycle() != Lifecycle::Busy => stalled(&core, info),
            Event::AgentUpserted(info) => {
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
/// With `waiter` (the parent waits in `ask_child` for this summary), the summary is its tool's result and the
/// message is only shown.
async fn relay(core: Arc<Core>, child: AgentInfo, parent: AgentId, summary: String, waiter: Option<tokio::sync::oneshot::Sender<String>>) {
    let Ok(parent) = core.agent_info(parent) else { return };
    if meta_of(&core, parent.id).fired.is_some() {
        return;
    }
    // After the parent's name come words, not another mention: a leading address block is cut from what the
    // parent reads, and "@child finished" is the part it needs.
    let text = format!("{} your helper {} finished: {summary}", at_name(&parent.spec.name), at_name(&child.spec.name));
    let msg = crate::agents::text_message(parent.category, parent.room, Author::Agent(child.id), &text);
    if let Some(tx) = waiter
        && tx.send(summary).is_ok()
    {
        core.publish(Event::MessageCreated(msg));
        return;
    }
    // Nobody waits for it (any more): a wake like any other, under the forward limit.
    post_and_wake(&core, &child, &parent, msg, false).await;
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
    if files.is_empty() && msg.status == MessageStatus::Complete && (crate::usage::goes_on(&core, child.id).is_some() || msg.text() == mlc_protocol::usage::NOTHING_LEFT_ANSWER) {
        // Paused at a limit: the answer is still to come. Or it came before the pause.
        return;
    }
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
    // The owner sees what was asked next to what came back.
    if let Some(prompt) = prompt_before(&core, child.room, message, child.id) {
        text.push_str(&format!("\nPrompt: {prompt}"));
    }
    if !saved.is_empty() {
        text.push_str("\n\nFiles in your working copy:");
        for (a, r) in &saved {
            match r {
                Ok(f) => {
                    text.push('\n');
                    text.push_str(&file_line(f));
                }
                Err(why) => text.push_str(&format!("\n- {}: not saved ({why}); it is attached to this message", a.name)),
            }
        }
    }
    save_outcome(&core, child.id, &Outcome { summary: text.clone(), done: true, ms: now_ms() });
    let mut out = crate::agents::text_message(parent.category, parent.room, Author::Agent(child.id), &text);
    out.parts.extend(files.into_iter().map(|attachment| Part::Attachment { attachment }));
    post_and_wake(&core, &child, &parent, out, false).await;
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

/// Each attachment written into `root/generated/<folder>/` under its own name: the file (path relative to `root`),
/// or why not. For answers no request of the ledger asked for.
fn save_files(dir: &std::path::Path, root: &std::path::Path, folder: &str, files: &[Attachment], read_only: bool) -> Vec<(Attachment, std::result::Result<SavedFile, String>)> {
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
                Ok(saved_file(format!("{GENERATED_DIR}/{folder}/{name}"), a, &data))
            });
            if let Err(why) = &r {
                tracing::warn!("a file of {folder} was not saved into the parent's working copy: {why}");
            }
            (a.clone(), r)
        })
        .collect()
}

/// Show `msg` (posted in the parent's room as the child) and wake the parent with it. `asked`: it answers the
/// parent's own request and was already counted by [`may_wake_for_request`], not by the forward limit.
async fn post_and_wake(core: &Arc<Core>, child: &AgentInfo, parent: &AgentInfo, msg: Message, asked: bool) {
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
    if !asked && !core.may_forward(child.id, parent.id) {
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

    fn config(dir: &std::path::Path) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg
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
        let daemon = Daemon::start(config(dir.path())).await.expect("daemon starts");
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

    fn ask(task: &str) -> SpawnChild { SpawnChild { task: task.into(), ..Default::default() } }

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
        // (An answer that ended after the summary would be the newer word of the child.)
        f.until("the end of that turn", |f| f.history(kid_info.room).iter().any(|m| m.author == Author::Agent(kid_info.id) && m.status == MessageStatus::Complete)).await;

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
        // The child's state settles after the relay (its actor ends the turn): wait for it rather than race it.
        let started = std::time::Instant::now();
        let listed = loop {
            let listed = children(&f.core, &ctx(&parent)).await.unwrap();
            if listed[0].status == "finished" || started.elapsed() > WAIT {
                break listed;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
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

    /// `custom:painter` lists one model, `pic`, that makes images, takes images in and drives no tools; every answer
    /// is a file and a line of text. The line says what it was shown ("saw 2 images: a.png, b.png") when its last
    /// user turn carried files; "jpeg" in the prompt gets a JPEG, "slowly" an answer after 1.5 s, "break" a failure; the first
    /// request that says "drops" loses its connection.
    /// It keeps the turns of every request.
    #[derive(Default)]
    struct Painter(Arc<parking_lot::Mutex<Vec<Vec<mlc_llm::Turn>>>>);

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde";
    /// 32 x 16, with an alpha channel (colour type 6).
    const PNG_ALPHA: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x20\0\0\0\x10\x08\x06\0\0\0\0\0\0\0";
    /// The start of a 32 x 16 JPEG (SOF0).
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0\0\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0\xff\xc0\0\x11\x08\0\x10\0\x20\x03\x01\x22\0\x02\x11\x01\x03\x11\x01\xff\xd9";

    #[async_trait::async_trait]
    impl mlc_llm::ChatBackend for Painter {
        fn provider(&self) -> ProviderId { ProviderId::Custom("painter".into()) }
        async fn models(&self) -> mlc_llm::LlmResult<Vec<ModelInfo>> {
            let mut pic = ModelInfo { provider: self.provider(), id: "pic".into(), display_name: "Pic".into(), context_window: 32_000, supports_reasoning: false, caps: Default::default() };
            pic.caps.tools = Some(false);
            pic.caps.vision = true;
            pic.caps.input_modalities = vec!["text".into(), "image".into()];
            pic.caps.output_modalities = vec!["image".into(), "text".into()];
            Ok(vec![pic])
        }
        async fn stream(&self, req: mlc_llm::ChatRequest) -> mlc_llm::LlmResult<futures::stream::BoxStream<'static, mlc_llm::LlmResult<mlc_llm::ChatEvent>>> {
            use mlc_llm::ChatEvent as E;
            self.0.lock().push(req.turns.clone());
            let last = req.turns.iter().rev().find(|t| t.content.iter().any(|c| matches!(c, mlc_llm::Content::Text { .. } | mlc_llm::Content::Media(_))));
            let said = |w: &str| last.is_some_and(|t| t.content.iter().any(|c| matches!(c, mlc_llm::Content::Text { text } if text.contains(w))));
            let media: Vec<String> = last.map(|t| t.content.iter().filter_map(|c| if let mlc_llm::Content::Media(m) = c { Some(format!("{} ({})", m.name, m.mime)) } else { None }).collect()).unwrap_or_default();
            if said("slowly") {
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            if said("drops") && self.0.lock().iter().filter(|r| format!("{r:?}").contains("drops")).count() == 1 {
                return Err(mlc_llm::LlmError::Transport("connection reset by peer".into()));
            }
            if said("break") {
                return Err(mlc_llm::LlmError::Http { status: 400, body: "the painter broke".into() });
            }
            let text = if !media.is_empty() {
                format!("saw {} images: {}", media.len(), media.join(", "))
            } else if said("banana") {
                "A ripe banana on a plate.".into()
            } else {
                "Nothing to draw.".into()
            };
            let (mime, data) = if said("jpeg") { ("image/jpeg", JPEG) } else if said("alpha") { ("image/png", PNG_ALPHA) } else { ("image/png", PNG) };
            if said("words only") {
                return Ok(Box::pin(futures::stream::iter(vec![Ok(E::TextDelta { text: "I cannot draw that person.".into() }), Ok(E::Done { stop: mlc_llm::StopReason::EndTurn })])));
            }
            let events = vec![Ok(E::TextDelta { text }), Ok(E::Media { mime: mime.into(), name: None, data: data.to_vec() }), Ok(E::Done { stop: mlc_llm::StopReason::EndTurn })];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    /// Add the painter; returns the turns of every request it gets.
    fn with_painter(f: &Fixture) -> Arc<parking_lot::Mutex<Vec<Vec<mlc_llm::Turn>>>> {
        let painter = Painter::default();
        let seen = painter.0.clone();
        f.core.backends.write().insert(ProviderId::Custom("painter".into()), mlc_llm::Backend::Chat(Arc::new(painter)));
        seen
    }

    fn pic(task: &str) -> SpawnChild { SpawnChild { name: Some("pix".into()), model: Some("custom:painter:pic".into()), wait: Some(false), ..ask(task) } }

    fn req(agent: &str, text: &str) -> AskChild { AskChild { agent: agent.into(), text: text.into(), ..Default::default() } }

    /// Messages of `author` in `room` whose text contains `what`.
    fn count(f: &Fixture, room: Room, author: AgentId, what: &str) -> usize { f.history(room).iter().filter(|m| m.author == Author::Agent(author) && m.text().contains(what)).count() }

    /// The parent and its image child `@pix`, after the child's first answer was reported.
    async fn painter_family(f: &Fixture) -> (AgentInfo, AgentInfo) {
        with_painter(f);
        let parent = f.agent("cook").await;
        let child = spawn_child(&f.core, &ctx(&parent), pic("Draw a banana.")).await.unwrap();
        let info = f.core.agent_info(child.agent).unwrap();
        f.until("the first report", |f| count(f, parent.room, info.id, "your helper @pix") == 1).await;
        (parent, info)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_image_childs_files_land_in_the_parents_working_copy_and_the_parent_is_told_where() {
        let f = fixture().await;
        with_painter(&f);
        let parent = f.agent("cook").await;
        let req = SpawnChild { name: Some("banana".into()), model: Some("custom:painter:pic".into()), wait: Some(false), ..ask("Draw a banana for the menu page.") };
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
        assert!(text.contains("\nPrompt: Draw a banana for the menu page.\n") && !text.contains("You have no tools"), "{text}");
        let line = text.lines().find(|l| l.starts_with("- generated/banana/")).unwrap_or_else(|| panic!("no path in {text}"));
        let rel = line.trim_start_matches("- ").split(' ').next().unwrap();
        assert_eq!(rel, "generated/banana/001.png", "the request's number names the file");
        assert!(line.contains("(image/png, 1×1, no transparency, "), "{line}");
        assert_eq!(std::fs::read(parent.workdir.join(rel)).unwrap(), PNG, "the bytes the model sent, as a file in the parent's copy");
        assert!(report.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.mime == "image/png")), "the file is attached too");
        // No bytes in the words a model reads.
        assert!(!text.contains("PNG\r\n") && text.len() < 700, "{text}");
        // The parent was woken with the report (the mock echoes what it got).
        f.until("the parent's turn on the report", |f| f.history(parent.room).iter().any(|m| m.author == Author::Agent(parent.id) && m.text().contains("generated/banana/"))).await;
        let listed = children(&f.core, &ctx(&parent)).await.unwrap();
        assert!(listed.iter().any(|c| c.name == "banana"), "{listed:?}");

        // A second picture never overwrites the first; a planted link is not followed.
        let dir = parent.workdir.join("generated/banana");
        let before: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        let stored = crate::attachments::add_as(&crate::attachments::dir(&f.core), AttachmentSource::Bytes { name: before[0].to_string_lossy().into_owned(), data: PNG.to_vec() }, 1 << 20, Some("image/png")).unwrap();
        let again = save_files(&crate::attachments::dir(&f.core), &parent.workdir, "banana", std::slice::from_ref(&stored), false);
        let path = again[0].1.clone().unwrap().path;
        assert_ne!(std::path::Path::new(&path).file_name().unwrap(), before[0].as_os_str(), "a new name: {path}");
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), parent.workdir.join("generated/evil")).unwrap();
        let refused = save_files(&crate::attachments::dir(&f.core), &parent.workdir, "evil", &[stored], false);
        assert!(refused[0].1.as_ref().is_err_and(|e| e.contains("not a plain folder")), "{refused:?}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ask_child_reaches_the_same_child_with_its_references_and_waits_for_the_report() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        std::fs::create_dir_all(parent.workdir.join("art")).unwrap();
        std::fs::write(parent.workdir.join("art/master.png"), PNG_ALPHA).unwrap();
        let c = ctx(&parent);

        // Waits by default for an image child; the reference reaches the model as an image.
        let r = ask_child(&f.core, &c, AskChild { files: vec!["art/master.png".into()], ..req("@pix", "Redraw it in blue.") }).await.unwrap();
        assert!(r.complete && r.request == 2, "{r:?}");
        assert_eq!(r.child.agent, kid.id);
        assert!(r.words.contains("saw 1 images: master.png (image/png)"), "{}", r.words);
        assert_eq!(r.files.len(), 1);
        assert_eq!(r.files[0].path, "generated/pix/002.png");
        assert_eq!((r.files[0].width, r.files[0].height, r.files[0].alpha), (1, 1, Some(false)));
        assert_eq!(r.attachments.len(), 1);
        assert_eq!(std::fs::read(parent.workdir.join("generated/pix/002.png")).unwrap(), PNG);
        // The request is in the child's thread, from the parent, with the file attached.
        let asked = f.history(kid.room).into_iter().find(|m| m.author == Author::Agent(parent.id) && m.text().starts_with("Request 2 from @cook: Redraw it in blue.")).expect("the request");
        assert!(asked.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.name == "master.png")));
        // The report is shown in the parent's room with the prompt, but the parent is not woken by it.
        f.until("the report shown", |f| count(f, parent.room, kid.id, "Prompt: Redraw it in blue.") == 1).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(count(&f, parent.room, parent.id, "002.png"), 0, "a waited report starts no turn");

        // A second spawn on the image model is the next request to the same child.
        let again = spawn_child(&f.core, &c, SpawnChild { model: Some("custom:painter:pic".into()), wait: Some(true), ..ask("A pear, please.") }).await.unwrap();
        assert_eq!((again.agent, again.status.as_str()), (kid.id, "finished"));
        assert!(again.summary.as_deref().is_some_and(|s| s.contains("generated/pix/003.png") && s.contains("Prompt: A pear, please.")), "{again:?}");
        assert_eq!(children(&f.core, &c).await.unwrap().len(), 1, "still one child");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_image_child_is_never_left_with_an_older_request_to_draw() {
        let f = fixture().await;
        let seen = with_painter(&f);
        let parent = f.agent("cook").await;
        spawn_child(&f.core, &ctx(&parent), SpawnChild { wait: Some(true), ..pic("Draw a banana.") }).await.unwrap();
        seen.lock().clear();
        for name in ["a.png", "b.png"] {
            std::fs::write(parent.workdir.join(name), PNG_ALPHA).unwrap();
        }
        let c = ctx(&parent);
        let words = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| if let mlc_llm::Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<String>();
        let files = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| if let mlc_llm::Content::Media(m) = c { Some(m.name.clone()) } else { None }).collect::<Vec<_>>();

        // Each request and each version of it goes alone with its own files.
        ask_child(&f.core, &c, AskChild { files: vec!["a.png".into()], variants: Some(2), ..req("pix", "Redraw the hat.") }).await.unwrap();
        ask_child(&f.core, &c, AskChild { files: vec!["b.png".into()], ..req("pix", "Only the kimono.") }).await.unwrap();
        let got = std::mem::take(&mut *seen.lock());
        let want = [("a.png", "Request 2 from @cook: Redraw the hat.\n\nVersion 1 of 2"), ("a.png", "Request 2 from @cook: Redraw the hat.\n\nVersion 2 of 2"), ("b.png", "Request 3 from @cook: Only the kimono.")];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (turns, (file, start)) in got.iter().zip(want) {
            assert_eq!(turns.len(), 1, "{turns:?}");
            assert_eq!(files(&turns[0]), [file]);
            assert!(words(&turns[0]).contains(start), "{turns:?}");
        }

        // A request that failed is not open when the next one comes; the answered ones are closed by their record.
        let failed = ask_child(&f.core, &c, req("pix", "Paint a break in the wall.")).await.unwrap();
        assert!(failed.files.is_empty(), "{failed:?}");
        ask_child(&f.core, &c, req("pix", "A pear, please.")).await.unwrap();
        let turns = seen.lock().last().unwrap().clone();
        let (last, before) = turns.split_last().unwrap();
        assert!(words(last).contains("A pear, please.") && before.iter().all(|t| files(t).is_empty()), "{turns:?}");
        // It brought no picture, so the last one the child made goes along, named.
        assert!(files(last).len() == 1 && words(last).contains(", the last picture you made here."), "{turns:?}");
        for pair in turns.windows(2).filter(|p| p[0].role == mlc_llm::Role::User) {
            if pair[1].role == mlc_llm::Role::Assistant {
                assert!(words(&pair[1]).contains("that request is finished"), "{pair:?}");
            } else {
                assert!(words(&pair[0]).contains("Paint a break") && words(&pair[0]).contains("got no answer"), "an open request: {pair:?}");
            }
        }
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn versions_start_from_the_same_picture_and_the_next_request_sees_all_of_them() {
        let f = fixture().await;
        let seen = with_painter(&f);
        let parent = f.agent("cook").await;
        let c = ctx(&parent);
        let files = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| if let mlc_llm::Content::Media(m) = c { Some((m.name.clone(), m.data.len())) } else { None }).collect::<Vec<_>>();
        let words = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| if let mlc_llm::Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<String>();
        spawn_child(&f.core, &c, SpawnChild { wait: Some(true), ..pic("Draw a banana.") }).await.unwrap();
        seen.lock().clear();
        ask_child(&f.core, &c, AskChild { variants: Some(3), ..req("pix", "Make it blue, alpha.") }).await.unwrap();
        for turns in seen.lock().drain(..) {
            assert_eq!(files(turns.last().unwrap()).iter().map(|f| f.1).collect::<Vec<_>>(), [PNG.len()], "the first picture, not the version before: {turns:?}");
        }
        ask_child(&f.core, &c, req("pix", "The second one, but darker.")).await.unwrap();
        let last = seen.lock().last().unwrap().last().unwrap().clone();
        assert_eq!(files(&last).iter().map(|f| f.1).collect::<Vec<_>>(), [PNG_ALPHA.len(); 3], "{last:?}");
        assert!((1..=3).all(|k| words(&last).contains(&format!(", picture {k} of the 3 you made last here.]"))), "{last:?}");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_that_a_pause_interrupts_is_finished_with_its_reference_and_reported_once() {
        let f = fixture().await;
        let seen = with_painter(&f);
        let parent = f.agent("cook").await;
        let c = ctx(&parent);
        let kid = spawn_child(&f.core, &c, SpawnChild { wait: Some(true), ..pic("Draw a banana.") }).await.unwrap();
        let room = f.core.agent_info(kid.agent).unwrap().room;
        std::fs::write(parent.workdir.join("ref.png"), PNG_ALPHA).unwrap();
        let asked = {
            let (core, c) = (f.core.clone(), c.clone());
            tokio::spawn(async move { ask_child(&core, &c, AskChild { files: vec!["ref.png".into()], save_as: Some("art/hat.png".into()), ..req("pix", "The line drops here.") }).await })
        };
        // (Its hold is placed after the words are shown, and the turn ends after that.)
        let paused = |f: &Fixture| crate::usage::goes_on(&f.core, kid.agent).is_some() && LEDGER.lock().get(&kid.agent).is_some_and(|q| q[0].paused);
        f.until("the pause", paused).await;
        assert_eq!(count(&f, room, kid.agent, "Paused: the provider broke off"), 1);
        crate::usage::testing::advance_clock(&f.daemon, 10 * 60_000);
        let r = tokio::time::timeout(Duration::from_secs(30), asked).await.expect("the wait ends with the picture").unwrap().unwrap();
        assert!(r.complete && r.files.len() == 1 && r.files[0].path == "art/hat.png", "{r:?}");
        assert!(r.words.contains("saw 1 images: ref.png"), "{}", r.words);
        let turns = seen.lock().last().unwrap().clone();
        assert_eq!(turns.len(), 1, "alone, with the words of the resume: {turns:?}");
        assert!(format!("{turns:?}").contains(mlc_protocol::usage::RESUMED_NOTICE), "{turns:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(count(&f, parent.room, kid.agent, "your helper @pix"), 2, "one report per request: {:?}", f.history(parent.room));

        // The owner ends a pause without continuing: the request is over, the next one is taken.
        crate::usage::testing::advance_clock(&f.daemon, -10 * 60_000);
        seen.lock().clear();
        let asked = {
            let (core, c) = (f.core.clone(), c.clone());
            tokio::spawn(async move { ask_child(&core, &c, req("pix", "Again the line drops.")).await })
        };
        f.until("the second pause", paused).await;
        crate::usage::handle(&f.core, Request::CancelHold { agent: Some(kid.agent), provider: None }).await.unwrap();
        let r = tokio::time::timeout(Duration::from_secs(30), asked).await.expect("the wait ends").unwrap().unwrap();
        assert!(!r.complete && r.failed[0].contains("ended the pause without continuing"), "{r:?}");
        assert!(ask_child(&f.core, &c, req("pix", "A pear.")).await.unwrap().complete);
        f.daemon.shutdown().await;
    }

    /// How often the painter was asked for `what` (in the newest words it was given).
    fn drawn(seen: &parking_lot::Mutex<Vec<Vec<mlc_llm::Turn>>>, what: &str) -> usize {
        seen.lock().iter().filter(|turns| turns.last().is_some_and(|t| t.content.iter().any(|c| matches!(c, mlc_llm::Content::Text { text } if text.contains(what))))).count()
    }

    /// The parent, its image child `@pix` (whose first answer was reported) and what the painter was asked since.
    async fn asked_family(f: &Fixture) -> (AgentInfo, AgentInfo, Arc<parking_lot::Mutex<Vec<Vec<mlc_llm::Turn>>>>) {
        let seen = with_painter(f);
        let parent = f.agent("cook").await;
        let kid = spawn_child(&f.core, &ctx(&parent), SpawnChild { wait: Some(true), ..pic("Draw a banana.") }).await.unwrap();
        f.until("at rest", |f| f.core.agent_rt(kid.agent).is_some_and(|rt| rt.handle.at_rest())).await;
        seen.lock().clear();
        (parent, f.core.agent_info(kid.agent).unwrap(), seen)
    }

    const HOUR: i64 = 3_600_000;

    /// Another agent on the account of the child `agent` reaches its limit: both are held for an hour, and the child was
    /// not in the middle of anything.
    async fn hold(f: &Fixture, agent: AgentId) {
        let kid = f.core.agent_info(agent).unwrap();
        let spec = AgentSpec { name: "other".into(), ..kid.spec.clone() };
        let req = Request::SpawnAgent { category: f.category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None };
        let Response::Agent(other) = f.daemon.request(req).await.unwrap() else { panic!("no agent") };
        let until = crate::usage::testing::now(&f.daemon) + HOUR as u64;
        crate::usage::testing::limit_reached(&f.daemon, other.id, Some(until), None, mlc_protocol::usage::HoldReason::LimitReached).await;
        assert!(f.core.agent_info(agent).unwrap().meta.hold.is_some() && crate::usage::goes_on(&f.core, agent).is_none());
    }

    fn queued(f: &Fixture, agent: AgentId) -> usize { f.core.agent_info(agent).unwrap().meta.hold.map_or(0, |h| h.queued.len()) }

    /// The agent goes on after its limit and has nothing more to do.
    async fn limit_resets(f: &Fixture, agent: AgentId) {
        crate::usage::testing::advance_clock(&f.daemon, 2 * HOUR);
        f.until("the end of the hold", |f| f.core.agent_info(agent).unwrap().meta.hold.is_none()).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        f.until("its rest", |f| f.core.agent_rt(agent).is_none_or(|rt| rt.handle.at_rest())).await;
    }

    async fn owner_says(f: &Fixture, room: Room, text: &str) { f.daemon.request(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await.unwrap(); }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Given {
        /// It waits on the hold of the child.
        Parked,
        /// The child was paused in the middle of it.
        Paused,
        /// It is in the mailbox of the child, which does something else.
        Behind,
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_that_was_reported_as_given_up_is_not_drawn_later() {
        for given in [Given::Parked, Given::Paused, Given::Behind] {
            let f = fixture().await;
            let (parent, kid, seen) = asked_family(&f).await;
            let c = ctx(&parent);
            let pear = if given == Given::Paused { "A pear, and the line drops." } else { "A pear." };
            match given {
                Given::Parked => hold(&f, kid.id).await,
                Given::Paused => {}
                Given::Behind => {
                    owner_says(&f, kid.room, "A hat, slowly.").await;
                    f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
                }
            }
            ask_child(&f.core, &c, AskChild { wait: Some(false), ..req("pix", pear) }).await.unwrap();
            f.until("the request in its place", |f| match given {
                Given::Parked => queued(f, kid.id) == 1,
                Given::Paused => crate::usage::goes_on(&f.core, kid.id).is_some() && LEDGER.lock().get(&kid.id).is_some_and(|q| q[0].paused),
                Given::Behind => f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.queued()),
            })
            .await;
            let before = drawn(&seen, "A pear");
            f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap();
            f.until("the report", |f| count(f, parent.room, kid.id, "@pix was turned off before it finished") == 1).await;
            // The child is brought back, by a request or by the owner, and its limit resets.
            if given == Given::Behind {
                f.core.agent_on(&AgentRef::Id { id: kid.id }, None).await.unwrap();
                owner_says(&f, kid.room, "A shoe, and the line drops.").await;
                f.until("the pause", |f| crate::usage::goes_on(&f.core, kid.id).is_some()).await;
                limit_resets(&f, kid.id).await;
                f.until("the shoe", |_| drawn(&seen, "A shoe") == 2).await;
            } else {
                limit_resets(&f, kid.id).await;
            }
            let r = ask_child(&f.core, &c, req("pix", "A plum.")).await.unwrap();
            assert!(r.complete && r.files.len() == 1, "{given:?}: {r:?}");
            tokio::time::sleep(Duration::from_millis(400)).await;
            let asked = seen.lock().iter().map(|t| format!("{:?}", t.last())).filter(|t| t.contains("A pear")).count();
            assert_eq!(asked, before, "{given:?}: it was given up: {:?}", seen.lock());
            assert_eq!(count(&f, parent.room, kid.id, "Prompt: A pear"), 1, "{given:?}: {:?}", f.history(parent.room));
            assert_eq!(count(&f, parent.room, kid.id, "Prompt: A plum."), 1, "{given:?}: {:?}", f.history(parent.room));
            f.daemon.shutdown().await;
        }
    }

    /// The report of the request that said `prompt`, once it is there: its words and the names of the files in it.
    async fn report_of(f: &Fixture, parent: &AgentInfo, kid: AgentId, prompt: &str) -> (String, Vec<String>) {
        let find = |f: &Fixture| f.history(parent.room).into_iter().filter(|m| m.author == Author::Agent(kid) && m.text().contains(&format!("Prompt: {prompt}"))).collect::<Vec<_>>();
        f.until("the report", |f| !find(f).is_empty()).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let all = find(f);
        assert_eq!(all.len(), 1, "one report: {all:#?}");
        (all[0].text(), all[0].parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.mime.clone()) } else { None }).collect())
    }

    /// The child goes on with its request in hand when a limit resets.
    fn paused_in_hand(f: &Fixture, kid: AgentId) -> bool { crate::usage::goes_on(&f.core, kid).is_some() && LEDGER.lock().get(&kid).is_some_and(|q| q[0].paused) }

    fn pear(text: &str) -> AskChild { AskChild { wait: Some(false), save_as: Some("art/pear.png".into()), ..req("pix", text) } }

    /// The owner's message (a JPEG) and the parent's request (a PNG) wait for the same limit, either one first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_report_of_a_request_has_only_what_was_made_for_it() {
        for owner_first in [true, false] {
            let f = fixture().await;
            let (parent, kid, seen) = asked_family(&f).await;
            if owner_first {
                owner_says(&f, kid.room, "A hat as jpeg, slowly, and the line drops.").await;
                f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
                ask_child(&f.core, &ctx(&parent), pear("A pear.")).await.unwrap();
            } else {
                ask_child(&f.core, &ctx(&parent), pear("A pear, slowly, and the line drops.")).await.unwrap();
                f.until("the pear", |_| drawn(&seen, "A pear") == 1).await;
                owner_says(&f, kid.room, "A hat as jpeg.").await;
            }
            f.until("both wait", |f| paused_in_hand(f, kid.id) && f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.at_rest())).await;
            limit_resets(&f, kid.id).await;
            let (report, files) = report_of(&f, &parent, kid.id, "A pear").await;
            assert!(report.contains("- art/pear.png (") && files == ["image/png"], "owner first {owner_first}: {report} {files:?}");
            assert_eq!(std::fs::read_dir(parent.workdir.join("art")).unwrap().count(), 1, "owner first {owner_first}");
            let (_, files) = report_of(&f, &parent, kid.id, "A hat").await;
            assert_eq!(files, ["image/jpeg"], "owner first {owner_first}");
            assert_eq!((drawn(&seen, "A hat"), drawn(&seen, "A pear")), if owner_first { (2, 1) } else { (1, 2) });
            f.daemon.shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_crash_after_the_picture_of_a_request_leaves_it_that_picture() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        ask_child(&f.core, &ctx(&parent), pear("A pear, slowly, and the line drops.")).await.unwrap();
        f.until("the pear", |_| drawn(&seen, "A pear") == 1).await;
        owner_says(&f, kid.room, "A hat as jpeg, slowly.").await;
        f.until("both wait", |f| paused_in_hand(f, kid.id) && f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.at_rest())).await;
        crate::usage::testing::advance_clock(&f.daemon, 2 * HOUR);
        f.until("the hat is made", |_| drawn(&seen, "A hat") == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (f, seen) = again(f, true).await;
        f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
        let (report, files) = report_of(&f, &parent, kid.id, "A pear").await;
        assert!(report.contains("- art/pear.png (") && files == ["image/png"], "{report} {files:?}");
        assert_eq!(drawn(&seen, "A pear"), 0, "it is not paid for again");
        f.daemon.shutdown().await;
    }

    /// The owner's paused message is refused by the model when it goes on; the parent's request waits behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failure_of_the_message_before_it_is_not_the_answer_to_a_request() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        owner_says(&f, kid.room, "A hat, slowly, and the line drops, then a break.").await;
        f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
        ask_child(&f.core, &ctx(&parent), pear("A pear.")).await.unwrap();
        f.until("both wait", |f| paused_in_hand(f, kid.id)).await;
        limit_resets(&f, kid.id).await;
        let (report, files) = report_of(&f, &parent, kid.id, "A pear.").await;
        assert!(!report.contains("failed") && files == ["image/png"], "{report}");
        let (report, _) = report_of(&f, &parent, kid.id, "A hat").await;
        assert!(report.contains("the painter broke"), "{report}");
        assert_eq!((drawn(&seen, "A hat"), drawn(&seen, "A pear")), (2, 1));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn giving_up_a_request_leaves_the_owners_paused_one() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        owner_says(&f, kid.room, "A hat, slowly, and the line drops.").await;
        f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
        ask_child(&f.core, &ctx(&parent), pear("A pear.")).await.unwrap();
        f.until("both wait", |f| paused_in_hand(f, kid.id) && f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.at_rest())).await;
        f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap();
        let (report, _) = report_of(&f, &parent, kid.id, "A pear.").await;
        assert!(report.contains("was turned off"), "{report}");
        limit_resets(&f, kid.id).await;
        f.core.agent_on(&AgentRef::Id { id: kid.id }, None).await.unwrap();
        f.until("the hat again", |_| drawn(&seen, "A hat") == 2).await;
        f.until("its rest", |f| f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.at_rest())).await;
        assert_eq!(drawn(&seen, "A pear"), 0);
        f.daemon.shutdown().await;
    }

    /// The parent was told that its request with a reference is not done; its next one goes to the model alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_request_after_a_given_up_one_goes_without_its_words_and_files() {
        for how in ["cancel", "off", "stop", "delete"] {
            let f = fixture().await;
            let (parent, kid, seen) = asked_family(&f).await;
            std::fs::write(parent.workdir.join("pearref.png"), PNG_ALPHA).unwrap();
            let text = if how == "stop" { "A pear, slowly." } else { "A pear, and the line drops." };
            ask_child(&f.core, &ctx(&parent), AskChild { files: vec!["pearref.png".into()], ..pear(text) }).await.unwrap();
            if how == "stop" {
                f.until("the pear", |_| drawn(&seen, "A pear") == 1).await;
            } else {
                f.until("the pause", |f| paused_in_hand(f, kid.id)).await;
            }
            match how {
                "cancel" => { crate::usage::handle(&f.core, Request::CancelHold { agent: Some(kid.id), provider: None }).await.unwrap(); }
                "off" => { f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap(); }
                "stop" => { f.core.agent_rt(kid.id).unwrap().handle.cancel(); }
                _ => {
                    let asked = f.history(kid.room).iter().rfind(|m| m.text().contains("A pear")).unwrap().id;
                    crate::manage::delete_message(&f.core, asked).await.unwrap();
                }
            }
            // Told at once, not when the limit resets.
            let (report, files) = report_of(&f, &parent, kid.id, "A pear").await;
            assert!(report.contains(" failed: ") && files.is_empty(), "{how}: {report}");
            assert!(crate::usage::goes_on(&f.core, kid.id).is_none(), "{how}: nothing else waits for the limit");
            limit_resets(&f, kid.id).await;
            assert_eq!(seen.lock().len(), 1, "{how}: {:?}", seen.lock());
            let r = ask_child(&f.core, &ctx(&parent), req("pix", "A plum.")).await.unwrap();
            assert!(r.complete && !r.words.contains("pearref"), "{how}: {r:?}");
            let last = format!("{:?}", seen.lock().last().unwrap().last());
            assert!(last.contains("A plum.") && !last.contains("A pear") && !last.contains("pearref"), "{how}: {last}");
            f.daemon.shutdown().await;
        }
    }

    /// Between two answers nothing is being written: only what the agent stored says that it goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_crash_between_two_answers_is_gone_on_after() {
        let f = fixture().await;
        let (_, kid, seen) = asked_family(&f).await;
        owner_says(&f, kid.room, "A hat, slowly, and the line drops.").await;
        f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
        owner_says(&f, kid.room, "A pear.").await;
        f.until("both wait", |f| crate::usage::goes_on(&f.core, kid.id).is_some() && f.core.agent_rt(kid.id).is_some_and(|rt| rt.handle.at_rest())).await;
        limit_resets(&f, kid.id).await;
        f.until("both", |_| (drawn(&seen, "A hat"), drawn(&seen, "A pear")) == (2, 1)).await;
        // As it was stored at the end of the first answer; the message of the second was never written.
        let mut list: serde_json::Value = serde_json::from_str(&crate::resume::load_requests(&f.core, kid.id).unwrap()).unwrap();
        let ask = list.as_array_mut().unwrap().last_mut().unwrap();
        (ask["done"], ask["going"], ask["dropped"], ask["made"], ask["text"]) = (json!(false), json!(true), json!(true), json!([]), json!("A pear."));
        let answer = f.history(kid.room).iter().rfind(|m| m.author == Author::Agent(kid.id)).unwrap().id;
        f.core.store.delete_message(answer).unwrap();
        f.daemon.shutdown().await;
        crate::resume::save_requests(&f.core, kid.id, list.to_string());
        let (f, seen) = again(f, false).await;
        f.until("the pear", |_| drawn(&seen, "A pear") == 1).await;
        assert_eq!(drawn(&seen, "A hat"), 0);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_turn_before_it_does_not_give_up_a_request_that_the_child_goes_on_with() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        owner_says(&f, kid.room, "A hat, slowly, and a break.").await;
        f.until("the hat", |_| drawn(&seen, "A hat") == 1).await;
        let r = ask_child(&f.core, &ctx(&parent), req("pix", "A pear.")).await.unwrap();
        assert!(r.complete && r.files.len() == 1, "{r:?}");
        assert_eq!(drawn(&seen, "A pear."), 1);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_that_waits_for_a_limit_keeps_its_place_when_the_online_cap_is_full() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        hold(&f, kid.id).await;
        ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), ..req("pix", "A pear.") }).await.unwrap();
        // Idle, and the least recently active of all: it was the first to go.
        for a in f.core.list_agents(Some(f.category)).unwrap().iter().filter(|a| a.id != kid.id) {
            f.core.activity.touch(&f.core.store, a.id);
        }
        f.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(2));
        let more = f.agent("more").await;
        let on = |f: &Fixture, id: AgentId| f.core.effective_state(&f.core.agent_info(id).unwrap()).lifecycle().is_online();
        assert!(on(&f, more.id) && on(&f, kid.id), "{:?}", f.history(kid.room));
        assert_eq!(count(&f, parent.room, kid.id, "turned off"), 0);
        limit_resets(&f, kid.id).await;
        f.until("the report", |f| count(f, parent.room, kid.id, "Prompt: A pear.") == 1).await;
        assert_eq!((drawn(&seen, "A pear."), count(&f, parent.room, kid.id, "Prompt: A pear.")), (1, 1));
        // Its request is over: it can go like any other.
        assert!(!has_requests(kid.id));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_parent_that_did_not_wait_reads_what_the_model_said_instead_of_a_picture() {
        let f = fixture().await;
        let (parent, kid, _) = asked_family(&f).await;
        ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), ..req("pix", "A pear, words only.") }).await.unwrap();
        f.until("the report", |f| count(f, parent.room, kid.id, "Prompt: A pear") == 1).await;
        assert_eq!(count(&f, parent.room, kid.id, "failed: it answered without a file\nIt said: I cannot draw that person."), 1, "{:?}", f.history(parent.room));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn versions_that_were_due_while_quiesced_are_made_at_resume() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), variants: Some(3), ..req("pix", "A pear, slowly.") }).await.unwrap();
        f.until("version 1", |_| drawn(&seen, "A pear") == 1).await;
        crate::quiesce::quiesce(&f.core, 10_000).await.unwrap();
        f.until("version 1 saved", |_| LEDGER.lock().get(&kid.id).is_some_and(|q| q[0].saved.len() == 1 && q[0].asked.is_none())).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!((drawn(&seen, "A pear"), count(&f, parent.room, kid.id, "Prompt: A pear")), (1, 0), "{:?}", f.history(parent.room));
        crate::quiesce::resume(&f.core);
        f.until("the report", |f| count(f, parent.room, kid.id, "Prompt: A pear") == 1).await;
        assert_eq!((drawn(&seen, "A pear"), count(&f, parent.room, kid.id, "Did not work")), (3, 0), "{:?}", f.history(parent.room));
        f.daemon.shutdown().await;
    }

    /// The hand-over itself falls into the quiesce: posted, not taken, handed over once at resume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_whose_hand_over_met_a_quiesce_is_handed_over_at_resume() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap();
        let busy = f.core.lifecycle.lock().await;
        ask_child_later(&f, &parent, "A pear.");
        f.until("the hand-over", |_| LEDGER.lock().get(&kid.id).is_some_and(|q| q[0].delivering)).await;
        crate::quiesce::quiesce(&f.core, 0).await.unwrap();
        drop(busy);
        f.until("the wait", |_| LEDGER.lock().get(&kid.id).is_some_and(|q| !q[0].delivering && q[0].asked.is_some())).await;
        crate::quiesce::resume(&f.core);
        f.until("the report", |f| count(f, parent.room, kid.id, "Prompt: A pear.") == 1).await;
        assert_eq!((drawn(&seen, "A pear."), count(&f, parent.room, kid.id, "Did not work")), (1, 0), "{:?}", f.history(parent.room));
        f.daemon.shutdown().await;
    }

    fn ask_child_later(f: &Fixture, parent: &AgentInfo, text: &str) {
        let (core, c, r) = (f.core.clone(), ctx(parent), AskChild { wait: Some(false), ..req("pix", text) });
        tokio::spawn(async move { ask_child(&core, &c, r).await });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_child_is_not_started_again_for_a_request() {
        let f = fixture().await;
        let (parent, kid, _) = asked_family(&f).await;
        owner_says(&f, kid.room, "A hat, and a break.").await;
        f.until("the failure", |f| matches!(f.core.agent_info(kid.id).unwrap().state, AgentState::Failed { .. })).await;
        // Starting it again would stop what it does next: a message that waits, whose cancelled answer was then taken
        // for the answer to the request.
        let before = f.core.agent_rt(kid.id).unwrap();
        let r = ask_child(&f.core, &ctx(&parent), req("pix", "A pear.")).await.unwrap();
        assert!(r.complete && r.files.len() == 1, "{r:?}");
        assert!(Arc::ptr_eq(&before, &f.core.agent_rt(kid.id).unwrap()));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_that_can_never_be_handed_over_is_reported() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        let c = ctx(&parent);
        hold(&f, kid.id).await;
        // Its message is deleted while it waits for the limit.
        ask_child(&f.core, &c, AskChild { wait: Some(false), ..req("pix", "A pear.") }).await.unwrap();
        let asked = f.history(kid.room).iter().rfind(|m| m.text().contains("A pear.")).unwrap().id;
        crate::manage::delete_message(&f.core, asked).await.unwrap();
        f.until("the report", |f| count(f, parent.room, kid.id, "its message was deleted before it was read\nPrompt: A pear.") == 1).await;
        // Its hold keeps as many messages as it can.
        for n in 0..mlc_protocol::usage::MAX_QUEUED {
            owner_says(&f, kid.room, &format!("Hat {n}.")).await;
        }
        let r = ask_child(&f.core, &c, AskChild { timeout_s: Some(20), ..req("pix", "A plum.") }).await.unwrap();
        assert!(!r.complete && r.failed[0].contains("already has 64 messages waiting"), "{r:?}");
        assert_eq!(drawn(&seen, "A p"), 0);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_whose_setting_changes_while_it_waits_for_a_limit_keeps_its_request() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        hold(&f, kid.id).await;
        ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), ..req("pix", "A pear.") }).await.unwrap();
        // Its actor stops and starts again.
        let patch = AgentPatch { name: Some("brush".into()), ..Default::default() };
        f.daemon.request(Request::UpdateAgent { id: kid.id, patch }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        limit_resets(&f, kid.id).await;
        f.until("the report", |f| count(f, parent.room, kid.id, "Prompt: A pear.") == 1).await;
        assert_eq!((drawn(&seen, "A pear."), count(&f, parent.room, kid.id, "turned off")), (1, 0));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_turned_off_while_a_version_is_saved_stays_off_and_draws_no_more() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        // Version 1 of 3 is answered and being saved, one more request waits: the watcher called `complete_version`.
        let answer = f.history(kid.room).into_iter().rfind(|m| m.author == Author::Agent(kid.id)).unwrap();
        let request = |n: u32, text: &str, variants: u8, reply: Option<MessageId>| Pending {
            n,
            parent: parent.id,
            parent_name: "cook".into(),
            category: kid.category,
            room: kid.room,
            first: false,
            opts: RequestOpts { text: text.into(), files: vec![], save_as: None, variants, cut: false, memory: vec![] },
            sent: u8::from(reply.is_some()),
            asked: reply.map(|_| MessageId::new()),
            reply,
            delivering: false,
            paused: false,
            abandoned: false,
            saved: vec![],
            attachments: vec![],
            failed: vec![],
            words: vec![],
            notes: vec![],
            report: None,
            waiter: None,
        };
        let queue = [request(7, "Hats.", 3, Some(answer.id)), request(8, "A pear.", 1, None)];
        LEDGER.lock().insert(kid.id, queue.into());
        f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap();
        complete_version(f.core.clone(), kid.id, answer.id, MessageStatus::Complete).await;
        f.until("both reports", |f| count(f, parent.room, kid.id, "Prompt: Hats.") == 1 && count(f, parent.room, kid.id, "Prompt: A pear.") == 1).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!((seen.lock().len(), f.core.effective_state(&f.core.agent_info(kid.id).unwrap()).lifecycle()), (0, Lifecycle::Offline));
        let said = f.history(parent.room).iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
        assert!(said.contains("- generated/pix/007-v1.png (") && said.contains("- @pix was turned off: the other 2 versions were not made"), "{said}");
        assert!(said.contains("@pix was turned off: this request was not handed over"), "{said}");

        // The last version of the last request: nothing is missing.
        LEDGER.lock().insert(kid.id, [request(9, "A plum.", 1, Some(answer.id))].into());
        complete_version(f.core.clone(), kid.id, answer.id, MessageStatus::Complete).await;
        f.until("the third report", |f| count(f, parent.room, kid.id, "Prompt: A plum.") == 1).await;
        assert_eq!(count(&f, parent.room, kid.id, "not made"), 1);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ending_a_hold_without_continuing_ends_the_request_that_waited_on_it() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        hold(&f, kid.id).await;
        ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), ..req("pix", "A pear.") }).await.unwrap();
        assert_eq!(queued(&f, kid.id), 1);
        crate::usage::handle(&f.core, Request::CancelHold { agent: Some(kid.id), provider: None }).await.unwrap();
        let r = ask_child(&f.core, &ctx(&parent), AskChild { timeout_s: Some(20), ..req("pix", "A plum.") }).await.unwrap();
        assert!(r.complete && r.files.len() == 1, "{r:?}");
        assert_eq!((drawn(&seen, "A pear."), count(&f, parent.room, kid.id, "it waited for a limit, and the owner ended the pause without continuing\nPrompt: A pear.")), (0, 1), "{:?}", f.history(parent.room));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stopping_the_parent_while_its_request_is_handed_over_leaves_nothing_stuck() {
        let f = fixture().await;
        let (parent, kid, seen) = asked_family(&f).await;
        f.core.agent_off(&AgentRef::Id { id: kid.id }, true).await.unwrap();
        // Bringing the child online takes its time: somebody else is being turned on or off.
        let busy = f.core.lifecycle.lock().await;
        let asked = {
            let (core, c) = (f.core.clone(), ctx(&parent));
            tokio::spawn(async move { ask_child(&core, &c, req("pix", "A pear.")).await })
        };
        f.until("the hand-over", |_| LEDGER.lock().get(&kid.id).is_some_and(|q| q[0].delivering)).await;
        asked.abort();
        assert!(asked.await.is_err_and(|e| e.is_cancelled()));
        drop(busy);
        let r = ask_child(&f.core, &ctx(&parent), AskChild { timeout_s: Some(20), ..req("pix", "A plum.") }).await.unwrap();
        assert!(r.complete, "{r:?}");
        assert_eq!((drawn(&seen, "A pear."), count(&f, parent.room, kid.id, "Prompt: A pear.")), (1, 1), "it is drawn once and reported");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clearing_the_conversation_of_a_paused_agent_leaves_it_nothing_to_go_on_with() {
        let f = fixture().await;
        let (_, kid, seen) = asked_family(&f).await;
        // The owner's own words: one paused, one that waits, one that waits in another room.
        let lobby = f.agent("lobby").await.room;
        owner_says(&f, kid.room, "A hat, and the line drops.").await;
        f.until("the pause", |f| crate::usage::goes_on(&f.core, kid.id).is_some()).await;
        owner_says(&f, kid.room, "A shoe.").await;
        owner_says(&f, lobby, "@pix a glove.").await;
        f.until("the queue", |f| queued(f, kid.id) == 2).await;
        f.daemon.request(Request::ClearRoom { room: kid.room }).await.unwrap();
        assert_eq!(queued(&f, kid.id), 1, "what was erased waits no more");
        limit_resets(&f, kid.id).await;
        f.until("the glove", |_| drawn(&seen, "a glove") == 1).await;
        let asked = seen.lock().len();
        assert_eq!(asked, 2, "only what is still there: {:?}", seen.lock());
        f.daemon.shutdown().await;

        // Nothing is left at all: the agent is told nothing.
        let f = fixture().await;
        let (_, kid, seen) = asked_family(&f).await;
        owner_says(&f, kid.room, "A scarf, and the line drops.").await;
        f.until("the pause", |f| crate::usage::goes_on(&f.core, kid.id).is_some()).await;
        f.daemon.request(Request::ClearRoom { room: kid.room }).await.unwrap();
        limit_resets(&f, kid.id).await;
        assert_eq!((seen.lock().len(), f.history(kid.room).len()), (1, 0), "{:?}", f.history(kid.room));
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clearing_the_conversation_of_a_held_child_ends_the_request_it_had() {
        for given in [Given::Paused, Given::Parked] {
            let f = fixture().await;
            let (parent, kid, seen) = asked_family(&f).await;
            let paused = given == Given::Paused;
            let text = if paused { "A pear, and the line drops." } else { "A pear." };
            if !paused {
                hold(&f, kid.id).await;
            }
            ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(false), ..req("pix", text) }).await.unwrap();
            f.until("the wait", |f| match given {
                Given::Paused => crate::usage::goes_on(&f.core, kid.id).is_some() && LEDGER.lock().get(&kid.id).is_some_and(|q| q[0].paused),
                _ => queued(f, kid.id) == 1,
            })
            .await;
            f.daemon.request(Request::ClearRoom { room: kid.room }).await.unwrap();
            f.until("the report", |f| count(f, parent.room, kid.id, &format!("the conversation of @pix was cleared before it finished\nPrompt: {text}")) == 1).await;
            limit_resets(&f, kid.id).await;
            assert!(ask_child(&f.core, &ctx(&parent), AskChild { timeout_s: Some(20), ..req("pix", "A plum.") }).await.unwrap().complete);
            let asked = (drawn(&seen, "A pear"), drawn(&seen, "A plum."));
            assert_eq!(asked, (usize::from(paused), 1), "{given:?}: {:?}", seen.lock());
            f.daemon.shutdown().await;
        }
    }

    /// The daemon of `f` ends in the middle of its work and another one goes on from its data: after a clean stop, or
    /// (`crash`) from what was on the disk at that moment.
    async fn again(f: Fixture, crash: bool) -> (Fixture, Arc<parking_lot::Mutex<Vec<Vec<mlc_llm::Turn>>>>) {
        let copy = f._dir.path().join("then");
        if crash {
            let ok = std::process::Command::new("cp").arg("-R").arg(f._dir.path().join("h")).arg(&copy).status().unwrap();
            // (A socket cannot be copied; everything else is.)
            assert!(copy.join("mlcd.lock").exists(), "{ok}");
        }
        f.daemon.shutdown().await;
        let Fixture { _dir, daemon, core, category } = f;
        // The ledger of this process is gone with it (other tests have children of their own there).
        LEDGER.lock().retain(|c, _| core.agent_info(*c).is_err());
        drop((daemon, core));
        if crash {
            std::fs::remove_dir_all(_dir.path().join("h")).unwrap();
            std::fs::rename(&copy, _dir.path().join("h")).unwrap();
        }
        let painter = Painter::default();
        let seen = painter.0.clone();
        let mut cfg = config(_dir.path());
        cfg.extra_backends = vec![mlc_llm::Backend::Chat(Arc::new(painter))];
        let daemon = Daemon::start(cfg).await.expect("daemon starts again");
        let core = daemon.core.clone();
        (Fixture { _dir, daemon, core, category }, seen)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn open_requests_survive_a_restart_and_a_crash_with_their_names_and_one_report_each() {
        for crash in [false, true] {
            let f = fixture().await;
            let (parent, kid) = painter_family(&f).await;
            let c = ctx(&parent);
            let started = |f: &Fixture, what: &str| f.history(kid.room).iter().any(|m| m.author == Author::Agent(kid.id) && m.status == MessageStatus::Streaming && f.core.agent_rt(kid.id).and_then(|rt| rt.handle.current_input()).and_then(|i| f.core.store.get_message(i).ok().flatten()).is_some_and(|i| i.text().contains(what)));
            let opts = |text: &str, file: &str, n: u8| AskChild { save_as: Some(file.into()), variants: Some(n), wait: Some(false), ..req("pix", text) };
            ask_child(&f.core, &c, opts("Three hats, slowly.", "art/hat.png", 2)).await.unwrap();
            ask_child(&f.core, &c, opts("A pear.", "art/pear.png", 1)).await.unwrap();
            // In the middle of the second version.
            f.until("the second version", |f| started(f, "Version 2 of 2")).await;
            assert!(parent.workdir.join("art/hat-v1.png").is_file());
            assert!(still_open(&f.core, parent.id).starts_with("\n\nStill being worked on: request 2 to @pix, request 3 to @pix. "), "{}", still_open(&f.core, parent.id));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let (f, seen) = again(f, crash).await;
            f.until("both reports", |f| count(f, parent.room, kid.id, "Prompt: ") == 3).await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            let reports: Vec<String> = f.history(parent.room).iter().filter(|m| m.author == Author::Agent(kid.id)).map(|m| m.text()).collect();
            assert_eq!(reports.len(), 3, "crash {crash}: one report per request: {reports:#?}");
            assert!(reports[1].contains("- art/hat-v1.png (") && reports[1].contains("- art/hat-v2.png (") && !reports[1].contains("Did not work"), "crash {crash}: {}", reports[1]);
            assert!(reports[2].contains("- art/pear.png ("), "crash {crash}: {}", reports[2]);
            for file in ["art/hat-v1.png", "art/hat-v2.png", "art/pear.png"] {
                assert!(parent.workdir.join(file).is_file(), "crash {crash}: {file}");
            }
            assert_eq!(std::fs::read_dir(parent.workdir.join("art")).unwrap().count(), 3, "crash {crash}: nothing twice");
            assert!(!parent.workdir.join("generated/pix/image-1.png").exists());
            assert_eq!(seen.lock().len(), 2, "crash {crash}: only what was missing is drawn");
            assert!(f.core.store.list_settings(REQUESTS_PREFIX).unwrap().is_empty(), "nothing is open any more");
            f.daemon.shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_message_behind_the_running_one_is_done_after_a_crash_too() {
        let f = fixture().await;
        let (_, kid) = painter_family(&f).await;
        for text in ["A hat, slowly.", "A plum."] {
            f.daemon.request(Request::PostMessage { room: kid.room, text: text.into(), attachments: vec![] }).await.unwrap();
        }
        f.until("the plum waits", |f| crate::resume::load_waiting(&f.core, kid.id).is_some_and(|w| w.contains("A plum."))).await;
        f.until("the hat is being made", |f| f.history(kid.room).iter().any(|m| m.author == Author::Agent(kid.id) && m.status == MessageStatus::Streaming)).await;
        let (f, seen) = again(f, true).await;
        f.until("both", |_| seen.lock().len() == 2).await;
        let words = format!("{:?}", seen.lock());
        assert!(words.contains("A hat, slowly.") && words.contains("A plum."), "{words}");
        f.until("nothing waits", |f| crate::resume::load_waiting(&f.core, kid.id).is_none()).await;
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_that_was_answered_or_never_begun_when_mlcd_went_is_told_apart() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let c = ctx(&parent);
        // Stopped between the answer and its report: the answer is there, the ledger does not know.
        ask_child(&f.core, &c, AskChild { save_as: Some("a.png".into()), wait: Some(false), ..req("pix", "One slowly.") }).await.unwrap();
        let stored = |f: &Fixture| f.core.store.get_setting(&format!("{REQUESTS_PREFIX}{}", kid.id)).unwrap();
        f.until("the answer in hand", |f| stored(f).is_some_and(|row| !row[1][0]["reply"].is_null())).await;
        let mut row = stored(&f).unwrap();
        f.until("its report", |f| count(f, parent.room, kid.id, "Prompt: One slowly.") == 1).await;
        std::fs::remove_file(parent.workdir.join("a.png")).unwrap();
        // And one behind it that was never handed over.
        let mut next = row[1][0].clone();
        (next["n"], next["sent"], next["asked"], next["reply"]) = (json!(9), json!(0), json!(null), json!(null));
        (next["opts"]["text"], next["opts"]["save_as"]) = (json!("A plum."), json!("b.png"));
        row[1].as_array_mut().unwrap().push(next);
        let (key, before) = (format!("{REQUESTS_PREFIX}{}", kid.id), count(&f, kid.room, kid.id, ""));
        f.core.store.set_setting(&key, &row).unwrap();
        let (f, seen) = again(f, false).await;
        f.until("both reports", |f| count(f, parent.room, kid.id, "Prompt: ") == 4).await;
        assert!(parent.workdir.join("a.png").is_file() && parent.workdir.join("b.png").is_file());
        assert_eq!((seen.lock().len(), count(&f, kid.room, kid.id, "")), (1, before + 1), "the answered one is not drawn again");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn files_outside_the_working_copy_are_refused_and_nothing_is_asked() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let c = ctx(&parent);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.png"), PNG).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.png"), parent.workdir.join("link.png")).unwrap();
        let before = f.history(kid.room).len();
        for path in [outside.path().join("secret.png").to_string_lossy().into_owned(), "../secret.png".into(), ".git/HEAD".into(), "link.png".into(), "nope.png".into()] {
            let e = ask_child(&f.core, &c, AskChild { files: vec![path.clone()], ..req("pix", "Use this.") }).await.unwrap_err().to_string();
            assert!(e.starts_with("files: "), "{path}: {e}");
        }
        let nine = AskChild { files: vec!["a.png".into(); 9], ..req("pix", "x") };
        assert!(ask_child(&f.core, &c, nine).await.unwrap_err().to_string().contains("at most 8 files"));
        for (bad, says) in [(Some(0u8), "variants must be 1 to 4"), (Some(5), "variants must be 1 to 4")] {
            assert!(ask_child(&f.core, &c, AskChild { variants: bad, ..req("pix", "x") }).await.unwrap_err().to_string().contains(says));
        }
        for bad in ["/etc/x.png", "../x.png", "a/../../x.png", ".git/x.png", "  "] {
            assert!(ask_child(&f.core, &c, AskChild { save_as: Some(bad.into()), ..req("pix", "x") }).await.unwrap_err().to_string().contains("save_as"), "{bad}");
        }
        assert_eq!(f.history(kid.room).len(), before, "no request was posted");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn save_as_names_the_file_never_overwrites_and_takes_the_real_extension() {
        let f = fixture().await;
        let (parent, _kid) = painter_family(&f).await;
        let c = ctx(&parent);
        let save = |text: &str| AskChild { save_as: Some("out/split/eye.png".into()), ..req("@pix", text) };
        let r = ask_child(&f.core, &c, save("An eye with alpha.")).await.unwrap();
        assert_eq!(r.files[0].path, "out/split/eye.png");
        assert_eq!(std::fs::read(parent.workdir.join("out/split/eye.png")).unwrap(), PNG_ALPHA, "the bytes the model sent");
        assert_eq!((r.files[0].width, r.files[0].height, r.files[0].alpha), (32, 16, Some(true)));
        let r = ask_child(&f.core, &c, save("Again.")).await.unwrap();
        assert_eq!(r.files[0].path, "out/split/eye-2.png");
        let r = ask_child(&f.core, &c, save("As a jpeg.")).await.unwrap();
        assert_eq!(r.files[0].path, "out/split/eye.jpg");
        assert_eq!((r.files[0].mime.as_str(), r.files[0].width, r.files[0].height, r.files[0].alpha), ("image/jpeg", 32, 16, Some(false)));
        f.until("the report shown with the file's facts", |f| count(f, parent.room, _kid.id, "- out/split/eye.jpg (image/jpeg, 32×16, no transparency, ") == 1).await;
        // A planted link in the way is not followed.
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), parent.workdir.join("trap")).unwrap();
        let r = ask_child(&f.core, &c, AskChild { save_as: Some("trap/x.png".into()), ..req("pix", "x") }).await.unwrap();
        assert!(!r.complete && r.files.is_empty() && r.failed[0].contains("not saved"), "{r:?}");
        assert_eq!(r.attachments.len(), 1, "still attached");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn variants_are_separate_turns_with_one_report() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let turns = |f: &Fixture| f.history(kid.room).iter().filter(|m| m.author == Author::Agent(kid.id)).count();
        let before = turns(&f);
        let r = ask_child(&f.core, &ctx(&parent), AskChild { variants: Some(3), wait: Some(false), ..req("pix", "Three hats.") }).await.unwrap();
        assert!(!r.complete && r.files.is_empty(), "not waited");
        f.until("one combined report", |f| count(f, parent.room, kid.id, "Prompt: Three hats.") == 1).await;
        assert_eq!(turns(&f), before + 3);
        for k in 1..=3 {
            assert!(parent.workdir.join(format!("generated/pix/002-v{k}.png")).is_file(), "v{k}");
            assert_eq!(count(&f, kid.room, parent.id, &format!("Version {k} of 3: make it differ")), 1);
        }
        let report = f.history(parent.room).into_iter().find(|m| m.author == Author::Agent(kid.id) && m.text().contains("Three hats")).unwrap();
        assert_eq!(report.parts.iter().filter(|p| matches!(p, Part::Attachment { .. })).count(), 3);
        assert!(report.text().contains("v3: saw 1 images: "), "each version is shown the last picture: {}", report.text());
        // Not waited: the report wakes the parent (the mock echoes it).
        f.until("the parent's turn on the report", |f| count(f, parent.room, parent.id, "002-v3.png") == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(&f, parent.room, kid.id, "Prompt: Three hats."), 1, "one report, not three");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wait_that_times_out_gives_a_partial_report_and_the_rest_wakes_the_parent() {
        let f = fixture().await;
        let (parent, _kid) = painter_family(&f).await;
        let r = ask_child(&f.core, &ctx(&parent), AskChild { timeout_s: Some(1), ..req("pix", "Paint slowly.") }).await.unwrap();
        assert!(!r.complete && r.files.is_empty() && r.request == 2 && r.pending == 1 && !r.worker, "{r:?}");
        f.until("the late report wakes the parent", |f| count(f, parent.room, parent.id, "generated/pix/002.png") == 1).await;
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reports_to_requests_wake_the_parent_past_the_forward_limit_up_to_their_own_cap() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let c = ctx(&parent);
        // The spawn's own report (not waited) was the first wake.
        let (total, woken) = (REQUEST_WAKE_MAX + 1, REQUEST_WAKE_MAX - 1);
        for i in 0..total {
            ask_child(&f.core, &c, AskChild { wait: Some(false), ..req("pix", &format!("Quick sketch {i}.")) }).await.unwrap();
        }
        // Past the forward limit (6), up to the cap of reports to requests: each wakes the parent.
        f.until("every report", |f| count(f, parent.room, kid.id, "Prompt: Quick sketch") == total).await;
        f.until("a parent turn on each report under the cap", |f| (0..woken).all(|i| count(f, parent.room, parent.id, &format!("Prompt: Quick sketch {i}.")) >= 1)).await;
        // The rest are shown to the owner but wake nobody: a parent that asks again on every report cannot loop.
        assert_eq!(count(&f, parent.room, kid.id, "Not passed on to @cook"), 2);
        tokio::time::sleep(Duration::from_millis(400)).await;
        for i in woken..total {
            assert_eq!(count(&f, parent.room, parent.id, &format!("Prompt: Quick sketch {i}.")), 0, "{i}");
        }
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn turning_the_child_off_mid_request_stops_the_rest_and_keeps_it_off() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let c = ctx(&parent);
        let first = ask_child(&f.core, &c, AskChild { variants: Some(3), wait: Some(false), ..req("pix", "Paint slowly, three ways.") }).await.unwrap();
        // Queued behind it.
        ask_child(&f.core, &c, AskChild { wait: Some(false), ..req("pix", "Then a pear.") }).await.unwrap();
        assert_eq!(first.pending, 0, "not waited: nothing said about versions");
        f.until("version 1 in hand", |f| f.core.effective_state(&f.core.agent_info(kid.id).unwrap()).lifecycle() == Lifecycle::Busy).await;
        f.core.turn_off(kid.id, None).await.unwrap();
        f.until("the request reported as given up", |f| count(f, parent.room, kid.id, "the other 2 versions were not made") == 1).await;
        f.until("the queued one too", |f| count(f, parent.room, kid.id, "this request was not handed over") == 1).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!f.core.effective_state(&f.core.agent_info(kid.id).unwrap()).lifecycle().is_online(), "the owner's off holds");
        assert!(!parent.workdir.join("generated/pix/002-v2.png").exists() && !parent.workdir.join("generated/pix/003.png").exists());
        assert!(!LEDGER.lock().contains_key(&kid.id), "nothing left in hand");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_child_that_was_turned_off_is_brought_back_for_a_request() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        f.core.turn_off(kid.id, None).await.unwrap();
        assert!(!f.core.effective_state(&f.core.agent_info(kid.id).unwrap()).lifecycle().is_online());
        let r = ask_child(&f.core, &ctx(&parent), req("pix", "Back to work.")).await.unwrap();
        assert!(r.complete && r.files[0].path == "generated/pix/002.png", "{r:?}");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_ones_own_live_children_can_be_asked() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        let stranger = f.agent("stranger").await;
        let e = ask_child(&f.core, &ctx(&stranger), req("pix", "x")).await.unwrap_err().to_string();
        assert!(e.contains("@pix is not your helper"), "{e}");
        let e = ask_child(&f.core, &ctx(&parent), req("@stranger", "x")).await.unwrap_err().to_string();
        assert!(e.contains("not your helper"), "{e}");
        let e = ask_child(&f.core, &ctx(&parent), req("@ghost", "x")).await.unwrap_err().to_string();
        assert!(e.contains("no helper @ghost"), "{e}");
        assert!(ask_child(&f.core, &ctx(&parent), req("pix", "  ")).await.unwrap_err().to_string().contains("text is empty"));
        crate::tuning::update_meta(&f.core, kid.id, |m| m.fired = Some(Fired { reason: "done".into(), by: None, ms: now_ms() }));
        let e = ask_child(&f.core, &ctx(&parent), req("pix", "x")).await.unwrap_err().to_string();
        assert!(e.contains("was let go"), "{e}");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_worker_child_answers_a_request_with_its_finish_summary() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let kid = spawn_child(&f.core, &ctx(&parent), SpawnChild { name: Some("scout".into()), ..ask("Look around.") }).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        f.until("the child's first turn", |f| said_by(f, kid_info.room, kid_info.id)).await;
        let e = ask_child(&f.core, &ctx(&parent), AskChild { save_as: Some("x.png".into()), ..req("scout", "x") }).await.unwrap_err().to_string();
        assert!(e.contains("not an image agent"), "{e}");
        let (core, kctx) = (f.core.clone(), ctx(&kid_info));
        let room = kid_info.room;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let request = request_message(&core, room, "Request 2 from @boss");
            finish(&core, &kctx, Some(request), "Found 3 crates.");
        });
        let r = ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(true), timeout_s: Some(20), ..req("scout", "Count the crates.") }).await.unwrap();
        assert!(r.complete && r.words == "Found 3 crates." && r.request == 2 && r.worker && r.pending == 0, "{r:?}");
        assert_eq!(count(&f, kid_info.room, parent.id, "Request 2 from @boss: Count the crates."), 1);
        f.until("the summary shown", |f| count(f, parent.room, kid_info.id, "Found 3 crates.") == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(&f, parent.room, parent.id, "Found 3 crates."), 0, "a waited summary starts no turn");
        f.daemon.shutdown().await;
    }

    /// The id of the first message in `room` whose text starts with `head`.
    fn request_message(core: &Core, room: Room, head: &str) -> MessageId {
        core.history(room, None, 100).unwrap().into_iter().find(|m| m.text().starts_with(head)).unwrap_or_else(|| panic!("no {head}")).id
    }

    /// A worker's finish summary, posted as its actor does from the turn on `input`.
    fn finish(core: &Core, kctx: &AgentCtx, input: Option<MessageId>, summary: &str) {
        let text = format!("{FINISH_PREFIX}{summary}");
        FINISH_INPUTS.lock().entry(kctx.agent).or_default().push_back((text.clone(), input));
        core.post_agent_message(kctx, kctx.room, &text);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_waited_request_takes_only_the_finish_that_answers_it() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let kid = spawn_child(&f.core, &ctx(&parent), SpawnChild { name: Some("scout".into()), ..ask("Look around.") }).await.unwrap();
        let kid_info = f.core.agent_info(kid.agent).unwrap();
        f.until("the child's first turn", |f| said_by(f, kid_info.room, kid_info.id)).await;
        let task = request_message(&f.core, kid_info.room, "Task from @boss");
        let (core, kctx, room) = (f.core.clone(), ctx(&kid_info), kid_info.room);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The finish of the first task comes first: it is not the answer to request 2.
            finish(&core, &kctx, Some(task), "Looked around.");
            tokio::time::sleep(Duration::from_millis(300)).await;
            finish(&core, &kctx, Some(request_message(&core, room, "Request 2 from @boss")), "Counted 3.");
        });
        let r = ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(true), timeout_s: Some(20), ..req("scout", "Count the crates.") }).await.unwrap();
        assert!(r.complete && r.words == "Counted 3.", "{r:?}");
        // The first finish woke the parent as a message of its own.
        f.until("the first summary relayed", |f| count(f, parent.room, kid_info.id, "Looked around.") == 1).await;

        // A wait that runs out leaves no waiter behind; the late summary wakes the parent like any other.
        let r = ask_child(&f.core, &ctx(&parent), AskChild { wait: Some(true), timeout_s: Some(1), ..req("scout", "Count again.") }).await.unwrap();
        assert!(!r.complete && r.words.is_empty() && r.pending == 1 && r.worker, "{r:?}");
        assert!(!FINISH_WAITERS.lock().contains_key(&kid_info.id), "the timed-out waiter is gone");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_answer_nobody_asked_for_is_relayed_with_the_prompt_before_it() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        // The owner writes in the child's thread: the answer is relayed with the owner's words as the prompt.
        f.core.post_human(kid.room, "Make a lemon now.", Vec::new(), false).unwrap();
        f.until("the relay of the owner's request", |f| count(f, parent.room, kid.id, "Prompt: Make a lemon now.") == 1).await;
        let long = format!("Paint {} and break", "a very long prompt ".repeat(60));
        f.core.post_human(kid.room, &long, Vec::new(), false).unwrap();
        f.until("the relay of a failure", |f| count(f, parent.room, kid.id, "failed:") == 1).await;
        let failed = f.history(parent.room).into_iter().find(|m| m.author == Author::Agent(kid.id) && m.text().contains("failed:")).unwrap().text();
        let prompt = failed.lines().find_map(|l| l.strip_prefix("Prompt: ")).expect("the prompt line");
        assert!(prompt.starts_with("Paint a very long prompt") && prompt.chars().count() == PROMPT_CHARS + 1 && prompt.ends_with('…'), "{prompt}");
        f.daemon.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_model_that_makes_images_gets_larger_input_images() {
        let f = fixture().await;
        let (parent, kid) = painter_family(&f).await;
        assert_eq!(crate::perceive::image_limits(&f.core, &ctx(&kid)).await, (2048, 4_000_000));
        assert_eq!(crate::perceive::image_limits(&f.core, &ctx(&parent)).await, (crate::perceive::MAX_INPUT_IMAGE_EDGE, crate::perceive::MAX_INPUT_IMAGE_PIXELS));
        f.daemon.shutdown().await;
    }

    #[test]
    fn save_as_and_prompts_are_cleaned() {
        assert_eq!(check_save_as(" out//split/./eye.png ").unwrap(), "out/split/eye.png");
        assert_eq!(check_save_as("my eye?.png").unwrap(), "my-eye-.png");
        for bad in ["", "/a.png", "~/a.png", "a/../b.png", "..", ".git/a.png", "a\\b.png", "a/.hidden/b.png"] {
            assert!(check_save_as(bad).is_err(), "{bad:?}");
        }
        let me = "@kit";
        let p = Pending {
            n: 4,
            parent: AgentId::new(),
            parent_name: "kit".into(),
            category: CategoryId::new(),
            room: Room { channel: ChannelId::new(), thread: None },
            first: false,
            opts: RequestOpts { text: "Blue hair.".into(), files: Vec::new(), save_as: None, variants: 2, cut: false, memory: Vec::new() },
            sent: 0,
            asked: None,
            reply: None,
            delivering: false,
            paused: false,
            abandoned: false,
            saved: Vec::new(),
            attachments: Vec::new(),
            failed: Vec::new(),
            words: Vec::new(),
            notes: Vec::new(),
            report: None,
            waiter: None,
        };
        let t = request_text(&p, 2);
        assert!(t.starts_with("Request 4 from @kit: Blue hair.\n\nVersion 2 of 2:") && t.ends_with(&format!("{me} is told where.")), "{t}");
        assert_eq!(prompt_of(&t), "Blue hair.");
        assert_eq!(prompt_of(&format!("Task from @kit: Draw\na fox.\n\n{MEDIA_SUFFIX_START}.")), "Draw a fox.");
        assert_eq!(prompt_of("just words"), "just words");
        let n = Naming { save_as: Some("a/b/eye.webp".into()), n: 7, k: 2, variants: 3 };
        assert_eq!(n.place("pix"), (vec!["a".to_string(), "b".to_string()], "eye-v2".to_string()));
        let n = Naming { save_as: None, n: 7, k: 1, variants: 1 };
        assert_eq!(n.place("pix"), (vec!["generated".to_string(), "pix".to_string()], "007".to_string()));
    }

    /// A child on `hosted:google-adk` is judged by the Google sign-in and the installed runtime (`adk::auth_state`),
    /// in spawn and in the capability lists alike, never by a key (gemini.md §9, DECISIONS 346).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_adk_child_needs_the_sign_in_and_the_runtime_not_a_key() {
        let f = fixture().await;
        let parent = f.agent("boss").await;
        let adk = crate::adk::provider();
        let home = std::env::var("MLC_HOME").unwrap();
        let adc = f._dir.path().join("fake-adc.json");
        std::fs::write(
            &adc,
            json!({"type": "authorized_user", "client_id": "fake.apps.googleusercontent.com", "client_secret": "fake-secret-SPAWN",
                   "refresh_token": "1//fake-refresh-SPAWN", "quota_project_id": "demo-project-1"})
            .to_string(),
        )
        .unwrap();
        let sign_in = |adc: Option<PathBuf>| {
            let home = home.clone();
            f.core.auth.google_adc().set_env(Some(Arc::new(move |k: &str| match k {
                "MLC_HOME" => Some(home.clone()),
                // Nothing listens there: a token refresh fails at once, nothing goes to Google.
                "MLC_GOOGLE_TOKEN_URL" => Some("http://127.0.0.1:9/token".into()),
                "MLC_GOOGLE_ADC" => adc.as_ref().map(|p| p.display().to_string()),
                _ => None,
            })));
        };
        let judged = |f: &Fixture| (has_usable_key(&f.core, &adk), crate::capabilities::usable(&f.core, &adk));
        let mut req = ask("Draw the rig.");
        req.model = Some("hosted:google-adk:gemini-3.5-flash".into());

        // Signed out: refused with the sign-in line.
        sign_in(None);
        assert_eq!(judged(&f), (false, false));
        let why = refusal(spawn_child(&f.core, &ctx(&parent), req.clone()).await);
        assert!(why.contains("cannot run yet") && why.contains("agents-cli login"), "{why}");

        // Signed in, runtime not installed: refused with the install line.
        sign_in(Some(adc.clone()));
        assert!(matches!(crate::adk::auth_state(&f.core.cfg, &f.core.auth), AuthState::External { .. }));
        assert_eq!(judged(&f), (false, false));
        let why = refusal(spawn_child(&f.core, &ctx(&parent), req.clone()).await);
        assert!(why.contains("cannot run yet") && why.contains(mlc_adk::INSTALL_HINT), "{why}");

        // Signed in and installed: allowed, with no key anywhere.
        let python = crate::adk::paths(&f.core.cfg).python();
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(&python, "#!/bin/sh\n").unwrap();
        assert!(matches!(crate::adk::auth_state(&f.core.cfg, &f.core.auth), AuthState::SignedIn { .. }));
        assert!(!f.core.auth.key_slots(&adk).has_key());
        assert_eq!(judged(&f), (true, true));
        sign_in(None);
    }
}
