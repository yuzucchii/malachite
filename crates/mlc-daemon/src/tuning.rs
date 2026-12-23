//! Per-agent tuning: what the daemon resolves for a turn (docs/specs/providers.md §5, §7). **Owner: package N3
//! (`effort-tuning`).**
//!
//! * [`effective`]: the [`EffectiveTuning`] `mlc-agent` follows: the agent's tuning, the settings, the model's
//!   capabilities (fast mode only where it exists), the preset from [`crate::guardrails`]. Computed from scratch once
//!   per turn; only the model list is cached.
//! * [`clamp_spec`] (spawn) and the same normalization in `manage::update_agent`: the stored reasoning effort is
//!   always something the model accepts ([`normalize_effort`]); a changed model re-clamps it. The agent's
//!   [`AgentTuning`] lives in `AgentSpec::tuning`, so it is persisted with the spec; nothing is kept under
//!   `agent.<id>.tuning`.
//! * [`AgentMeta`] (parent, depth, firing, statistics) lives in the settings table under `agent.<id>.meta`.
//!   [`load_meta`], [`save_meta`] and [`update_meta`] are the only way in; [`attach_meta`] copies it onto an
//!   [`AgentInfo`] wherever the daemon builds one for the wire.
//! * [`record_stats`]: one turn's numbers added to `AgentMeta::stats`.

use crate::core::Core;
use mlc_agent::AgentCtx;
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The window assumed when the model does not say.
const DEFAULT_WINDOW: u32 = 128_000;
/// How long a model list is trusted. A list that came back empty (the provider is down, or lists nothing) is
/// retried much sooner.
const MODELS_TTL: Duration = Duration::from_secs(300);
const EMPTY_MODELS_TTL: Duration = Duration::from_secs(20);
/// A provider that does not answer must not hold a spawn or a turn for long.
const MODELS_WAIT: Duration = Duration::from_secs(3);
/// Longest list in a routing pin and longest text in a tuning field.
const MAX_ROUTE_ENTRIES: usize = 32;
const MAX_ENTRY_CHARS: usize = 100;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

// ───────────────────────────────── models ─────────────────────────────────

struct Cached {
    at: Instant,
    models: Arc<Vec<ModelInfo>>,
}

type CacheKey = (PathBuf, ProviderId);

/// One entry per data directory and provider (tests run several daemons in one process).
fn model_cache() -> &'static Mutex<HashMap<CacheKey, Cached>> {
    static C: std::sync::OnceLock<Mutex<HashMap<CacheKey, Cached>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// Drop the cached model lists of this daemon (keys or base URLs changed, the catalog was refreshed).
#[allow(dead_code)] // for the key and catalog code (N1, N2) to call when their data changes
pub(crate) fn forget_models(core: &Core) { lock(model_cache()).retain(|(dir, _), _| *dir != core.cfg.data_dir); }

impl Cached {
    fn fresh(&self) -> bool { self.at.elapsed() < if self.models.is_empty() { EMPTY_MODELS_TTL } else { MODELS_TTL } }
}

async fn provider_models(core: &Core, provider: &ProviderId) -> Arc<Vec<ModelInfo>> {
    let key = (core.cfg.data_dir.clone(), provider.clone());
    if let Some(c) = lock(model_cache()).get(&key)
        && c.fresh()
    {
        return c.models.clone();
    }
    fetch_models(core, provider).await
}

/// Ask the provider (at most [`MODELS_WAIT`]) and cache what it said; a provider that did not answer is cached empty.
async fn fetch_models(core: &Core, provider: &ProviderId) -> Arc<Vec<ModelInfo>> {
    let list = tokio::time::timeout(MODELS_WAIT, crate::backends::list_models(core, Some(provider.clone()))).await.unwrap_or_default();
    let models = Arc::new(list);
    lock(model_cache()).insert((core.cfg.data_dir.clone(), provider.clone()), Cached { at: Instant::now(), models: models.clone() });
    models
}

/// The lists [`models_within`] is fetching in the background (one fetch per data directory and provider).
fn refreshing() -> &'static Mutex<std::collections::HashSet<CacheKey>> {
    static R: std::sync::OnceLock<Mutex<std::collections::HashSet<CacheKey>>> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// The model list of `provider` for a caller that must not wait on a slow provider (docs/specs/capabilities.md §2.2):
