//! Usage that matches how the owner pays (docs/specs/usage.md §3-§5): the daemon's side.
//!
//! * **The book** (`book`): the latest [`UsageReport`] of each provider account (a subscription's windows, a key's
//!   tokens and dollars), and a ring of turn times per account for "N turns in the last 5 h (estimate)".
//! * **Spend** per agent, on `AgentMeta.spend`: the provider's cost when it reports one, else the catalog price ×
//!   tokens (marked estimated). Subscriptions record no dollars, except a session that ran on an API key (the `claude`
//!   CLI reports dollars only then): its dollars go on [`API_KEY_ACCOUNT`] and the agent pays per token from then on.
//! * **Holds** (`holds`): a provider's limit holds the whole account (every agent on that login), kept in the setting
//!   `usage.hold.<provider>.<account>` and mirrored on each agent's `AgentMeta.hold`; a dollar cap holds one agent.
//!   A held agent's deliveries are parked ([`park`], asked by `send_delivery`) and handed over in order at the resume.
//! * **The timer**: one task looks at the wall clock at least every 30 s (the monotonic clock stops while the Mac
//!   sleeps, so never one long sleep until the reset) and resumes holds at `until + 60 s`, 2 s apart per agent.
//!   Quiesce wins: nothing resumes while mlcd waits to restart.
//! * **Early resets** (`early`): a reading that shows room in the window an account waits for ends the wait at once, and
//!   an account that waits is asked now and then, so that somebody sees it.
//! * **Asking** (`ask`): a subscription that can say what is used without spending any of it is asked at the start,
//!   after a sign-in, every few minutes and when the owner refreshes.
//! * **Caps** (`caps`): per agent, per swarm (a spawn tree), and a default.
//!
//! The clock is the wall clock plus an offset that only the tests move ([`testing`]).
//!
//! Locks: `State::inner` is never held across an await, a publish, a store write of the agent meta or a delivery.
//! The order is `State::io` → the meta lock (`crate::tuning`) → `State::inner`.

use crate::core::{Core, RpcResult, blocking};
use mlc_agent::HoldRequest;
use mlc_protocol::keys::DEFAULT_KEY;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::reasoning::ModelPrice;
use mlc_protocol::usage::{AgentUsage, CostSource, HoldReason, MeterSource, SUBSCRIPTION, SpendCaps, UsageHold, UsageMeter, UsageReport, UsageStatus, UsageWindow};
use mlc_protocol::*;
use parking_lot::{Mutex, MutexGuard};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

mod ask;
mod book;
mod caps;
mod early;
mod holds;

pub(crate) use holds::{came_online, conversation_cleared, goes_on, keep, park, resume_quiesced, withdraw};

/// A provider account: the provider and [`SUBSCRIPTION`] or the key slot.
type Key = (ProviderId, String);

/// How long a model's price may take to look up for an estimate (the list is cached; a slow provider is skipped).
const PRICE_WAIT: Duration = Duration::from_secs(3);
/// Observations waiting for the timer task, at most (the oldest go first).
const MAX_PENDING: usize = 4096;

/// Usage state of one daemon (a field of `Core`).
#[derive(Default)]
pub(crate) struct State {
    /// Added to the wall clock (tests only; see [`testing`]).
    offset_ms: AtomicI64,
    /// Wakes the timer task: a new hold, work to do, a moved clock.
    wake: tokio::sync::Notify,
    started: AtomicBool,
    /// Serializes writing an agent's hold, parked messages and "owed a continue" to the store.
    io: Mutex<()>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// The holds and parked messages were read from the store.
    loaded: bool,
    book: HashMap<Key, UsageReport>,
    /// When each account's recent turns started (the last 5 hours).
    turns: HashMap<Key, VecDeque<u64>>,
    /// Holds of a whole provider account.
    accounts: HashMap<Key, UsageHold>,
    /// Each held agent's hold: the mirror of `AgentMeta.hold`.
    agents: HashMap<AgentId, UsageHold>,
    /// How each parked message is handed over again, per agent, in order.
    parked: HashMap<AgentId, Vec<holds::Parked>>,
    /// Agents whose work a hold stopped: they are told to continue at the resume (or, offline then, when they come
    /// online).
    owed: HashSet<AgentId>,
    /// The parked messages of agents whose hold ended while they were offline, in order: handed over when they come
    /// online ([`came_online`]).
    later: HashMap<AgentId, Vec<MessageId>>,
    /// Agents whose resume is under way (the 2 s stagger).
    resuming: HashSet<AgentId>,
    /// When an account last resumed by itself, and that hold's re-hold count.
    resumed: HashMap<Key, (u64, u8)>,
    /// A pause-on-warning the owner ended: not placed again for that account before this time (the window's reset).
    dismissed: HashMap<Key, u64>,
    /// When each subscription was last asked what is used ([`ask`]).
    asked: HashMap<ProviderId, u64>,
    /// Held while a subscription is asked: two programs that renew the same sign-in at once can lose it.
    asking: HashMap<ProviderId, Arc<tokio::sync::Mutex<()>>>,
    /// When each waiting account was last asked whether it still has to wait ([`early`]).
    looked: HashMap<Key, u64>,
    /// Accounts that are being asked now.
    looking: HashSet<Key>,
    /// The active key slot of each API-key provider (forgotten when its keys change).
    slots: HashMap<ProviderId, String>,
    /// What the last `AgentUpserted` of each agent said.
    seen: HashMap<AgentId, Seen>,
    /// Agents that used tokens on an API key whose price nobody told: their dollars are missing in every sum.
    unpriced: HashSet<AgentId>,
    /// Turns and tokens for the timer task to book.
    pending: VecDeque<Pending>,
    caps: Option<SpendCaps>,
    /// Pause on warning: on, and the threshold.
    pause: Option<(bool, Option<u8>)>,
}

