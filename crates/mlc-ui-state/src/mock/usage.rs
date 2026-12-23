//! Usage in [`super::MockSource`] (docs/specs/usage.md), so the status bar, the hold bar and Settings → Usage work in
//! `malachite --mock` and in tests.
//!
//! * Meters. A Claude subscription (5-hour 42%, weekly 64%), the ChatGPT sign-in (5-hour 18%, weekly 90%: near the
//!   limit), xAI on its default key (tokens and an estimated $4.62) and the mock provider (an estimate in turns).
//!   Every finished turn moves its provider's meter a little and pushes `Event::UsageChanged`; a window never fills
//!   up by itself, and one whose reset passed starts over.
//! * Spend and caps. Bolt (xAI) has spent $4.62 of its $5.00 cap; the default cap is $25.00. A turn on an API key
//!   costs list price × tokens (estimated); subscriptions and the free mock provider cost nothing. An agent at its
//!   cap, or its swarm's, is stopped before its next turn with the cap notice, like mlcd; raising the cap and Resume
//!   continue it.
//! * Holds. The showcase's Quill waits for Claude's 5-hour limit (the window is at 100%, so any Claude Code agent
//!   messaged then waits too). A held agent's messages are parked in order (at most 64) with one notice; Resume runs
//!   them (the mock's provider takes work again at once: a full window starts over), Cancel drops them (they stay
//!   posted). Pause on warning (off by default) holds a subscription agent whose window is near its limit until the
//!   window resets; Resume lets it go on regardless until then. [`MockSource::set_hold`] puts any agent on a hold
//!   (tests, design previews).
//! * Requests answer like mlcd: `UsageStatus` and `RefreshUsage` with the status, the others `Ok`; an unknown agent
//!   is `NotFound`, a hold request that names nothing and a percentage outside 1..=100 are `BadRequest`.
//!
//! The demo seed's agents are never held (tests talk to them); only the showcase starts with a hold.

use super::{Db, MockInner, MockSeed, MockSource, not_found, rpc_err};
use crate::usage::{Zone, payer_name, possessive, resumes_at};
use mlc_protocol::keys::DEFAULT_KEY;
use mlc_protocol::usage::{
    AgentUsage, CapScope, CostSource, HoldReason, LimitStatus, MAX_QUEUED, MeterSource, SUBSCRIPTION, SpendCaps, UsageHold, UsageMeter,
    UsageReport, UsageStatus, UsageWindow, cap_notice, format_usd, pct_from_percent, window_label,
};
use mlc_protocol::{AgentId, AgentInfo, Author, ErrorCode, Event, Message, MessageId, MessageStatus, Millis, Part, ProviderId, Request, Response, Room, now_ms};
use std::collections::HashMap;
use std::sync::Arc;

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

/// A turn waiting on a hold: the message it answers and its text.
type Parked = (Option<(Room, MessageId)>, String);

#[derive(Default)]
pub(super) struct MockUsage {
    reports: Vec<UsageReport>,
    caps: SpendCaps,
    pause_on_warning: bool,
    pause_at_pct: Option<u8>,
    /// Turns waiting on each agent's hold, in order.
    parked: HashMap<AgentId, Vec<Parked>>,
    /// Agents the owner resumed past pause-on-warning: not paused again before this time (the window's reset).
    waived: HashMap<AgentId, Millis>,
}

/// List price of the mock's API-key providers, micro-dollars per million tokens (in, out). `None`: no dollars (a
/// subscription, or the free mock provider).
fn price(provider: &ProviderId) -> Option<(u64, u64)> {
    match provider {
        ProviderId::OpenAi | ProviderId::ClaudeCode => None,
        ProviderId::Custom(name) if name == "mock" => None,
        ProviderId::Xai => Some((200_000, 1_500_000)),
        _ => Some((1_000_000, 4_000_000)),
    }
}

fn cost(provider: &ProviderId, input: u64, output: u64) -> Option<u64> {
    let (per_in, per_out) = price(provider)?;
    Some((input.saturating_mul(per_in).saturating_add(output.saturating_mul(per_out)) / 1_000_000).max(1))
}