/// a fresh cached list at once; a stale one at once while a fetch in the background renews it; with nothing cached, a
/// fetch waited for `wait` at most, which then goes on in the background and fills the cache. `None`: nothing is
/// known yet.
pub(crate) async fn models_within(core: &Arc<Core>, provider: &ProviderId, wait: Duration) -> Option<Arc<Vec<ModelInfo>>> {
    let key: CacheKey = (core.cfg.data_dir.clone(), provider.clone());
    let cached = lock(model_cache()).get(&key).map(|c| (c.models.clone(), c.fresh()));
    if let Some((models, true)) = cached {
        return Some(models);
    }
    if lock(refreshing()).insert(key.clone()) {
        let (core, provider, done) = (core.clone(), provider.clone(), key.clone());
        tokio::spawn(async move {
            // Cleared however the fetch ends, so a later caller can start the next one.
            struct Done(CacheKey);
            impl Drop for Done {
                fn drop(&mut self) { lock(refreshing()).remove(&self.0); }
            }
            let _done = Done(done);
            fetch_models(&core, &provider).await;
        });
    }
    if let Some((models, _)) = cached {
        return Some(models);
    }
    let deadline = Instant::now() + wait;
    loop {
        if let Some(c) = lock(model_cache()).get(&key) {
            return Some(c.models.clone());
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// [`model_info`] for a caller that must not wait on a slow provider ([`models_within`]).
pub(crate) async fn model_info_within(core: &Arc<Core>, provider: &ProviderId, id: &str, wait: Duration) -> Option<ModelInfo> {
    let models = models_within(core, provider, wait).await?;
    find_model(&models, id).cloned()
}

/// The model `id` of `provider` as the provider lists it: exact id, then ignoring case, then without a `:variant`
/// suffix (`vendor/model:free`). `None`: the list does not have it (or could not be fetched).
pub(crate) async fn model_info(core: &Core, provider: &ProviderId, id: &str) -> Option<ModelInfo> {
    let models = provider_models(core, provider).await;
    find_model(&models, id).cloned()
}

fn find_model<'a>(models: &'a [ModelInfo], id: &str) -> Option<&'a ModelInfo> {
    let id = id.trim();
    models
        .iter()
        .find(|m| m.id == id)
        .or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(id)))
        .or_else(|| id.split_once(':').and_then(|(base, _)| models.iter().find(|m| m.id.eq_ignore_ascii_case(base))))
}

// ───────────────────────────────── effort ─────────────────────────────────

/// What the stored `AgentSpec::reasoning_effort` becomes for `model`: a level the model has, `"none"` (thinking off,
/// only where the model can be switched off), `"on"`, or `None` (the model's default). Unsupported levels become the
/// nearest one (ties to the cheaper), never an error.
///
/// A model we know nothing about keeps what was asked: a provider that is down must not erase a choice. A model that
/// does not reason gets `None`. Pragma stays Pragma on every model: it is the agent's level, not the model's
/// (whether the agent may be on it is `crate::pragma::refusal`'s to say).
pub(crate) fn normalize_effort(model: Option<&ModelInfo>, requested: Option<&str>) -> Option<String> {
    let requested = requested.map(|r| r.trim().to_ascii_lowercase()).filter(|r| !r.is_empty());
    if is_pragma(requested.as_deref()) {
        return Some(PRAGMA.into());
    }
    let Some(model) = model else { return requested };
    let caps = &model.caps.reasoning;
    if !caps.supported {
        // Backends that have not filled `caps` yet still set the old flag: then we cannot tell, so keep the choice.
        return if model.supports_reasoning { requested } else { None };
    }
    let requested = requested?;
    match requested.as_str() {
        "none" | "off" => caps.can_disable.then(|| "none".to_string()),
        "on" => Some("on".to_string()),
        level => {
            let r = caps.resolve(Some(level));
            match r.effort {
                Some(e) => Some(e),
                // A switch-only model has no levels: any level means "on". A word that is no level at all means
                // "the model's default".
                None if r.enabled && caps.efforts.is_empty() => Some("on".to_string()),
                None => None,
            }
        }
    }
}

/// Spawn hook: make `spec` something the model accepts and the tuning something sane. Never fails.
pub(crate) async fn clamp_spec(core: &Core, spec: &mut AgentSpec) {
    spec.tuning = sanitize_tuning(std::mem::take(&mut spec.tuning));
    let model = model_info(core, &spec.provider, &spec.model).await;
    spec.reasoning_effort = normalize_effort(model.as_ref(), spec.reasoning_effort.as_deref());
}

/// Bring user-supplied tuning into range (it arrives over the socket): thresholds inside 10..=95, blank strings
/// gone, routing lists short.
pub(crate) fn sanitize_tuning(mut t: AgentTuning) -> AgentTuning {
    if let Some(c) = t.compact.as_mut() {
        c.threshold_pct = c.threshold_pct.map(|p| p.clamp(10, 95));
        c.model = clean(c.model.take());
    }
    t.key = clean(t.key.take());
    t.soul = t.soul.as_deref().and_then(mlc_protocol::tuning::clean_soul);
    if let Some(r) = t.route.as_mut() {
        clean_list(&mut r.only);
        clean_list(&mut r.order);
    }
    if t.route.as_ref().is_some_and(|r| *r == RoutePin::default()) {
        t.route = None;
    }
    t
}

fn clean(s: Option<String>) -> Option<String> { s.map(|s| s.trim().chars().take(MAX_ENTRY_CHARS).collect::<String>()).filter(|s| !s.is_empty()) }

fn clean_list(list: &mut Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    for s in list.drain(..) {
        if let Some(s) = clean(Some(s))
            && !out.contains(&s)
        {
            out.push(s);
        }
    }
    out.truncate(MAX_ROUTE_ENTRIES);
    *list = out;
}

/// One line for the room when an agent's tuning was edited (the model and effort have their own sentence).
pub(crate) fn tuning_notice(before: &AgentTuning, after: &AgentTuning) -> Option<String> {
    let mut out = Vec::new();
    if before.guardrails != after.guardrails {
        out.push(match after.guardrails {
            Some(p) => format!("Guardrails are now {}.", p.label()),
            None => "Guardrails follow the default again.".to_string(),
        });
    }
    if before.speed != after.speed {
        out.push(if after.speed == Some(Speed::Fast) { "Fast mode is on.".to_string() } else { "Fast mode is off.".to_string() });
    }
    if before.compact != after.compact {
        out.push("Its compaction settings changed.".to_string());
    }
    if before.spawn != after.spawn {
        out.push(if after.spawn == Some(false) { "It may no longer spawn agents.".to_string() } else { "It may spawn agents.".to_string() });
    }
    if before.key != after.key || before.route != after.route {
        out.push("Its key or routing choice changed.".to_string());
    }
    (!out.is_empty()).then(|| out.join(" "))
}