/// An agent as its last `AgentUpserted` showed it.
struct Seen {
    busy: bool,
    input: u64,
    output: u64,
    /// A meter with tokens or dollars came since the last token count: that count is already booked.
    metered: bool,
}

/// Booked by the timer task (pricing needs the model list, which may wait on the network).
enum Pending {
    Turn { agent: AgentId, provider: ProviderId, key: Option<String>, at: u64 },
    Tokens { agent: AgentId, provider: ProviderId, key: Option<String>, model: String, input: u64, output: u64 },
}

// ───────────────────────────────── clock and state ─────────────────────────────────

/// The usage clock: the wall clock (it keeps counting while the Mac sleeps), plus the tests' offset.
pub(crate) fn now(core: &Core) -> u64 {
    let off = core.usage.offset_ms.load(Ordering::SeqCst);
    u64::try_from(i128::from(now_ms()) + i128::from(off)).unwrap_or(0)
}

fn inner(core: &Core) -> MutexGuard<'_, Inner> {
    let mut g = core.usage.inner.lock();
    if !g.loaded {
        g.loaded = true;
        holds::load(core, &mut g);
    }
    g
}

fn wake(core: &Core) { core.usage.wake.notify_one(); }

/// Subscriptions (the ChatGPT sign-in, the claude CLI) are paid per window, not per token: no dollars, no caps.
pub(crate) fn is_subscription(p: &ProviderId) -> bool { !p.uses_api_keys() }

/// The account of a subscription provider's sessions that ran on an API key (the `claude` CLI with an Anthropic key):
/// their dollars are booked there, not on the subscription.
pub(crate) const API_KEY_ACCOUNT: &str = "api-key";

/// It pays per token, so its dollars and caps mean something: an API-key provider, or a subscription provider whose
/// sessions ran on an API key and booked dollars (decided by what its meters said, per agent).
fn pays_per_token(info: &AgentInfo) -> bool { !is_subscription(&info.spec.provider) || info.meta.spend.micro_usd > 0 }

/// The account an agent's requests count against: the subscription, else its pinned key slot, else the provider's
/// active one. Reads the key store once per provider (blocking); callers on the runtime use [`account_of`].
fn account_now(core: &Core, provider: &ProviderId, pinned: Option<&str>) -> String {
    if is_subscription(provider) {
        return SUBSCRIPTION.into();
    }
    if let Some(k) = pinned.filter(|k| !k.is_empty()) {
        return k.to_string();
    }
    if let Some(a) = core.usage.inner.lock().slots.get(provider) {
        return a.clone();
    }
    let active = if *provider == crate::backends::mock_provider() {
        DEFAULT_KEY.to_string()
    } else {
        core.auth.key_slots(provider).active_slot().map(|s| s.id.clone()).unwrap_or_else(|| DEFAULT_KEY.to_string())
    };
    core.usage.inner.lock().slots.insert(provider.clone(), active.clone());
    active
}