fn is_subscription(provider: &ProviderId) -> bool { matches!(provider, ProviderId::OpenAi | ProviderId::ClaudeCode) }

/// The account an agent's usage is booked on: the subscription, else its key slot.
fn account_of(a: &AgentInfo) -> String {
    if is_subscription(&a.spec.provider) { SUBSCRIPTION.into() } else { a.spec.tuning.key.clone().unwrap_or_else(|| DEFAULT_KEY.into()) }
}

fn window(id: &str, minutes: u32, pct: f64, status: LimitStatus, resets_at_ms: Millis, binding: bool) -> UsageWindow {
    UsageWindow {
        id: id.into(),
        label: window_label(id, Some(minutes)),
        used_pct: pct_from_percent(pct),
        status,
        resets_at_ms: Some(resets_at_ms),
        window_minutes: Some(minutes),
        binding,
    }
}

fn first_named(db: &Db, name: &str) -> Option<usize> { db.agents.iter().position(|a| a.spec.name == name) }

/// The meters, spend and caps the demo starts with; the showcase adds Quill waiting for Claude's 5-hour limit.
pub(super) fn seed(inner: &Arc<MockInner>, seed: MockSeed) {
    if seed == MockSeed::Empty {
        return;
    }
    let now = now_ms();
    let mut guard = inner.db.lock();
    let db = &mut *guard;
    let showcase = seed == MockSeed::Showcase;
    let five_hour_reset = now + HOUR_MS + 12 * MINUTE_MS;
    let five_hour = if showcase {
        window("five_hour", 300, 100.0, LimitStatus::Rejected, five_hour_reset, true)
    } else {
        window("five_hour", 300, 42.0, LimitStatus::Allowed, five_hour_reset, true)
    };
    db.usage.reports = vec![
        UsageReport {
            provider: ProviderId::ClaudeCode,
            account: SUBSCRIPTION.into(),
            meter: UsageMeter::Windows { windows: vec![five_hour, window("seven_day", 10_080, 64.0, LimitStatus::Allowed, now + 3 * DAY_MS + 4 * HOUR_MS, false)] },
            source: MeterSource::Stream,
            observed_ms: now - 3 * MINUTE_MS,
        },
        UsageReport {
            provider: ProviderId::OpenAi,
            account: SUBSCRIPTION.into(),
            meter: UsageMeter::Windows {
                windows: vec![
                    window("primary", 300, 18.0, LimitStatus::Allowed, now + 3 * HOUR_MS + 5 * MINUTE_MS, false),
                    window("secondary", 10_080, 90.0, LimitStatus::Warning, now + 2 * DAY_MS + 6 * HOUR_MS, false),
                ],
            },
            source: MeterSource::Headers,
            observed_ms: now - 12 * MINUTE_MS,
        },
        UsageReport {
            provider: ProviderId::Xai,
            account: DEFAULT_KEY.into(),
            meter: UsageMeter::Metered {
                input_tokens: 1_284_000,
                output_tokens: 96_400,
                cached_tokens: 640_000,
                spent_micro_usd: Some(4_620_000),
                cost_source: CostSource::Estimate,
                credits_left_micro_usd: None,
                credit_limit_micro_usd: None,
            },
            source: MeterSource::Estimate,
            observed_ms: now - 25 * MINUTE_MS,
        },
        UsageReport {
            provider: ProviderId::Custom("mock".into()),
            account: DEFAULT_KEY.into(),
            meter: UsageMeter::Unknown { turns_5h: 3, note: Some("The mock provider reports no usage; Malachite counts its turns.".into()) },
            source: MeterSource::Estimate,
            observed_ms: now - 40 * MINUTE_MS,
        },
    ];
    db.usage.caps.default_micro_usd = Some(25_000_000);
    if let Some(i) = first_named(db, "Bolt") {
        let bolt = &mut db.agents[i];
        db.usage.caps.agents.insert(bolt.id, 5_000_000);
        bolt.meta.spend.micro_usd = 4_620_000;
        bolt.meta.spend.estimated = true;
        bolt.meta.spend.turns = 37;
    }
    if showcase && let Some(i) = first_named(db, "Quill") {
        let mut hold = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, now - 21 * MINUTE_MS);
        hold.window = Some("5-hour".into());
        hold.until_ms = Some(five_hour_reset);
        db.agents[i].meta.hold = Some(hold);
    }
}