// ──────────────────────────────── settings ────────────────────────────────

fn setting(core: &Core, key: &str) -> Option<Value> { core.store.get_setting(key).ok().flatten() }

fn setting_bool(core: &Core, key: &str) -> Option<bool> {
    match setting(core, key)? {
        Value::Bool(b) => Some(b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Some(true),
            "false" | "off" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A whole non-negative number from a JSON number or numeric string.
fn setting_u64(core: &Core, key: &str) -> Option<u64> {
    match setting(core, key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn setting_string(core: &Core, key: &str) -> Option<String> {
    match setting(core, key)? {
        Value::String(s) => Some(s.trim().chars().take(MAX_ENTRY_CHARS).collect::<String>()).filter(|s| !s.is_empty()),
        _ => None,
    }
}

/// The limits on agents that spawn agents (`agents.spawn.*`; the defaults where a setting is missing or malformed).
pub(crate) fn spawn_limits(core: &Core) -> SpawnLimits {
    let mut l = SpawnLimits::default();
    if let Some(v) = setting_bool(core, settings::SPAWN_ENABLED) {
        l.enabled = v;
    }
    if let Some(v) = setting_u64(core, settings::SPAWN_MAX_DEPTH) {
        l.max_depth = u8::try_from(v).unwrap_or(u8::MAX);
    }
    if let Some(v) = setting_u64(core, settings::SPAWN_MAX_CHILDREN) {
        l.max_children = u8::try_from(v).unwrap_or(u8::MAX);
    }
    if let Some(v) = setting_u64(core, settings::SPAWN_MAX_LIVE) {
        l.max_live = u16::try_from(v).unwrap_or(u16::MAX);
    }
    l
}

/// The compaction policy of a preset with the settings (`agents.compaction.*`) and then the agent's own overrides on top.
fn compaction_policy(core: &Core, preset: GuardrailPreset, tuning: &AgentTuning) -> CompactionPolicy {
    let mut p = CompactionPolicy::for_preset(preset);
    if let Some(v) = setting_bool(core, settings::COMPACT_ENABLED) {
        p.enabled = v;
    }
    if let Some(v) = setting_u64(core, settings::COMPACT_THRESHOLD) {
        p.threshold_pct = u8::try_from(v.clamp(10, 95)).unwrap_or(95);
    }
    if let Some(m) = setting_string(core, settings::COMPACT_MODEL) {
        p.model = Some(m);
    }
    p.with_tuning(tuning.compact.as_ref())
}

// ────────────────────────────────── meta ──────────────────────────────────

/// Serializes read-modify-write of `agent.<id>.meta` inside this process (statistics, firing and spawning all write it).
static META_LOCK: Mutex<()> = Mutex::new(());

/// The agent's bookkeeping, or `None` when nothing was ever stored (or the stored value is unreadable).
fn stored_meta(core: &Core, id: AgentId) -> Option<AgentMeta> {
    let v = setting(core, &settings::agent_meta(&id))?;
    match serde_json::from_value(v) {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::warn!("agent {id:?}: unreadable meta setting, starting over: {e}");
            None
        }
    }
}

pub(crate) fn load_meta(core: &Core, id: AgentId) -> AgentMeta { stored_meta(core, id).unwrap_or_default() }

#[allow(dead_code)] // the spawn and fire packages (N4, N7) may prefer it to `update_meta`
pub(crate) fn save_meta(core: &Core, id: AgentId, meta: &AgentMeta) -> Result<(), mlc_store::StoreError> {
    let _g = lock(&META_LOCK);
    write_meta(core, id, meta)
}

fn write_meta(core: &Core, id: AgentId, meta: &AgentMeta) -> Result<(), mlc_store::StoreError> {
    let value = serde_json::to_value(meta).map_err(mlc_store::StoreError::from)?;
    core.store.set_setting(&settings::agent_meta(&id), &value)
}

/// Read, change and write the meta in one step (nobody else's change is lost). Returns what was written; a failed
/// write is logged and the changed value is returned anyway.
pub(crate) fn update_meta(core: &Core, id: AgentId, f: impl FnOnce(&mut AgentMeta)) -> AgentMeta {
    let _g = lock(&META_LOCK);
    let mut meta = load_meta(core, id);
    f(&mut meta);
    if let Err(e) = write_meta(core, id, &meta) {
        tracing::warn!("agent {id:?}: could not store its meta: {e}");
    }
    meta
}

/// Put the stored bookkeeping on an [`AgentInfo`] that goes to a client. With nothing stored, the info keeps its own.
pub(crate) fn attach_meta(core: &Core, info: &mut AgentInfo) {
    if let Some(m) = stored_meta(core, info.id) {
        info.meta = m;
    }
}

// ────────────────────────────────── stats ─────────────────────────────────

/// When each agent's current turn began (`effective` is called once per turn, `record_stats` once at its end).
fn turn_starts() -> &'static Mutex<HashMap<AgentId, Instant>> {
    static S: std::sync::OnceLock<Mutex<HashMap<AgentId, Instant>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

fn note_turn_start(agent: AgentId) {
    let mut m = lock(turn_starts());
    // Turns that never report (a crashed actor) must not accumulate.
    if m.len() >= 4096 {
        m.clear();
    }
    m.insert(agent, Instant::now());
}

fn take_turn_ms(agent: AgentId) -> Option<u32> {
    let t = lock(turn_starts()).remove(&agent)?;
    Some(u32::try_from(t.elapsed().as_millis()).unwrap_or(u32::MAX))
}

/// Add one turn's numbers. `delta.avg_turn_ms` is the average over the turns in `delta` when the caller has it;
/// otherwise the measured time of this turn is used, and with neither the average stays as it was.
fn add_stats(s: &mut AgentStats, d: &AgentStats, measured_ms: Option<u32>) {
    let ms = if d.avg_turn_ms > 0 { Some(d.avg_turn_ms) } else { measured_ms };
    let before = u64::from(s.turns);
    s.turns = s.turns.saturating_add(d.turns);
    s.failed_turns = s.failed_turns.saturating_add(d.failed_turns);
    s.tool_calls = s.tool_calls.saturating_add(d.tool_calls);
    s.tool_errors = s.tool_errors.saturating_add(d.tool_errors);
    s.loops = s.loops.saturating_add(d.loops);
    s.compactions = s.compactions.saturating_add(d.compactions);
    s.saved_tokens = s.saved_tokens.saturating_add(d.saved_tokens);
    if let Some(ms) = ms.filter(|_| d.turns > 0 && s.turns > 0) {
        let sum = u64::from(s.avg_turn_ms).saturating_mul(before).saturating_add(u64::from(ms).saturating_mul(u64::from(d.turns)));
        s.avg_turn_ms = u32::try_from(sum / u64::from(s.turns)).unwrap_or(u32::MAX);
    }
}

pub(crate) async fn record_stats(core: &Arc<Core>, ctx: &AgentCtx, delta: AgentStats) {
    let measured = take_turn_ms(ctx.agent);
    // An agent that was removed during its turn gets no orphan setting.
    if !matches!(core.store.get_agent(ctx.agent), Ok(Some(_))) {
        return;
    }
    let meta = update_meta(core, ctx.agent, |m| add_stats(&mut m.stats, &delta, measured));
    if core.is_shutting_down() {
        return;
    }
    if let Ok(mut info) = core.agent_info(ctx.agent) {
        info.meta = meta;
        core.publish(Event::AgentUpserted(info));
    }
}

// ─────────────────────────────── the turn's view ──────────────────────────

pub(crate) async fn effective(core: &Arc<Core>, ctx: &AgentCtx) -> EffectiveTuning {
    note_turn_start(ctx.agent);
    let Ok(info) = core.agent_info(ctx.agent) else {
        // The agent is gone: nothing about it is worth guessing.
        return EffectiveTuning::default();
    };
    // What Malachite provides (capabilities §2.2) is gathered while the model is looked up: both read model lists.
    let (model, services) = tokio::join!(model_info(core, &info.spec.provider, &info.spec.model), crate::capabilities::services(core));
    let (preset, preset_source) = crate::guardrails::resolve(core, &info, model.as_ref());
    let tuning = &info.spec.tuning;
    // Fast mode only where the model has a faster tier; asking for it elsewhere is not an error.
    let speed = match (tuning.speed, model.as_ref().is_some_and(|m| m.caps.fast.is_some())) {
        (Some(Speed::Fast), true) => Speed::Fast,
        _ => Speed::Standard,
    };
    let spawn = spawn_limits(core);
    let may_spawn = may_spawn_with(&spawn, tuning, load_meta(core, info.id).depth);
    let mut compaction = compaction_policy(core, preset, tuning);
    // `SummarizeAgent` asked for a summary now: for this turn the threshold is zero, so the first model call compacts
    // (once per request: the flag is consumed here).
    if crate::compaction::take_summarize_next(core, info.id) {
        compaction.enabled = true;
        compaction.threshold_pct = 0;
    }
    EffectiveTuning {
        preset,
        preset_source,
        speed,
        compaction,
        spawn,
        may_spawn,
        web: crate::search::avail(core),
        window: model.as_ref().map(|m| m.context_window).filter(|w| *w > 0).unwrap_or(DEFAULT_WINDOW),
        key: tuning.key.clone(),
        route: tuning.route.clone(),
        capabilities: Some(crate::capabilities::for_agent_with(&services, &info, model.as_ref(), may_spawn)),
        pragma: crate::pragma::turn(core, &info, model.as_ref()),
    }
}

fn may_spawn_with(spawn: &SpawnLimits, tuning: &AgentTuning, depth: u8) -> bool { spawn.enabled && tuning.spawn != Some(false) && depth < spawn.max_depth }

/// May the agent spawn agents now: spawning is on, the agent's own switch allows it and it is not at the maximum depth.
pub(crate) fn may_spawn(core: &Core, info: &AgentInfo) -> bool { may_spawn_with(&spawn_limits(core), &info.spec.tuning, load_meta(core, info.id).depth) }

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::BoxStream;
    use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
    use std::sync::atomic::{AtomicBool, Ordering};

    // ── fixtures ──

    fn reasoning(efforts: &[&str], mandatory: bool) -> ReasoningCaps {
        let e: Vec<String> = efforts.iter().map(|s| s.to_string()).collect();
        ReasoningCaps::from_levels(true, mandatory, None, &e, None, false)
    }

    fn model(id: &str, window: u32, intelligence: Option<f32>, reasoning: ReasoningCaps, fast: bool) -> ModelInfo {
        ModelInfo {
            provider: ProviderId::Custom("tuned".into()),
            id: id.into(),
            display_name: id.into(),
            context_window: window,
            supports_reasoning: reasoning.supported,
            caps: ModelCaps { reasoning, intelligence, fast: fast.then_some(FastCaps { kind: FastKind::Throughput, note: None }), ..Default::default() },
        }
    }

    /// Lists `big` (capable, levels low..high, can be switched off, has fast mode), `small` (weak, a mandatory
    /// low/medium/high thinker), `plain` (does not reason) and `old` (the legacy flag only, no caps, no window).
    struct Tuned {
        down: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ChatBackend for Tuned {
        fn provider(&self) -> ProviderId { ProviderId::Custom("tuned".into()) }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
            if self.down.load(Ordering::SeqCst) {
                return Err(LlmError::Other("HTTP 503".into()));
            }
            let mut old = model("old", 0, None, ReasoningCaps::none(), false);
            old.supports_reasoning = true;
            Ok(vec![
                model("big", 200_000, Some(60.0), reasoning(&["none", "low", "medium", "high"], false), true),
                model("small", 32_000, Some(8.0), reasoning(&["low", "medium", "high"], true), false),
                model("plain", 16_000, Some(5.0), ReasoningCaps::none(), false),
                {
                    let mut pic = model("pic", 32_000, None, ReasoningCaps::none(), false);
                    pic.caps.output_modalities = vec!["image".into(), "text".into()];
                    pic
                },
                old,
            ])
        }
        async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
    }

    struct Fx {
        _dir: tempfile::TempDir,
        core: Arc<Core>,
        category: Category,
        channel: Channel,
    }

    fn fx() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = mlc_store::Store::open(dir.path().join("t.db")).unwrap();
        let category = Category { id: CategoryId::new(), name: "p".into(), root: dir.path().into(), position: 0, created_ms: 1 };
        store.insert_category(&category).unwrap();
        let channel = Channel { id: ChannelId::new(), category: category.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
        store.insert_channel(&channel).unwrap();
        let cfg = crate::config::DaemonConfig::with_data_dir(dir.path().join("data"));
        let auth = mlc_auth::AuthManager::new(vec![], Arc::new(mlc_auth::MemoryTokenStore::new()));
        // Keys in the environment of whoever runs the tests are not part of them (web search, helpers).
        auth.set_process_env_keys(false);
        auth.set_shell_home(None);
        let mut backends = HashMap::new();
        backends.insert(ProviderId::Custom("tuned".into()), Backend::Chat(Arc::new(Tuned { down: AtomicBool::new(false) })));
        let core = Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, backends));
        Fx { _dir: dir, core, category, channel }
    }

    impl Fx {
        fn agent(&self, name: &str, model: &str, tuning: AgentTuning) -> AgentInfo {
            let info = AgentInfo {
                id: AgentId::new(),
                category: self.category.id,
                room: Room::channel(self.channel.id),
                spec: AgentSpec {
                    name: name.into(),
                    provider: ProviderId::Custom("tuned".into()),
                    model: model.into(),
                    system_prompt: None,
                    permission_mode: PermissionMode::WorkspaceWrite,
                    reasoning_effort: None,
                    tuning,
                },
                state: AgentState::Idle,
                branch: format!("agent/{name}"),
                workdir: self.category.root.join(name),
                input_tokens: 0,
                output_tokens: 0,
                created_ms: 1,
                meta: Default::default(),
            };
            self.core.store.insert_agent(&info).unwrap();
            info
        }

        async fn eff(&self, info: &AgentInfo) -> EffectiveTuning { effective(&self.core, &AgentCtx::from_info(info)).await }

        fn set(&self, key: &str, v: Value) { self.core.store.set_setting(key, &v).unwrap(); }
    }

    fn stats(turns: u32) -> AgentStats { AgentStats { turns, ..Default::default() } }

    // ── effort normalization ──

    #[test]
    fn effort_is_clamped_to_what_the_model_accepts() {
        let big = model("big", 1, None, reasoning(&["none", "low", "medium", "high"], false), false);
        let must = model("must", 1, None, reasoning(&["low", "high"], true), false);
        let switch = model("switch", 1, None, ReasoningCaps::from_levels(true, false, None, &[], None, false), false);
        let plain = model("plain", 1, None, ReasoningCaps::none(), false);
        let n = |m: &ModelInfo, r: Option<&str>| normalize_effort(Some(m), r);
        // A level the model has stays; one it lacks becomes the nearest (ties to the cheaper).
        assert_eq!(n(&big, Some("high")).as_deref(), Some("high"));
        assert_eq!(n(&big, Some("max")).as_deref(), Some("high"));
        assert_eq!(n(&big, Some("minimal")).as_deref(), Some("low"));
        assert_eq!(n(&must, Some("medium")).as_deref(), Some("low"));
        // Case and blanks are forgiven, a word that is no level means the default.
        assert_eq!(n(&big, Some(" HIGH ")).as_deref(), Some("high"));
        assert_eq!(n(&big, Some("ultra")), None);
        assert_eq!(n(&big, Some("  ")), None);
        // Off only where the model can be switched off; "on" and the default stay as they are.
        assert_eq!(n(&big, Some("none")).as_deref(), Some("none"));
        assert_eq!(n(&big, Some("off")).as_deref(), Some("none"));
        assert_eq!(n(&must, Some("none")), None);
        assert_eq!(n(&big, Some("on")).as_deref(), Some("on"));
        assert_eq!(n(&big, None), None);
        // A switch-only model has no levels: any level means on.
        assert_eq!(n(&switch, Some("high")).as_deref(), Some("on"));
        assert_eq!(n(&switch, Some("none")).as_deref(), Some("none"));
        // A model that cannot reason never keeps an effort.
        assert_eq!(n(&plain, Some("high")), None);
        assert_eq!(n(&plain, Some("none")), None);
        // Unknown model: the choice is kept (a provider that is down must not erase it).
        assert_eq!(normalize_effort(None, Some("high")).as_deref(), Some("high"));
        // Pragma is the agent's level: it stays on a model with levels, one without reasoning and an unknown one.
        for m in [Some(model("m", 1000, None, reasoning(&["low", "high"], true), false)), Some(model("m", 1000, None, ReasoningCaps::none(), false)), None] {
            assert_eq!(normalize_effort(m.as_ref(), Some(" Pragma ")).as_deref(), Some("pragma"));
        }
        // Legacy backends: the old flag without caps is "cannot tell".
        let mut old = model("old", 1, None, ReasoningCaps::none(), false);
        old.supports_reasoning = true;
        assert_eq!(n(&old, Some("high")).as_deref(), Some("high"));
    }

    #[tokio::test]
    async fn spawn_clamps_the_effort_and_sanitizes_the_tuning() {
        let f = fx();
        let mut spec = f.agent("a", "small", AgentTuning::default()).spec;
        spec.reasoning_effort = Some("max".into());
        spec.tuning = AgentTuning {
            key: Some("  ".into()),
            compact: Some(CompactTuning { enabled: None, threshold_pct: Some(3), model: Some(" ".into()) }),
            route: Some(RoutePin { only: vec![" a ".into(), "a".into(), String::new()], ..Default::default() }),
            ..Default::default()
        };
        clamp_spec(&f.core, &mut spec).await;
        assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(spec.tuning.key, None);
        assert_eq!(spec.tuning.compact, Some(CompactTuning { enabled: None, threshold_pct: Some(10), model: None }));
        assert_eq!(spec.tuning.route.take().unwrap().only, vec!["a".to_string()]);
        // A model change re-clamps: the same request on a model that does not reason is dropped.
        spec.model = "plain".into();
        clamp_spec(&f.core, &mut spec).await;
        assert_eq!(spec.reasoning_effort, None);
        // A model the provider does not list keeps the request.
        spec.model = "unlisted".into();
        spec.reasoning_effort = Some("max".into());
        clamp_spec(&f.core, &mut spec).await;
        assert_eq!(spec.reasoning_effort.as_deref(), Some("max"));
    }

    #[tokio::test]
    async fn the_coordinator_is_told_which_agents_are_media_models() {
        let f = fx();
        let p = ProviderId::Custom("tuned".into());
        let note = f.core.capability_note(&p, "pic").await;
        assert!(note.contains("image MODEL") && note.contains("never give it coding"), "{note}");
        assert_eq!(f.core.capability_note(&p, "big").await, "");
        assert_eq!(f.core.capability_note(&p, "unlisted").await, "");
    }

    #[tokio::test]
    async fn every_turn_carries_the_agents_capabilities() {
        use mlc_protocol::capability::{Capability, fixes};
        let f = fx();
        let pic = f.eff(&f.agent("painter", "pic", AgentTuning::default())).await.capabilities.expect("resolved");
        assert!(pic.is_native(Capability::ImageOut));
        assert_eq!(pic.get(Capability::WebSearch).unwrap().resolution.fix(), Some(fixes::SEARCH_KEY), "no search key");
        assert!(pic.get(Capability::Browser).unwrap().resolution.is_malachite());
        // A text model makes images by spawning the image model it can reach, while it may spawn.
        let big = f.agent("coder", "big", AgentTuning::default());
        let caps = f.eff(&big).await.capabilities.unwrap();
        assert_eq!(caps.get(Capability::ImageOut).unwrap().resolution.tool(), Some("spawn_agent"));
        let no_spawn = f.agent("loner", "big", AgentTuning { spawn: Some(false), ..Default::default() });
        let caps = f.eff(&no_spawn).await.capabilities.unwrap();
        assert_eq!(caps.get(Capability::ImageOut).unwrap().resolution.fix(), Some(fixes::ALLOW_SPAWNING));
        assert!(!may_spawn(&f.core, &no_spawn) && may_spawn(&f.core, &big));
    }

    #[tokio::test]
    async fn a_provider_that_is_down_is_not_believed_for_long() {
        let f = fx();
        let backend = Arc::new(Tuned { down: AtomicBool::new(true) });
        f.core.backends.write().insert(ProviderId::Custom("tuned".into()), Backend::Chat(backend.clone()));
        let p = ProviderId::Custom("tuned".into());
        // Down: the list is empty (the registry has no fallback for it) and the model unknown.
        assert!(model_info(&f.core, &p, "big").await.is_none());
        // Up again; the cache is dropped as the key and catalog code do on a change.
        backend.down.store(false, Ordering::SeqCst);
        forget_models(&f.core);
        assert!(model_info(&f.core, &p, "BIG").await.is_some());
        assert!(model_info(&f.core, &p, "big:free").await.is_some());
    }

    // ── effective ──

    #[tokio::test]
    async fn the_preset_decides_compaction_and_the_window_comes_from_the_model() {
        let f = fx();
        let small = f.agent("small", "small", AgentTuning::default());
        let big = f.agent("big", "big", AgentTuning::default());
        let (s, b) = (f.eff(&small).await, f.eff(&big).await);
        // Weak models are guarded, capable ones run free (docs/specs/providers.md §7.3).
        assert_eq!((s.preset, s.preset_source), (GuardrailPreset::Moderate, PresetSource::Model));
        assert_eq!((b.preset, b.preset_source), (GuardrailPreset::Basic, PresetSource::Model));
        assert_eq!(s.compaction, CompactionPolicy::for_preset(GuardrailPreset::Moderate));
        assert_eq!(b.compaction, CompactionPolicy::for_preset(GuardrailPreset::Basic));
        assert_eq!((s.window, b.window), (32_000, 200_000));
        // The agent's own choice wins.
        let pinned = f.agent("pinned", "big", AgentTuning { guardrails: Some(GuardrailPreset::Moderate), ..Default::default() });
        let p = f.eff(&pinned).await;
        assert_eq!((p.preset, p.preset_source), (GuardrailPreset::Moderate, PresetSource::Agent));
        assert_eq!(p.compaction.threshold_pct, 50);
        // An unlisted model has no window: the default one. So does one that lists a window of 0.
        let odd = f.agent("odd", "unlisted", AgentTuning::default());
        assert_eq!(f.eff(&odd).await.window, DEFAULT_WINDOW);
        let old = f.agent("old", "old", AgentTuning::default());
        assert_eq!(f.eff(&old).await.window, DEFAULT_WINDOW);
    }

    #[tokio::test]
    async fn the_system_category_builds_harness_features_with_the_high_preset() {
        let f = fx();
        let sys = Category { id: CategoryId::new(), name: "Malachite".into(), root: f.category.root.clone(), position: 1, created_ms: 1 };
        f.core.store.insert_category(&sys).unwrap();
        f.set(crate::system::CATEGORY_SETTING, serde_json::json!(sys.id.to_string()));
        let mut a = f.agent("builder", "big", AgentTuning::default());
        a.category = sys.id;
        f.core.store.replace_agent(&a).unwrap();
        let e = f.eff(&a).await;
        assert_eq!((e.preset, e.preset_source), (GuardrailPreset::High, PresetSource::SystemCategory));
        assert_eq!(e.compaction, CompactionPolicy::for_preset(GuardrailPreset::High));
    }

    #[tokio::test]
    async fn fast_mode_only_where_the_model_has_it() {
        let f = fx();
        let fast = AgentTuning { speed: Some(Speed::Fast), ..Default::default() };
        assert_eq!(f.eff(&f.agent("a", "big", fast.clone())).await.speed, Speed::Fast);
        assert_eq!(f.eff(&f.agent("b", "small", fast.clone())).await.speed, Speed::Standard);
        assert_eq!(f.eff(&f.agent("c", "unlisted", fast)).await.speed, Speed::Standard);
        assert_eq!(f.eff(&f.agent("d", "big", AgentTuning::default())).await.speed, Speed::Standard);
    }

    #[tokio::test]
    async fn settings_override_the_preset_and_the_agent_overrides_the_settings() {
        let f = fx();
        let a = f.agent("a", "small", AgentTuning::default());
        f.set(settings::COMPACT_THRESHOLD, serde_json::json!(85));
        f.set(settings::COMPACT_MODEL, serde_json::json!("tuned:small"));
        let e = f.eff(&a).await;
        assert_eq!((e.compaction.threshold_pct, e.compaction.model.as_deref(), e.compaction.enabled), (85, Some("tuned:small"), true));
        // Out-of-range and malformed values are held to sane ones or ignored.
        f.set(settings::COMPACT_THRESHOLD, serde_json::json!(3));
        assert_eq!(f.eff(&a).await.compaction.threshold_pct, 10);
        f.set(settings::COMPACT_THRESHOLD, serde_json::json!("soon"));
        assert_eq!(f.eff(&a).await.compaction.threshold_pct, 50);
        f.set(settings::COMPACT_ENABLED, serde_json::json!(false));
        assert!(!f.eff(&a).await.compaction.enabled);
        // The agent's own tuning is applied last.
        let own = AgentTuning { compact: Some(CompactTuning { enabled: Some(true), threshold_pct: Some(40), model: Some("tuned:big".into()) }), ..Default::default() };
        let b = f.agent("b", "small", own);
        let e = f.eff(&b).await;
        assert_eq!((e.compaction.enabled, e.compaction.threshold_pct, e.compaction.model.as_deref()), (true, 40, Some("tuned:big")));
        // Keys and routing are passed through.
        let routed = AgentTuning { key: Some("work".into()), route: Some(RoutePin { only: vec!["groq".into()], ..Default::default() }), ..Default::default() };
        let e = f.eff(&f.agent("c", "small", routed)).await;
        assert_eq!((e.key.as_deref(), e.route.map(|r| r.only)), (Some("work"), Some(vec!["groq".to_string()])));
    }

    #[tokio::test]
    async fn spawning_follows_the_limits_the_depth_and_the_agents_own_switch() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        let e = f.eff(&a).await;
        assert!(e.may_spawn);
        assert_eq!(e.spawn, SpawnLimits::default());
        // A child at the maximum depth may not spawn.
        update_meta(&f.core, a.id, |m| m.depth = 2);
        assert!(!f.eff(&a).await.may_spawn);
        f.set(settings::SPAWN_MAX_DEPTH, serde_json::json!(3));
        let e = f.eff(&a).await;
        assert!(e.may_spawn && e.spawn.max_depth == 3);
        // Forbidden for this agent only.
        let quiet = f.agent("quiet", "big", AgentTuning { spawn: Some(false), ..Default::default() });
        assert!(!f.eff(&quiet).await.may_spawn);
        // Switched off for everyone; limits beyond the type are held at its maximum, junk is ignored.
        f.set(settings::SPAWN_ENABLED, serde_json::json!(false));
        f.set(settings::SPAWN_MAX_LIVE, serde_json::json!(10_000_000_u64));
        f.set(settings::SPAWN_MAX_CHILDREN, serde_json::json!({"n": 1}));
        let e = f.eff(&a).await;
        assert!(!e.spawn.enabled && !e.may_spawn);
        assert_eq!((e.spawn.max_live, e.spawn.max_children), (u16::MAX, 6));
    }

    #[tokio::test]
    async fn an_agent_that_is_gone_gets_the_plain_default() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        f.core.store.delete_agent(a.id).unwrap();
        assert_eq!(f.eff(&a).await, EffectiveTuning::default());
    }

    // ── meta and stats ──

    #[tokio::test]
    async fn stats_accumulate_across_turns_and_reach_clients() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        let mut rx = f.core.bus.subscribe();
        let ctx = AgentCtx::from_info(&a);
        record_stats(&f.core, &ctx, AgentStats { turns: 1, tool_calls: 4, tool_errors: 1, loops: 1, avg_turn_ms: 1000, ..Default::default() }).await;
        record_stats(&f.core, &ctx, AgentStats { turns: 1, failed_turns: 1, tool_calls: 2, compactions: 1, saved_tokens: 900, avg_turn_ms: 3000, ..Default::default() }).await;
        let s = load_meta(&f.core, a.id).stats;
        assert_eq!((s.turns, s.failed_turns, s.tool_calls, s.tool_errors, s.loops, s.compactions, s.saved_tokens), (2, 1, 6, 1, 1, 1, 900));
        // A running average of the turn times.
        assert_eq!(s.avg_turn_ms, 2000);
        // Each report was announced with the totals so far.
        let mut seen = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::AgentUpserted(i) = ev {
                seen.push(i.meta.stats.turns);
            }
        }
        assert_eq!(seen, vec![1, 2]);
        // The list the clients ask for carries it, and so does a single lookup.
        let listed = f.core.list_agents(Some(f.category.id)).unwrap();
        assert_eq!(listed.iter().find(|i| i.id == a.id).unwrap().meta.stats.turns, 2);
        assert_eq!(f.core.agent_info(a.id).unwrap().meta.stats.tool_calls, 6);
        // Another writer's fields survive a stats update.
        update_meta(&f.core, a.id, |m| m.depth = 1);
        record_stats(&f.core, &ctx, stats(1)).await;
        let m = load_meta(&f.core, a.id);
        assert_eq!((m.depth, m.stats.turns), (1, 3));
    }

    #[tokio::test]
    async fn a_turn_without_a_reported_time_is_timed_by_the_daemon() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        let ctx = AgentCtx::from_info(&a);
        f.eff(&a).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        record_stats(&f.core, &ctx, stats(1)).await;
        let ms = load_meta(&f.core, a.id).stats.avg_turn_ms;
        assert!((30..5_000).contains(&ms), "{ms}");
        // No effective() before this report: the average is left alone.
        record_stats(&f.core, &ctx, stats(1)).await;
        assert_eq!(load_meta(&f.core, a.id).stats.avg_turn_ms, ms);
    }

    #[tokio::test]
    async fn an_agent_removed_mid_turn_leaves_no_setting_behind() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        f.core.store.delete_agent(a.id).unwrap();
        record_stats(&f.core, &AgentCtx::from_info(&a), stats(1)).await;
        assert!(f.core.store.get_setting(&settings::agent_meta(&a.id)).unwrap().is_none());
    }

    #[test]
    fn unreadable_or_missing_meta_is_the_default_and_never_panics() {
        let f = fx();
        let a = f.agent("a", "big", AgentTuning::default());
        assert_eq!(load_meta(&f.core, a.id), AgentMeta::default());
        f.set(&settings::agent_meta(&a.id), serde_json::json!({"depth": "deep", "stats": 7}));
        assert_eq!(load_meta(&f.core, a.id), AgentMeta::default());
        let mut info = a.clone();
        info.meta.depth = 1;
        attach_meta(&f.core, &mut info);
        assert_eq!(info.meta.depth, 1, "nothing readable stored: the info keeps its own");
        // Counters saturate instead of wrapping.
        let mut s = AgentStats { turns: u32::MAX, saved_tokens: u64::MAX, avg_turn_ms: u32::MAX, ..Default::default() };
        add_stats(&mut s, &AgentStats { turns: 1, saved_tokens: 5, avg_turn_ms: u32::MAX, ..Default::default() }, None);
        assert_eq!((s.turns, s.saved_tokens, s.avg_turn_ms), (u32::MAX, u64::MAX, u32::MAX));
    }

    #[test]
    fn the_notice_names_what_changed() {
        let a = AgentTuning::default();
        let b = AgentTuning { guardrails: Some(GuardrailPreset::High), speed: Some(Speed::Fast), spawn: Some(false), ..Default::default() };
        assert_eq!(tuning_notice(&a, &a), None);
        assert_eq!(tuning_notice(&a, &b).as_deref(), Some("Guardrails are now High. Fast mode is on. It may no longer spawn agents."));
        assert_eq!(tuning_notice(&b, &a).as_deref(), Some("Guardrails follow the default again. Fast mode is off. It may spawn agents."));
    }
}