/// [`account_now`] without blocking the runtime.
async fn account_of(core: &Arc<Core>, provider: &ProviderId, pinned: Option<&str>) -> String {
    if is_subscription(provider) || pinned.is_some_and(|k| !k.is_empty()) || core.usage.inner.lock().slots.contains_key(provider) {
        return account_now(core, provider, pinned);
    }
    let (c, p) = (core.clone(), provider.clone());
    blocking(move || Ok(account_now(&c, &p, None))).await.unwrap_or_else(|_| DEFAULT_KEY.to_string())
}

/// The keys of `provider` changed: its active slot is looked up again.
pub(crate) fn forget_accounts(core: &Core, provider: &ProviderId) { core.usage.inner.lock().slots.remove(provider); }

fn pinned_key(info: &AgentInfo, provider: &ProviderId) -> Option<String> {
    (*provider == info.spec.provider).then(|| info.spec.tuning.key.clone()).flatten()
}

/// Tell clients about an agent's new meta (hold, spend).
fn publish_agent(core: &Core, agent: AgentId) { core.publish_meta(agent) }

/// It used tokens on an API key, and what they cost is not known (since mlcd started).
pub(crate) fn unpriced(core: &Core, agent: AgentId) -> bool { inner(core).unpriced.contains(&agent) }

fn agent_exists(core: &Core, agent: AgentId) -> bool { matches!(core.store.get_agent(agent), Ok(Some(_))) }

// ───────────────────────────────── observing agents ─────────────────────────────────

/// Called by `Core::publish` for every event, before it is broadcast: turns and token counts of agents (booked later
/// by the timer task), and agents that are gone. Never blocks on more than this module's lock.
pub(crate) fn observe(core: &Core, ev: &Event) {
    match ev {
        Event::AgentUpserted(info) => observe_agent(core, info),
        Event::AgentRemoved { id, .. } => holds::forget(core, *id),
        Event::AuthChanged(AuthStatus { provider, state: AuthState::SignedIn { .. } }) => ask::signed_in(core, provider),
        _ => {}
    }
}

fn observe_agent(core: &Core, info: &AgentInfo) {
    let busy = info.state.lifecycle() == Lifecycle::Busy;
    let at = now(core);
    let mut work = Vec::new();
    let mut g = inner(core);
    // First sight (a new agent, or mlcd started): the totals so far are already booked.
    let s = g.seen.entry(info.id).or_insert(Seen { busy: false, input: info.input_tokens, output: info.output_tokens, metered: false });
    let key = info.spec.tuning.key.clone();
    if busy && !s.busy {
        work.push(Pending::Turn { agent: info.id, provider: info.spec.provider.clone(), key: key.clone(), at });
    }
    s.busy = busy;
    if info.input_tokens < s.input || info.output_tokens < s.output {
        // The counts were reset (the conversation was cleared).
        (s.input, s.output) = (info.input_tokens, info.output_tokens);
    } else if info.input_tokens > s.input || info.output_tokens > s.output {
        let (input, output) = (info.input_tokens - s.input, info.output_tokens - s.output);
        (s.input, s.output) = (info.input_tokens, info.output_tokens);
        // A provider that reported the turn's tokens itself (`record_meter`) has booked them already.
        if !std::mem::take(&mut s.metered) && !is_subscription(&info.spec.provider) {
            work.push(Pending::Tokens { agent: info.id, provider: info.spec.provider.clone(), key, model: info.spec.model.clone(), input, output });
        }
    }
    if work.is_empty() {
        return;
    }
    g.pending.extend(work);
    while g.pending.len() > MAX_PENDING {
        g.pending.pop_front();
    }
    drop(g);
    wake(core);
}