/// What the agent's spend becomes after a turn of `input` and `output` tokens (estimated list price).
pub(super) fn charge_turn(a: &mut AgentInfo, input: u64, output: u64) {
    let Some(cost) = cost(&a.spec.provider, input, output) else { return };
    let spend = &mut a.meta.spend;
    spend.micro_usd = spend.micro_usd.saturating_add(cost);
    spend.estimated = true;
    spend.turns = spend.turns.saturating_add(1);
}

/// The root of `id`'s spawn tree.
fn root_of(agents: &[AgentInfo], id: AgentId) -> AgentId {
    let mut root = id;
    for _ in 0..=agents.len() {
        match agents.iter().find(|a| a.id == root).and_then(|a| a.meta.parent) {
            Some(parent) if parent != root => root = parent,
            _ => break,
        }
    }
    root
}

/// The hold an agent gets before its next turn, if any: its cap (or its swarm's) is reached, its subscription's
/// window is at its limit, or pause on warning applies.
fn new_hold(usage: &MockUsage, agents: &[AgentInfo], a: &AgentInfo, now: Millis) -> Option<UsageHold> {
    let provider = &a.spec.provider;
    let account = account_of(a);
    if price(provider).is_some() || !a.meta.spend.is_zero() {
        let spent = a.meta.spend.micro_usd;
        let own = usage.caps.agent_cap(&a.id).filter(|cap| spent >= *cap).map(|cap| cap_notice(cap, spent));
        let note = own.or_else(|| {
            let root = root_of(agents, a.id);
            let cap = *usage.caps.swarms.get(&root)?;
            let together: u64 = agents.iter().filter(|x| root_of(agents, x.id) == root).map(|x| x.meta.spend.micro_usd).sum();
            (together >= cap).then(|| format!("Stopped at its swarm's {} cap: {} spent", format_usd(cap), format_usd(together)))
        });
        if let Some(note) = note {
            let mut hold = UsageHold::new(provider.clone(), account, HoldReason::SpendCap, now);
            hold.note = Some(note);
            return Some(hold);
        }
    }
    let report = usage.reports.iter().find(|r| &r.provider == provider && r.account == account)?;
    let live = || report.meter.windows().iter().filter(|w| w.resets_at_ms.is_none_or(|t| t > now));
    if let Some(w) = live().filter(|w| w.status.is_rejected()).max_by_key(|w| w.resets_at_ms) {
        let mut hold = UsageHold::new(provider.clone(), account, HoldReason::LimitReached, now);
        hold.window = Some(w.label.clone());
        hold.until_ms = w.resets_at_ms;
        return Some(hold);
    }
    let waived = usage.waived.get(&a.id).is_some_and(|until| *until > now);
    if usage.pause_on_warning && is_subscription(provider) && !waived {
        let near = |w: &&UsageWindow| match usage.pause_at_pct {
            Some(pct) => w.used_pct.is_some_and(|used| used >= f32::from(pct)),
            None => w.status == LimitStatus::Warning,
        };
        if let Some(w) = live().filter(near).min_by_key(|w| w.resets_at_ms) {
            let mut hold = UsageHold::new(provider.clone(), account, HoldReason::PauseOnWarning, now);
            hold.window = Some(w.label.clone());
            hold.until_ms = w.resets_at_ms;
            return Some(hold);
        }
    }
    None
}

/// The one notice a hold posts in the agent's room.
fn notice(a: &AgentInfo, hold: &UsageHold, usage: &MockUsage, now: Millis) -> String {
    let who = possessive(&payer_name(&hold.provider));
    let window = hold.window.as_deref().map(|w| format!("{who} {w} limit")).unwrap_or_else(|| format!("{who} limit"));
    let resumes = match hold.until_ms {
        // " Resumes at 2:00 pm." today, " Resumes Fri 2:00 pm." later.
        Some(t) => format!(" R{}.", resumes_at(t, now, Zone::Local).trim_start_matches('r')),
        None => String::new(),
    };
    match hold.reason {
        HoldReason::SpendCap => {
            format!("{}. Raise the cap in Settings → Usage, then press Resume now.", hold.note.as_deref().unwrap_or("Stopped at its dollar cap"))
        }
        HoldReason::PauseOnWarning => {
            let at = usage.pause_at_pct.map(|p| format!("{p}% of ")).unwrap_or_else(|| "the warning of ".into());
            format!("Paused at {at}{window} (pause on warning is on).{resumes} {}'s messages wait and go out in order.", a.spec.name)
        }
        HoldReason::LimitReached | HoldReason::Other => {
            format!("Paused: {window}.{resumes} Messages sent to {} meanwhile wait and go out in order.", a.spec.name)
        }
    }
}

/// The status as mlcd answers it: every report, the agents with spend, a hold or their own cap (or the one asked
/// about), the caps and the pause setting.
fn status(db: &Db, only: Option<AgentId>) -> UsageStatus {
    let caps = &db.usage.caps;
    let agents = db
        .agents
        .iter()
        .filter(|a| match only {
            Some(id) => a.id == id,
            None => !a.meta.spend.is_zero() || a.meta.hold.is_some() || caps.agents.contains_key(&a.id),
        })
        .map(|a| AgentUsage { agent: a.id, spend: a.meta.spend, hold: a.meta.hold.clone(), cap_micro_usd: caps.agent_cap(&a.id) })
        .collect();
    UsageStatus {
        providers: db.usage.reports.clone(),
        agents,
        caps: caps.clone(),
        pause_on_warning: db.usage.pause_on_warning,
        pause_at_pct: db.usage.pause_at_pct,
    }
}

/// The held agents a `ResumeHold` / `CancelHold` is about, longest waiting first.
fn targets(db: &Db, agent: Option<AgentId>, provider: Option<&ProviderId>) -> Result<Vec<AgentId>, String> {
    match (agent, provider) {
        (Some(id), _) => {
            let a = db.agents.iter().find(|a| a.id == id).ok_or_else(|| not_found("agent"))?;
            Ok(a.meta.hold.is_some().then_some(id).into_iter().collect())
        }
        (None, Some(p)) => {
            let mut held: Vec<(Millis, AgentId)> =
                db.agents.iter().filter_map(|a| a.meta.hold.as_ref().filter(|h| &h.provider == p).map(|h| (h.since_ms, a.id))).collect();
            held.sort();
            Ok(held.into_iter().map(|(_, id)| id).collect())
        }
        (None, None) => Err(rpc_err(ErrorCode::BadRequest, "name an agent or a provider")),
    }
}

/// The account's full windows start over (the mock's provider takes work again when the owner resumes).
fn start_over(report: &mut UsageReport, now: Millis) -> bool {
    let UsageMeter::Windows { windows } = &mut report.meter else { return false };
    let mut changed = false;
    for w in windows.iter_mut().filter(|w| w.status.is_rejected()) {
        w.status = LimitStatus::Allowed;
        w.used_pct = pct_from_percent(2.0);
        w.resets_at_ms = Some(now + u64::from(w.window_minutes.unwrap_or(300)) * MINUTE_MS);
        changed = true;
    }
    if changed {
        report.observed_ms = now;
    }
    changed
}