/// Book what [`observe`] saw: turns in the ring, tokens priced from the catalog.
async fn book_pending(core: &Arc<Core>) {
    let work: Vec<Pending> = inner(core).pending.drain(..).collect();
    for p in work {
        match p {
            Pending::Turn { agent, provider, key, at } => {
                // A subscription provider's agent that booked dollars runs on an API key: its turns count there.
                let on_key = is_subscription(&provider) && crate::tuning::load_meta(core, agent).spend.micro_usd > 0;
                let account = if on_key { API_KEY_ACCOUNT.to_string() } else { account_of(core, &provider, key.as_deref()).await };
                let report = book::count_turn(&mut inner(core), (provider.clone(), account), at, now(core));
                if let Some(r) = report {
                    core.publish(Event::UsageChanged(r));
                }
                if (on_key || !is_subscription(&provider)) && agent_exists(core, agent) {
                    crate::tuning::update_meta(core, agent, |m| m.spend.turns = m.spend.turns.saturating_add(1));
                    publish_agent(core, agent);
                }
            }
            Pending::Tokens { agent, provider, key, model, input, output } => {
                let price = crate::tuning::model_info_within(core, &provider, &model, PRICE_WAIT).await.and_then(|m| m.caps.price);
                let micro = price.as_ref().and_then(|p| price_micro(p, input, 0, output));
                let account = account_of(core, &provider, key.as_deref()).await;
                let cost = if micro.is_some() { CostSource::Estimate } else { CostSource::None };
                let tokens = book::Tokens { input, output, cached: 0 };
                let report = book::add_metered(&mut inner(core), (provider, account), tokens, micro, cost, MeterSource::Estimate, now(core));
                if let Some(r) = report {
                    core.publish(Event::UsageChanged(r));
                }
                match micro {
                    Some(0) => {}
                    Some(m) => add_spend(core, agent, m, true).await,
                    None => drop(inner(core).unpriced.insert(agent)),
                }
            }
        }
    }
}

/// Catalog price × tokens in micro-dollars (prices are dollars per million tokens). `None`: the model has no price.
fn price_micro(p: &ModelPrice, input: u64, cached: u64, output: u64) -> Option<u64> {
    if p.input.is_none() && p.output.is_none() {
        return None;
    }
    let (pi, po) = (p.input.unwrap_or(0.0), p.output.unwrap_or(0.0));
    let pc = p.cache_read.unwrap_or(pi);
    let cached = cached.min(input);
    let micro = (input - cached) as f64 * pi + cached as f64 * pc + output as f64 * po;
    micro.is_finite().then(|| micro.max(0.0).round() as u64)
}

/// Add to an agent's spend, tell clients, and stop it at its cap.
async fn add_spend(core: &Arc<Core>, agent: AgentId, micro: u64, estimated: bool) {
    // An agent that was removed meanwhile gets no orphan setting.
    if !agent_exists(core, agent) {
        return;
    }
    crate::tuning::update_meta(core, agent, |m| {
        m.spend.micro_usd = m.spend.micro_usd.saturating_add(micro);
        m.spend.estimated |= estimated;
    });
    publish_agent(core, agent);
    caps::enforce(core, agent).await;
}

// ───────────────────────────────── the agent loop's calls (AgentEnv) ─────────────────────────────────

/// `AgentEnv::record_meter`: a meter the agent's backend reported during a turn.
pub(crate) async fn record_meter(core: &Arc<Core>, agent: AgentId, meter: UsageMeter) {
    let Ok(info) = core.agent_info(agent) else { return };
    let provider = info.spec.provider.clone();
    if let UsageMeter::Metered { input_tokens, output_tokens, spent_micro_usd, .. } = &meter
        && (input_tokens.saturating_add(*output_tokens) > 0 || spent_micro_usd.is_some())
        && let Some(s) = inner(core).seen.get_mut(&agent)
    {
        // Before any await: the turn's token count (`AgentUpserted`) must find it.
        s.metered = true;
    }
    let account = account_of(core, &provider, info.spec.tuning.key.as_deref()).await;
    let key: Key = (provider.clone(), account);
    match meter {
        UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd } => {
            let tokens = book::Tokens { input: input_tokens, output: output_tokens, cached: cached_tokens };
            // A subscription's session that ran on an API key: the `claude` CLI reports its own dollars only then.
            let on_key = is_subscription(&provider) && cost_source == CostSource::Provider && spent_micro_usd.is_some();
            let key: Key = if on_key { (provider.clone(), API_KEY_ACCOUNT.to_string()) } else { key };
            let cost = if on_key {
                spent_micro_usd.map(|s| (s, CostSource::Provider))
            } else if is_subscription(&provider) {
                // Without a key, the CLI's `total_cost_usd` is a list price, not what the owner pays.
                None
            } else {
                match spent_micro_usd {
                    Some(s) if cost_source != CostSource::None => Some((s, cost_source)),
                    _ => {
                        let price = crate::tuning::model_info_within(core, &provider, &info.spec.model, PRICE_WAIT).await.and_then(|m| m.caps.price);
                        price.and_then(|p| price_micro(&p, input_tokens, cached_tokens, output_tokens)).map(|m| (m, CostSource::Estimate))
                    }
                }
            };
            let report = {
                let mut g = inner(core);
                let mut r = book::add_metered(&mut g, key.clone(), tokens, cost.map(|c| c.0), cost.map_or(CostSource::None, |c| c.1), MeterSource::Stream, now(core));
                if credits_left_micro_usd.is_some() || credit_limit_micro_usd.is_some() {
                    r = book::set_credits(&mut g, key, credits_left_micro_usd, credit_limit_micro_usd, MeterSource::Stream, now(core)).or(r);
                }
                r
            };
            if let Some(r) = report {
                core.publish(Event::UsageChanged(r));
            }
            match cost {
                Some((0, _)) => {}
                Some((m, src)) => add_spend(core, agent, m, src == CostSource::Estimate).await,
                None if !is_subscription(&provider) && input_tokens.saturating_add(output_tokens) > 0 => drop(inner(core).unpriced.insert(agent)),
                None => {}
            }
        }
        UsageMeter::Windows { windows } => {
            book_windows(core, &key, windows.clone(), MeterSource::Stream);
            early::read(core, &key, &windows, None);
            check_pause(core, &key).await;
        }
        UsageMeter::Unknown { note, .. } => {
            let report = book::note_unknown(&mut inner(core), key, note, now(core));
            if let Some(r) = report {
                core.publish(Event::UsageChanged(r));
            }
        }
    }
}