impl MockInner {
    pub(super) fn handle_usage(&self, this: &Arc<MockInner>, db: &mut Db, req: Request) -> Result<Response, String> {
        Ok(match req {
            Request::UsageStatus { agent } => {
                if let Some(id) = agent
                    && !db.agents.iter().any(|a| a.id == id)
                {
                    return Err(not_found("agent"));
                }
                Response::Usage(status(db, agent))
            }
            Request::RefreshUsage { provider } => {
                let now = now_ms();
                for r in db.usage.reports.iter_mut().filter(|r| provider.as_ref().is_none_or(|p| &r.provider == p)) {
                    r.observed_ms = now;
                    self.emit(Event::UsageChanged(r.clone()));
                }
                Response::Usage(status(db, None))
            }
            Request::ResumeHold { agent, provider } => {
                for id in targets(db, agent, provider.as_ref())? {
                    self.end_hold(this, db, id, true);
                }
                Response::Ok
            }
            Request::CancelHold { agent, provider } => {
                for id in targets(db, agent, provider.as_ref())? {
                    self.end_hold(this, db, id, false);
                }
                Response::Ok
            }
            Request::SetSpendCap { scope, micro_usd } => {
                if micro_usd == Some(0) {
                    // As mlcd answers.
                    return Err(rpc_err(ErrorCode::BadRequest, "A $0.00 cap would stop the agent before its first step: give an amount, or remove the cap."));
                }
                if let CapScope::Agent(id) | CapScope::Swarm(id) = scope
                    && !db.agents.iter().any(|a| a.id == id)
                {
                    return Err(not_found("agent"));
                }
                db.usage.caps.set(&scope, micro_usd);
                Response::Ok
            }
            Request::SetPauseOnWarning { on, at_pct } => {
                if at_pct.is_some_and(|p| !(1..=100).contains(&p)) {
                    return Err(rpc_err(ErrorCode::BadRequest, "the percentage must be from 1 to 100"));
                }
                db.usage.pause_on_warning = on;
                db.usage.pause_at_pct = at_pct;
                Response::Ok
            }
            _ => return Err(rpc_err(ErrorCode::BadRequest, "not a usage request")),
        })
    }

    /// End `id`'s hold. `resume`: its parked turns run in order (a full window of its account starts over);
    /// otherwise they are dropped (the messages stay posted).
    fn end_hold(&self, this: &Arc<MockInner>, db: &mut Db, id: AgentId, resume: bool) {
        let Some(a) = db.agents.iter_mut().find(|a| a.id == id) else { return };
        let Some(hold) = a.meta.hold.take() else { return };
        let a = a.clone();
        self.emit(Event::AgentUpserted(a));
        let parked = db.usage.parked.remove(&id).unwrap_or_default();
        if !resume {
            return;
        }
        let now = now_ms();
        match hold.reason {
            HoldReason::LimitReached => {
                if let Some(r) = db.usage.reports.iter_mut().find(|r| r.provider == hold.provider && r.account == hold.account)
                    && start_over(r, now)
                {
                    self.emit(Event::UsageChanged(r.clone()));
                }
            }
            HoldReason::PauseOnWarning => {
                db.usage.waived.insert(id, hold.until_ms.unwrap_or(now + 5 * HOUR_MS));
            }
            HoldReason::SpendCap | HoldReason::Other => {}
        }
        for (prompt, text) in parked {
            self.queue_turn(this, db, id, prompt, text);
        }
    }

    /// Called before a turn is queued: a held agent (or one that must wait now: its cap, its window, pause on
    /// warning) keeps the turn for its resume and `None` is returned; otherwise the turn comes back to run.
    pub(super) fn park_if_held(&self, db: &mut Db, agent: AgentId, prompt: Option<(Room, MessageId)>, text: String) -> Option<Parked> {
        let now = now_ms();
        let Some(i) = db.agents.iter().position(|a| a.id == agent) else { return Some((prompt, text)) };
        let fresh = db.agents[i].meta.hold.is_none();
        if fresh {
            let Some(hold) = new_hold(&db.usage, &db.agents, &db.agents[i], now) else { return Some((prompt, text)) };
            db.agents[i].meta.hold = Some(hold);
        }
        let parked = db.usage.parked.entry(agent).or_default();
        let first = parked.is_empty();
        let hold = db.agents[i].meta.hold.as_mut().expect("held");
        let keep = match prompt {
            Some((_, message)) => hold.queue(message),
            None => parked.len() < MAX_QUEUED,
        };
        if keep {
            parked.push((prompt, text));
        }
        let a = db.agents[i].clone();
        if keep || fresh {
            self.emit(Event::AgentUpserted(a.clone()));
        }
        if fresh || first {
            let hold = a.meta.hold.as_ref().expect("held");
            let text = notice(&a, hold, &db.usage, now);
            let msg = Message {
                id: MessageId::new(),
                category: a.category,
                room: a.room,
                author: Author::System,
                created_ms: now,
                parts: vec![Part::Text { text }],
                status: MessageStatus::Complete,
                place: Default::default(),
            };
            self.insert_message(db, msg);
        }
        None
    }

    /// A turn of `agent` finished: the meter of its account (else its provider's first) moves and is pushed.
    pub(super) fn usage_after_turn(&self, db: &mut Db, agent: &AgentInfo, input: u64, output: u64) {
        let now = now_ms();
        let provider = &agent.spec.provider;
        let account = account_of(agent);
        let reports = &mut db.usage.reports;
        let Some(i) = reports.iter().position(|r| &r.provider == provider && r.account == account).or_else(|| reports.iter().position(|r| &r.provider == provider))
        else {
            return;
        };
        let r = &mut reports[i];
        match &mut r.meter {
            UsageMeter::Windows { windows } => {
                for w in windows.iter_mut() {
                    let minutes = w.window_minutes.unwrap_or(300);
                    let length = u64::from(minutes.max(1)) * MINUTE_MS;
                    if let Some(t) = w.resets_at_ms.filter(|t| *t <= now) {
                        // The window rolled over since: a new one starts.
                        w.resets_at_ms = Some(t + (now - t) / length * length + length);
                        w.used_pct = Some(0.0);
                        w.status = LimitStatus::Allowed;
                    }
                    if w.status.is_rejected() {
                        continue;
                    }
                    let step = if minutes <= 300 { 0.5 } else { 0.1 };
                    let used = (w.used_pct.unwrap_or(0.0) + step).min(99.0);
                    w.used_pct = Some(used);
                    if used >= 90.0 && w.status == LimitStatus::Allowed {
                        w.status = LimitStatus::Warning;
                    }
                }
            }
            UsageMeter::Metered { input_tokens, output_tokens, spent_micro_usd, cost_source, .. } => {
                *input_tokens = input_tokens.saturating_add(input);
                *output_tokens = output_tokens.saturating_add(output);
                if let Some(c) = cost(provider, input, output) {
                    *spent_micro_usd = Some(spent_micro_usd.unwrap_or(0).saturating_add(c));
                    if *cost_source == CostSource::None {
                        *cost_source = CostSource::Estimate;
                    }
                }
            }
            UsageMeter::Unknown { turns_5h, .. } => *turns_5h = turns_5h.saturating_add(1),
        }
        r.observed_ms = now;
        let report = r.clone();
        self.emit(Event::UsageChanged(report));
    }
}