/// The windows of a subscription as the provider just gave them: booked, and told to clients when they are news.
fn book_windows(core: &Core, key: &Key, windows: Vec<UsageWindow>, source: MeterSource) {
    let report = book::merge_windows(&mut inner(core), key.clone(), windows, source, now(core));
    if let Some(r) = report {
        core.publish(Event::UsageChanged(r));
    }
}

/// `AgentEnv::limit_reached`: the agent's turn ended at a provider's limit. Its account waits for the reset (a cap
/// holds the agent alone) and the agent is told to continue at the resume.
pub(crate) async fn limit_reached(core: &Arc<Core>, agent: AgentId, req: HoldRequest) {
    let Ok(info) = core.agent_info(agent) else { return };
    let account = account_of(core, &req.provider, pinned_key(&info, &req.provider).as_deref()).await;
    // Before the hold: a reset that already passed may resume it at once.
    holds::set_owed(core, agent);
    match req.reason {
        HoldReason::LimitReached | HoldReason::PauseOnWarning => {
            holds::hold_account(core, (req.provider, account), req.reason, req.until_ms, req.window, Some(agent)).await;
        }
        HoldReason::SpendCap => {
            caps::enforce(core, agent).await;
        }
        HoldReason::Other => {
            let mut hold = UsageHold::new(req.provider, account, HoldReason::Other, now(core));
            hold.until_ms = req.until_ms;
            hold.window = req.window;
            hold.note = req.note;
            holds::hold_agent(core, agent, hold);
        }
    }
    // A cap it turned out not to have reached: nothing to continue.
    let held = {
        let g = inner(core);
        g.agents.contains_key(&agent) || g.resuming.contains(&agent)
    };
    if !held {
        holds::clear_owed(core, agent);
    }
    wake(core);
}

/// `AgentEnv::spend_check`, before each model step: `Some(notice)` when the agent is held (or just reached a cap);
/// the step does not run, and the agent continues at the resume (`holds::refused`).
pub(crate) async fn spend_check(core: &Arc<Core>, agent: AgentId) -> Option<String> {
    let held = inner(core).agents.get(&agent).cloned();
    if let Some(h) = held {
        holds::refused(core, agent);
        return Some(holds::refusal(&h, now(core)));
    }
    // The account is held but the hold has not reached this agent yet.
    let accounts_held = !inner(core).accounts.is_empty();
    if accounts_held && let Ok(info) = core.agent_info(agent) {
        let provider = info.spec.provider.clone();
        let account = account_of(core, &provider, info.spec.tuning.key.as_deref()).await;
        let h = inner(core).accounts.get(&(provider, account)).cloned();
        if let Some(h) = h {
            holds::mirror(core, agent, &h);
            holds::refused(core, agent);
            return Some(holds::refusal(&h, now(core)));
        }
    }
    let note = caps::enforce(core, agent).await?;
    holds::refused(core, agent);
    Some(note)
}

// ───────────────────────────────── pause on warning ─────────────────────────────────

fn pause_settings(core: &Core) -> (bool, Option<u8>) {
    if let Some(p) = inner(core).pause {
        return p;
    }
    let on = core.store.get_setting(usage::settings::PAUSE_ON_WARNING).ok().flatten().and_then(|v| v.as_bool()).unwrap_or(false);
    let at = core
        .store
        .get_setting(usage::settings::PAUSE_AT_PCT)
        .ok()
        .flatten()
        .and_then(|v| v.as_u64())
        .and_then(|v| u8::try_from(v).ok())
        .filter(|v| (1..=100).contains(v));
    inner(core).pause = Some((on, at));
    (on, at)
}

/// With pause on warning on: a window of the account at its warning (or the set percentage) holds the account until
/// that window resets. A pause the owner ended is not placed again before that reset.
async fn check_pause(core: &Arc<Core>, key: &Key) {
    let (on, at) = pause_settings(core);
    if !on || !is_subscription(&key.0) {
        return;
    }
    let now = now(core);
    let hit = {
        let g = inner(core);
        if g.accounts.contains_key(key) {
            return;
        }
        let Some(report) = g.book.get(key) else { return };
        let hit = report
            .meter
            .windows()
            .iter()
            .filter(|w| w.resets_at_ms.is_some_and(|t| t > now))
            .filter(|w| match (at, w.used_pct) {
                (Some(p), Some(used)) => used >= f32::from(p),
                _ => w.status == usage::LimitStatus::Warning,
            })
            .filter_map(|w| Some((w.resets_at_ms?, w.label.clone())))
            .max_by_key(|(t, _)| *t);
        match hit {
            Some((t, _)) if g.dismissed.get(key).is_some_and(|d| *d >= t) => None,
            other => other,
        }
    };
    if let Some((until, label)) = hit {
        holds::hold_account(core, key.clone(), HoldReason::PauseOnWarning, Some(until), Some(label), None).await;
        wake(core);
    }
}

async fn set_pause(core: &Arc<Core>, on: bool, at_pct: Option<u8>) -> RpcResult<()> {
    if let Some(p) = at_pct
        && !(1..=100).contains(&p)
    {
        return Err(RpcError::bad_request(format!("{p}% is not a threshold: give a percentage from 1 to 100")));
    }
    core.store.set_setting(usage::settings::PAUSE_ON_WARNING, &serde_json::json!(on))?;
    match at_pct {
        Some(p) => core.store.set_setting(usage::settings::PAUSE_AT_PCT, &serde_json::json!(p))?,
        None => {
            core.store.delete_setting(usage::settings::PAUSE_AT_PCT)?;
        }
    }
    inner(core).pause = Some((on, at_pct));
    if on {
        let keys: Vec<Key> = inner(core).book.keys().cloned().collect();
        for key in keys {
            check_pause(core, &key).await;
        }
    } else {
        // Off: the accounts it paused continue now.
        let paused: Vec<Key> = inner(core).accounts.iter().filter(|(_, h)| h.reason == HoldReason::PauseOnWarning).map(|(k, _)| k.clone()).collect();
        let mut list = Vec::new();
        for key in paused {
            list.extend(holds::end_account(core, &key, true));
        }
        holds::spawn_resumes(core, list, holds::Ended::Owner);
    }
    Ok(())
}

// ───────────────────────────────── requests ─────────────────────────────────

/// The usage requests (capability `usage.v1`).
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::UsageStatus { agent } => Ok(Response::Usage(status(core, agent)?)),
        Request::RefreshUsage { provider } => {
            refresh(core, provider).await?;
            Ok(Response::Usage(status(core, None)?))
        }
        Request::ResumeHold { agent, provider } => {
            holds::resume_request(core, agent, provider).await?;
            Ok(Response::Ok)
        }
        Request::CancelHold { agent, provider } => {
            holds::cancel_request(core, agent, provider).await?;
            Ok(Response::Ok)
        }
        Request::SetSpendCap { scope, micro_usd } => {
            caps::set(core, scope, micro_usd).await?;
            Ok(Response::Ok)
        }
        Request::SetPauseOnWarning { on, at_pct } => {
            set_pause(core, on, at_pct).await?;
            Ok(Response::Ok)
        }
        _ => Err(RpcError::internal("not a usage request")),
    }
}

fn status(core: &Arc<Core>, agent: Option<AgentId>) -> RpcResult<UsageStatus> {
    let caps = caps::caps(core);
    let (pause_on_warning, pause_at_pct) = pause_settings(core);
    let providers = book::reports(&inner(core), now(core));
    let infos = match agent {
        Some(a) => vec![core.agent_info(a)?],
        None => core.list_agents(None)?,
    };
    let agents = infos
        .into_iter()
        .map(|i| AgentUsage {
            agent: i.id,
            spend: i.meta.spend,
            cap_micro_usd: if pays_per_token(&i) { caps.agent_cap(&i.id) } else { None },
            hold: i.meta.hold,
        })
        .collect();
    Ok(UsageStatus { providers, agents, caps, pause_on_warning, pause_at_pct })
}