impl MockSource {
    /// Put `agent` on `hold`, or end its hold with `None` (what it had parked is dropped), and announce it with
    /// `AgentUpserted` as mlcd would. For tests and design previews; an unknown agent is ignored.
    pub fn set_hold(&self, agent: AgentId, hold: Option<UsageHold>) {
        let mut guard = self.inner.db.lock();
        let db = &mut *guard;
        let Some(a) = db.agents.iter_mut().find(|a| a.id == agent) else { return };
        if hold.is_none() {
            db.usage.parked.remove(&agent);
        }
        a.meta.hold = hold;
        let a = a.clone();
        self.inner.emit(Event::AgentUpserted(a));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockOptions;
    use std::time::Duration;

    fn source(seed: MockSeed) -> MockSource { MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }, seed) }

    fn agent(src: &MockSource, name: &str) -> AgentInfo { src.inner.db.lock().agents.iter().find(|a| a.spec.name == name).cloned().expect(name) }

    fn status_of(src: &MockSource) -> UsageStatus {
        match src.handle(Request::UsageStatus { agent: None }) {
            Ok(Response::Usage(s)) => s,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_demo_has_windows_dollars_and_an_estimate_but_nobody_waits() {
        let src = source(MockSeed::Demo);
        let s = status_of(&src);
        let claude = s.providers.iter().find(|r| r.provider == ProviderId::ClaudeCode).unwrap();
        assert_eq!(claude.meter.binding_window().map(|w| w.label.as_str()), Some("5-hour"));
        let chatgpt = s.providers.iter().find(|r| r.provider == ProviderId::OpenAi).unwrap();
        assert_eq!(chatgpt.meter.binding_window().map(|w| (w.label.as_str(), w.status)), Some(("weekly", LimitStatus::Warning)));
        let bolt = agent(&src, "Bolt");
        assert_eq!(s.caps.agent_cap(&bolt.id), Some(5_000_000));
        assert_eq!(bolt.meta.spend.label(), "$4.62 (est.)");
        assert!(src.inner.db.lock().agents.iter().all(|a| a.meta.hold.is_none()), "tests talk to the demo's agents");
        assert!(s.providers.iter().any(|r| matches!(r.meter, UsageMeter::Unknown { turns_5h: 3, .. })));
        assert_eq!(status_of(&source(MockSeed::Empty)), UsageStatus::default());
    }

    #[test]
    fn the_showcase_holds_quill_on_claudes_five_hour_limit() {
        let src = source(MockSeed::Showcase);
        let quill = agent(&src, "Quill");
        let hold = quill.meta.hold.expect("held");
        assert_eq!((hold.reason, hold.window.as_deref()), (HoldReason::LimitReached, Some("5-hour")));
        let s = status_of(&src);
        let claude = s.providers.iter().find(|r| r.provider == ProviderId::ClaudeCode).unwrap();
        assert!(claude.meter.is_rejected());
        assert_eq!(claude.meter.rejected_until_ms(), hold.until_ms);
    }

    #[test]
    fn requests_are_checked_like_mlcd() {
        let src = source(MockSeed::Demo);
        let nobody = AgentId::new();
        assert!(src.handle(Request::UsageStatus { agent: Some(nobody) }).unwrap_err().starts_with("NotFound"));
        assert!(src.handle(Request::ResumeHold { agent: None, provider: None }).unwrap_err().starts_with("BadRequest"));
        assert!(src.handle(Request::CancelHold { agent: Some(nobody), provider: None }).unwrap_err().starts_with("NotFound"));
        assert!(src.handle(Request::SetSpendCap { scope: CapScope::Swarm(nobody), micro_usd: Some(1) }).unwrap_err().starts_with("NotFound"));
        assert!(src.handle(Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(0) }).unwrap_err().starts_with("BadRequest"));
        assert!(src.handle(Request::SetPauseOnWarning { on: true, at_pct: Some(0) }).unwrap_err().starts_with("BadRequest"));
        assert!(src.handle(Request::SetPauseOnWarning { on: true, at_pct: Some(101) }).unwrap_err().starts_with("BadRequest"));
        // Nothing to resume is not an error.
        let atlas = agent(&src, "Atlas");
        assert_eq!(src.handle(Request::ResumeHold { agent: Some(atlas.id), provider: None }), Ok(Response::Ok));
        assert_eq!(src.handle(Request::SetPauseOnWarning { on: true, at_pct: Some(90) }), Ok(Response::Ok));
        let s = status_of(&src);
        assert!(s.pause_on_warning && s.pause_at_pct == Some(90));
    }

    #[test]
    fn a_turn_costs_list_price_on_a_key_and_nothing_on_a_subscription() {
        let src = source(MockSeed::Demo);
        let mut bolt = agent(&src, "Bolt");
        let before = bolt.meta.spend;
        charge_turn(&mut bolt, 2_000, 220);
        assert_eq!(bolt.meta.spend.micro_usd - before.micro_usd, (2_000 * 200_000 + 220 * 1_500_000) / 1_000_000);
        assert_eq!(bolt.meta.spend.turns, before.turns + 1);
        let mut quill = agent(&src, "Quill");
        charge_turn(&mut quill, 2_000, 220);
        assert!(quill.meta.spend.is_zero());
        let mut iris = agent(&src, "Iris");
        charge_turn(&mut iris, 2_000, 220);
        assert!(iris.meta.spend.is_zero(), "the mock provider is free");
    }
}