/// `RefreshUsage`: OpenRouter's `/key` (credits left and the limit) and the subscriptions that can be asked
/// ([`ask`]); the other providers' numbers come with their turns. A subscription whose agents wait is asked in the
/// background whether they still have to.
async fn refresh(core: &Arc<Core>, provider: Option<ProviderId>) -> RpcResult<()> {
    let (failed, credit) = tokio::join!(ask::ask(core, provider.as_ref()), refresh_credit(core, provider.as_ref()));
    early::look(core, provider.as_ref(), true);
    for (p, why) in failed {
        if provider.is_some() {
            return Err(RpcError::new(ErrorCode::Unavailable, format!("The usage of {} could not be read: {why}", p.display_name())));
        }
        tracing::info!(provider = %p, "usage was not refreshed: {why}");
    }
    credit
}

async fn refresh_credit(core: &Arc<Core>, provider: Option<&ProviderId>) -> RpcResult<()> {
    if !provider.is_none_or(|p| *p == ProviderId::OpenRouter) {
        return Ok(());
    }
    match crate::providers::openrouter_credits(core).await {
        Ok(Some((account, UsageMeter::Metered { credits_left_micro_usd, credit_limit_micro_usd, .. }))) => {
            let key: Key = (ProviderId::OpenRouter, account);
            let report = book::set_credits(&mut inner(core), key, credits_left_micro_usd, credit_limit_micro_usd, MeterSource::Endpoint, now(core));
            if let Some(r) = report {
                core.publish(Event::UsageChanged(r));
            }
            Ok(())
        }
        Ok(_) if provider.is_none() => Ok(()),
        Ok(_) => Err(RpcError::new(ErrorCode::NotFound, "OpenRouter has no key, so it has no credit to show: add one under Settings → Providers")),
        Err(e) if provider.is_none() => {
            tracing::info!("OpenRouter's credit was not refreshed: {}", e.message);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

// ───────────────────────────────── the timer ─────────────────────────────────

/// Start the timer task (once): holds are re-armed from the store, and the ones whose reset passed while mlcd was
/// down resume at once.
pub(crate) fn start(core: &Arc<Core>) {
    if core.usage.started.swap(true, Ordering::SeqCst) {
        return;
    }
    drop(inner(core));
    let core = core.clone();
    tokio::spawn(async move {
        let mut shutdown = core.shutdown_tx.subscribe();
        loop {
            let wait = tick(&core).await;
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = core.usage.wake.notified() => {}
                _ = shutdown.wait_for(|v| *v) => break,
            }
        }
    });
}

/// One pass: resume what is due, then book what was observed (pricing may wait on a model list, so it comes
/// second). Answers how long to sleep: never more than [`usage::CLOCK_POLL_MS`], so a reset is seen within 30 s of
/// the wall clock even after the Mac slept.
async fn tick(core: &Arc<Core>) -> Duration {
    let poll = Duration::from_millis(usage::CLOCK_POLL_MS);
    if core.is_shutting_down() {
        return poll;
    }
    let now = now(core);
    let quiesced = crate::quiesce::is_quiesced(core);
    if !quiesced {
        let (accounts, agents) = {
            let g = inner(core);
            let accounts: Vec<Key> = g.accounts.iter().filter(|(_, h)| h.is_due(now)).map(|(k, _)| k.clone()).collect();
            let agents: Vec<AgentId> = g
                .agents
                .iter()
                .filter(|(a, h)| h.is_due(now) && !g.resuming.contains(a))
                .filter(|(_, h)| !holds::is_account_hold(h) || !g.accounts.contains_key(&(h.provider.clone(), h.account.clone())))
                .map(|(a, _)| *a)
                .collect();
            (accounts, agents)
        };
        let mut list = Vec::new();
        for key in accounts {
            list.extend(holds::end_account(core, &key, false));
        }
        for a in agents {
            if !list.contains(&a) {
                list.push(a);
            }
        }
        holds::spawn_resumes(core, list, holds::Ended::Reset);
        early::look(core, None, false);
        ask::when_due(core);
    }
    book_pending(core).await;
    let now = self::now(core);
    let g = inner(core);
    let next = g.accounts.values().chain(g.agents.values()).filter_map(UsageHold::resume_at_ms).min();
    match next {
        Some(t) if t > now => poll.min(Duration::from_millis(t - now)),
        // Due but waiting for the quiesce to end, or a resume under way: look again soon.
        Some(_) => poll.min(Duration::from_secs(1)),
        None => poll,
    }
}

// ───────────────────────────────── test hooks ─────────────────────────────────

/// Hooks for the daemon's integration tests (`tests/usage*.rs`): the clock, and the calls the agent loop makes.
#[doc(hidden)]
pub mod testing {
    use crate::DaemonHandle;
    use mlc_agent::HoldRequest;
    use mlc_protocol::AgentId;
    use mlc_protocol::usage::{HoldReason, UsageMeter};
    use std::sync::atomic::Ordering;

    /// The daemon's usage clock (Unix ms).
    pub fn now(d: &DaemonHandle) -> u64 { super::now(&d.core) }

    /// Move the usage clock by `ms` and wake the timer.
    pub fn advance_clock(d: &DaemonHandle, ms: i64) {
        d.core.usage.offset_ms.fetch_add(ms, Ordering::SeqCst);
        super::wake(&d.core);
    }

    /// One timer pass now (books what was observed, resumes what is due).
    pub async fn tick(d: &DaemonHandle) { super::tick(&d.core).await; }

    /// What `AgentEnv::limit_reached` does for `agent` (its own provider).
    pub async fn limit_reached(d: &DaemonHandle, agent: AgentId, until_ms: Option<u64>, window: Option<&str>, reason: HoldReason) {
        let Ok(info) = d.core.agent_info(agent) else { return };
        let req = HoldRequest { provider: info.spec.provider, until_ms, window: window.map(str::to_string), reason, note: None };
        super::limit_reached(&d.core, agent, req).await;
    }

    /// What `AgentEnv::record_meter` does.
    pub async fn record_meter(d: &DaemonHandle, agent: AgentId, meter: UsageMeter) { super::record_meter(&d.core, agent, meter).await; }

    /// What `AgentEnv::spend_check` answers.
    pub async fn spend_check(d: &DaemonHandle, agent: AgentId) -> Option<String> { super::spend_check(&d.core, agent).await }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_per_million_tokens_times_tokens_is_micro_dollars() {
        let p = ModelPrice { input: Some(3.0), output: Some(15.0), cache_read: Some(0.3) };
        // 1,000 input tokens at $3/M = $0.003 = 3,000 micro-dollars; 100 output at $15/M = 1,500.
        assert_eq!(price_micro(&p, 1_000, 0, 100), Some(4_500));
        // 800 of the 1,000 input tokens read from the cache at $0.30/M.
        assert_eq!(price_micro(&p, 1_000, 800, 0), Some(600 + 240));
        // More cached than input is read as all cached.
        assert_eq!(price_micro(&p, 10, 50, 0), Some(3));
        assert_eq!(price_micro(&ModelPrice::default(), 1_000, 0, 1_000), None);
        let free = ModelPrice { input: Some(0.0), output: Some(0.0), cache_read: None };
        assert_eq!(price_micro(&free, 1_000, 0, 1_000), Some(0));
        let only_output = ModelPrice { input: None, output: Some(2.0), cache_read: None };
        assert_eq!(price_micro(&only_output, 1_000, 0, 10), Some(20));
    }

    #[test]
    fn subscriptions_are_the_sign_in_and_the_cli() {
        assert!(is_subscription(&ProviderId::ClaudeCode) && is_subscription(&ProviderId::OpenAi));
        assert!(!is_subscription(&ProviderId::OpenRouter) && !is_subscription(&ProviderId::Custom("mock".into())));
    }

    #[test]
    fn a_subscription_agent_pays_per_token_once_its_sessions_spent_dollars() {
        let spec = |provider: ProviderId| AgentSpec {
            name: "a".into(),
            provider,
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let info = |provider: ProviderId| AgentInfo {
            id: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            spec: spec(provider),
            state: AgentState::Idle,
            branch: String::new(),
            workdir: Default::default(),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 0,
            meta: Default::default(),
        };
        let mut cli = info(ProviderId::ClaudeCode);
        assert!(!pays_per_token(&cli), "a sign-in pays per window");
        cli.meta.spend.micro_usd = 1;
        assert!(pays_per_token(&cli), "a session on an API key booked dollars");
        assert!(pays_per_token(&info(ProviderId::OpenRouter)));
    }
}
