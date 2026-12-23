//! Usage in the store (docs/specs/usage.md §3, §5): limit windows, dollars, holds and caps for the status bar, the
//! agent header, the hold bar, the sidebar and Settings → Usage.
//!
//! * Data. [`StoreState::usage`] ([`UsageState`]) is the daemon's last [`UsageStatus`] with every
//!   `Event::UsageChanged` folded in: a report replaces its provider account's unless it is older. Holds and spend
//!   are not copied here: they ride on each agent's `AgentInfo.meta` (`hold`, `spend`), so every `AgentUpserted`
//!   keeps them current ([`StoreState::hold_of`], [`StoreState::held_agents`], [`StoreState::spend_of`]).
//! * Fetching. [`AppStore::refresh_usage_status`] asks `UsageStatus` on (re)connect and after a lag, only of a daemon
//!   that provides `usage.v1` ([`StoreState::can_usage`]). An older mlcd is never asked, the store keeps nothing for
//!   it, and every text helper answers `None` (the status bar keeps showing tokens). An answer never rolls back a
//!   report pushed while it was in flight.
//! * Words. [`StoreState::meter_text`] (status bar), [`StoreState::meter_lines`] (its tooltip, Settings),
//!   [`StoreState::hold_text`] (hold bar), [`StoreState::hold_status`] (agent header), [`StoreState::hold_label`]
//!   (dense rows) and [`StoreState::spend_text`]. Times are local ([`Zone`], [`clock_text`]) and
//!   [`StoreState::next_usage_change`] says when any of these texts changes next (countdowns tick per minute).
//! * Actions. `resume_hold` and `cancel_hold` are one-click buttons: a failure is returned and toasted.
//!   `set_spend_cap`, `set_pause_on_warning` and `refresh_usage` are quiet: the error text is only returned, for the
//!   page to show next to the control. Without `usage.v1` they send nothing and return
//!   [`mlc_client::USAGE_TOO_OLD`].

use crate::state::StoreState;
use crate::store::{AppStore, unexpected};
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::cron::CivilTime;
use mlc_protocol::usage::{
    AgentSpend, CapScope, CostSource, HoldReason, LimitStatus, MAX_AUTO_REHOLDS, SUBSCRIPTION, UsageHold, UsageMeter, UsageReport,
    UsageStatus, UsageWindow, format_usd,
};
use mlc_protocol::keys::DEFAULT_KEY;
use mlc_protocol::{AgentId, AgentInfo, Millis, ProviderId, Request, Response};
use std::collections::HashMap;

const MINUTE_MS: u64 = 60_000;
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// ───────────────────────────────── state ─────────────────────────────────

/// What the store knows about usage (see the module docs).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageState {
    /// The daemon's status: the provider reports (with `UsageChanged` folded in), the caps and the pause setting.
    /// Its `agents` list is the daemon's last answer; holds and spend are read from the agents instead.
    pub status: UsageStatus,
    /// A `UsageStatus` answer arrived from the connected daemon: caps and the pause setting are known.
    pub loaded: bool,
    /// How reset and resume times are shown: the Mac's zone, or a fixed one (tests).
    pub zone: Zone,
    /// The [`StoreState::revision`] of the last change here (holds and spend move `meta_revision`).
    pub revision: u64,
    /// `UsageChanged` events applied so far.
    events: u64,
    /// The value of `events` when each provider account was last pushed: an answer that raced a push keeps it.
    pushed: HashMap<(ProviderId, String), u64>,
}

impl StoreState {
    /// The connected mlcd keeps usage, holds and caps (`usage.v1`). False for one that sent no `BuildInfo`.
    pub fn can_usage(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::USAGE_V1)) }

    /// Real usage is known (the daemon's status was read, or it pushed a meter). The app's demo quotas must not show
    /// next to it.
    pub fn usage_known(&self) -> bool { self.can_usage() && (self.usage.loaded || !self.usage.status.providers.is_empty()) }

    fn touch_usage(&mut self) {
        self.touch();
        self.usage.revision = self.revision;
    }

    /// `Event::UsageChanged`: replace the report of its provider account (unless the one kept is newer).
    pub(crate) fn apply_usage_report(&mut self, report: UsageReport) -> bool {
        self.usage.events = self.usage.events.wrapping_add(1);
        self.usage.pushed.insert((report.provider.clone(), report.account.clone()), self.usage.events);
        let list = &mut self.usage.status.providers;
        match list.iter_mut().find(|r| r.provider == report.provider && r.account == report.account) {
            Some(r) if r.observed_ms > report.observed_ms || *r == report => return false,
            Some(r) => *r = report,
            None => list.push(report),
        }
        self.touch_usage();
        true
    }

    /// The answer to `UsageStatus` / `RefreshUsage`, asked when `seen` events had been applied. A report pushed
    /// after that is kept when it is at least as new as the answer's.
    pub(crate) fn set_usage_status(&mut self, mut status: UsageStatus, seen: u64) -> bool {
        for ((provider, account), at) in &self.usage.pushed {
            if *at <= seen {
                continue;
            }
            let Some(mine) = self.usage.status.providers.iter().find(|r| &r.provider == provider && &r.account == account) else { continue };
            match status.providers.iter_mut().find(|r| &r.provider == provider && &r.account == account) {
                Some(theirs) if theirs.observed_ms <= mine.observed_ms => *theirs = mine.clone(),
                Some(_) => {}
                None => status.providers.push(mine.clone()),
            }
        }
        let changed = !self.usage.loaded || self.usage.status != status;
        self.usage.status = status;
        self.usage.loaded = true;
        if changed {
            self.touch_usage();
        }
        changed
    }

    /// Forget everything (a daemon without `usage.v1`): nothing of an earlier daemon lingers.
    pub(crate) fn clear_usage(&mut self) -> bool {
        if !self.usage.loaded && self.usage.status == UsageStatus::default() && self.usage.pushed.is_empty() {
            return false;
        }
        self.usage = UsageState { zone: self.usage.zone, ..Default::default() };
        self.touch_usage();
        true
    }

    // ───────────────────────────── reports ─────────────────────────────

    pub fn usage_report(&self, provider: &ProviderId, account: &str) -> Option<&UsageReport> {
        self.usage.status.providers.iter().find(|r| &r.provider == provider && r.account == account)
    }

    /// The report shown for a provider: its subscription's, else the account observed last.
    pub fn report_for(&self, provider: &ProviderId) -> Option<&UsageReport> {
        let of = self.usage.status.providers.iter().filter(|r| &r.provider == provider);
        of.clone().find(|r| r.account == SUBSCRIPTION).or_else(|| of.max_by_key(|r| r.observed_ms))
    }

    /// The report of the account an agent runs on: its own key slot's when it picked one, else its provider's.
    pub fn report_for_agent(&self, agent: AgentId) -> Option<&UsageReport> {
        let a = self.agents.get(&agent)?;
        a.spec.tuning.key.as_deref().and_then(|key| self.usage_report(&a.spec.provider, key)).or_else(|| self.report_for(&a.spec.provider))
    }

    /// The window to show for a provider at `now`: the one it marks binding, else the worst, then the fullest.
    /// Windows whose reset already passed (nothing is known about them until the next turn) only when no other is.
    pub fn binding_window(&self, provider: &ProviderId, now: Millis) -> Option<&UsageWindow> {
        self.report_for(provider).and_then(|r| live_binding(&r.meter, now))
    }

    // ───────────────────────────── holds and spend ─────────────────────────────

    /// What an agent waits for, if anything (`AgentInfo.meta.hold`).
    pub fn hold_of(&self, agent: AgentId) -> Option<&UsageHold> { self.agents.get(&agent)?.meta.hold.as_ref() }

    pub fn is_held(&self, agent: AgentId) -> bool { self.hold_of(agent).is_some() }

    /// The agents that wait (for a limit's reset, the owner or a cap), longest waiting first.
    pub fn held_agents(&self) -> Vec<&AgentInfo> {
        let mut held: Vec<&AgentInfo> = self.agents.values().filter(|a| a.meta.hold.is_some()).collect();
        held.sort_by(|a, b| {
            let since = |x: &AgentInfo| x.meta.hold.as_ref().map_or(0, |h| h.since_ms);
            since(a).cmp(&since(b)).then_with(|| a.spec.name.cmp(&b.spec.name)).then_with(|| a.id.cmp(&b.id))
        });
        held
    }

    /// The limit a provider's agents wait for (the latest reset of its `LimitReached` holds), for the status bar.
    /// `account`: only holds on that login or key (another key's limit does not stop an agent).
    fn limit_hold(&self, provider: &ProviderId, account: Option<&str>) -> Option<&UsageHold> {
        self.agents
            .values()
            .filter_map(|a| a.meta.hold.as_ref())
            .filter(|h| &h.provider == provider && h.reason == HoldReason::LimitReached)
            .filter(|h| account.is_none_or(|acc| h.account == acc))
            .max_by_key(|h| (h.until_ms.unwrap_or(0), h.since_ms))
    }

    /// The provider account an agent's requests count against, as mlcd books it: the subscription, else its pinned key
    /// slot, else the provider's active one. `None` while the provider's keys are not known.
    pub fn account_of(&self, agent: AgentId) -> Option<String> {
        let a = self.agents.get(&agent)?;
        let provider = &a.spec.provider;
        if !provider.uses_api_keys() {
            return Some(SUBSCRIPTION.to_string());
        }
        if let Some(key) = a.spec.tuning.key.as_deref().filter(|k| !k.is_empty()) {
            return Some(key.to_string());
        }
        if matches!(provider, ProviderId::Custom(c) if c == "mock") {
            // The built-in mock has no key store.
            return Some(DEFAULT_KEY.to_string());
        }
        let keys = &self.provider(provider)?.keys;
        Some(keys.active_slot().map_or_else(|| DEFAULT_KEY.to_string(), |s| s.id.clone()))
    }

    /// What an agent has spent (`AgentInfo.meta.spend`).
    pub fn spend_of(&self, agent: AgentId) -> AgentSpend { self.agents.get(&agent).map(|a| a.meta.spend).unwrap_or_default() }

    /// The dollar cap an agent's own spend is held to: its own, else the default.
    pub fn cap_of(&self, agent: AgentId) -> Option<u64> { self.usage.status.caps.agent_cap(&agent) }

    /// It pays per token (an API key, or it has spent something), so dollars mean something for it.
    pub fn pays_per_token(&self, agent: AgentId) -> bool {
        self.agents.get(&agent).is_some_and(|a| a.spec.provider.uses_api_keys() || !a.meta.spend.is_zero())
    }

    /// The root of an agent's spawn tree (its swarm, for a swarm cap): the agent nobody spawned. A parent that is no
    /// longer listed still names the tree.
    pub fn swarm_root(&self, agent: AgentId) -> AgentId {
        let mut id = agent;
        for _ in 0..=self.agents.len() {
            match self.agents.get(&id).and_then(|a| a.meta.parent) {
                Some(parent) if parent != id => id = parent,
                _ => break,
            }
        }
        id
    }

    /// What a spawn tree has spent: the root and every agent under it.
    pub fn swarm_spend(&self, root: AgentId) -> AgentSpend {
        self.agents.values().filter(|a| self.swarm_root(a.id) == root).fold(AgentSpend::default(), |t, a| add(t, a.meta.spend))
    }

    /// What the agents on a provider have spent together.
    pub fn provider_spend(&self, provider: &ProviderId) -> AgentSpend {
        self.agents.values().filter(|a| &a.spec.provider == provider).fold(AgentSpend::default(), |t, a| add(t, a.meta.spend))
    }

    /// An agent's dollars: "$1.24 of $5.00 (est.)", "$1.24"; `None` for one on a subscription that spent nothing, or
    /// without `usage.v1`.
    pub fn spend_text(&self, agent: AgentId) -> Option<String> {
        if !self.can_usage() || !self.pays_per_token(agent) {
            return None;
        }
        Some(dollars(self.spend_of(agent), self.cap_of(agent)))
    }

    /// Which cap stopped an agent: (cap, spent, of its swarm), or the cap it has now when none is reached any more
    /// (it was raised: Resume continues).
    fn cap_hit(&self, agent: AgentId) -> Option<(u64, u64, bool)> {
        let spent = self.spend_of(agent).micro_usd;
        let own = self.cap_of(agent).map(|cap| (cap, spent, false));
        let root = self.swarm_root(agent);
        let swarm = self.usage.status.caps.swarms.get(&root).map(|&cap| (cap, self.swarm_spend(root).micro_usd, true));
        let reached = |hit: &(u64, u64, bool)| hit.1 >= hit.0;
        own.filter(reached).or(swarm.filter(reached)).or(own).or(swarm)
    }

    // ───────────────────────────── words ─────────────────────────────

    /// The status bar's meter for a provider (and the agent of the active chat, when there is one): held state,
    /// the binding window, dollars or the estimate. `None` without `usage.v1` or without anything to say (the app
    /// then shows tokens).
    ///
    /// "Claude · weekly 90% · resets Fri 2:00 pm", "Claude: limit reached · resumes 2:00 pm",
    /// "xAI · $1.24 of $5.00 (est.)", "mock · 3 turns in the last 5 h (estimate)".
    pub fn meter_text(&self, provider: &ProviderId, agent: Option<AgentId>, now: Millis) -> Option<String> {
        if !self.can_usage() {
            return None;
        }
        let name = payer_name(provider);
        let agent = agent.filter(|id| self.agents.get(id).is_some_and(|a| &a.spec.provider == provider));
        // The agent's own hold, else a limit its account waits for (holds are per login or key: another key's limit
        // is not this agent's). Without an agent, any of the provider's.
        let account = agent.and_then(|id| self.account_of(id));
        let own = agent.and_then(|id| self.hold_of(id));
        let shared = match (agent, account.as_deref()) {
            (None, _) => self.limit_hold(provider, None),
            (Some(_), Some(account)) => self.limit_hold(provider, Some(account)),
            // The agent's account is not known yet (the keys are loading): its report decides.
            (Some(id), None) => self.report_for_agent(id).and_then(|r| self.limit_hold(provider, Some(&r.account))),
        };
        if let Some(h) = own.or(shared) {
            return Some(format!("{name}: {}", self.held_phrase(h, agent, now)));
        }
        let report = match agent {
            Some(id) => self.report_for_agent(id),
            None => self.report_for(provider),
        };
        if let Some(r) = report {
            let rejected = r.meter.windows().iter().filter(|w| w.status.is_rejected() && !is_stale(w, now)).filter_map(|w| w.resets_at_ms).max();
            if rejected.is_some() || r.meter.windows().iter().any(|w| w.status.is_rejected() && w.resets_at_ms.is_none()) {
                return Some(match rejected {
                    Some(t) => format!("{name}: limit reached · resets {}", clock_text(t, now, self.usage.zone)),
                    None => format!("{name}: limit reached"),
                });
            }
            if let Some(w) = live_binding(&r.meter, now) {
                return Some(format!("{name} · {}", self.window_text(w, now)));
            }
        }
        let metered = report.is_some_and(|r| matches!(r.meter, UsageMeter::Metered { .. }));
        if let Some(id) = agent
            && self.pays_per_token(id)
        {
            let spend = self.spend_of(id);
            let cap = self.cap_of(id);
            if spend.micro_usd > 0 || (metered && cap.is_some()) {
                return Some(format!("{name} · {}", dollars(spend, cap)));
            }
        }
        match report.map(|r| &r.meter) {
            Some(UsageMeter::Metered { credits_left_micro_usd: Some(left), credit_limit_micro_usd, .. }) => Some(match credit_limit_micro_usd {
                Some(limit) => format!("{name} · {} of {} credits left", format_usd(*left), format_usd(*limit)),
                None => format!("{name} · {} credits left", format_usd(*left)),
            }),
            Some(UsageMeter::Metered { .. }) => {
                let spent = self.provider_spend(provider);
                (spent.micro_usd > 0).then(|| format!("{name} · {} spent{}", format_usd(spent.micro_usd), if spent.estimated { " (est.)" } else { "" }))
            }
            Some(UsageMeter::Unknown { turns_5h, .. }) => Some(format!("{name} · {}", turns_text(*turns_5h))),
            _ => None,
        }
    }

    /// One window after the provider's name in the status bar: "weekly 90% · resets Fri 2:00 pm", "5-hour ok ·
    /// resets 2:00 pm" (no number given), "5-hour reset at 2:00 pm" (it passed; nothing is known since).
    pub fn window_text(&self, w: &UsageWindow, now: Millis) -> String {
        let zone = self.usage.zone;
        if let Some(t) = w.resets_at_ms.filter(|_| is_stale(w, now)) {
            return format!("{} reset at {}", w.label, clock_text(t, now, zone));
        }
        let level = match (w.used_pct, w.status) {
            (Some(p), status) => format!("{} {}", w.label, pct_text(p, status)),
            (None, LimitStatus::Unknown) => w.label.clone(),
            (None, LimitStatus::Allowed) => format!("{} ok", w.label),
            (None, status) => format!("{} {}", w.label, status.label()),
        };
        match w.resets_at_ms {
            Some(t) => format!("{level} · resets {}", clock_text(t, now, zone)),
            None => level,
        }
    }

    /// Every meter of a provider, one line each, for a tooltip or Settings → Usage: windows with their use and
    /// reset, tokens and dollars, credits, the estimate, and when it was seen.
    pub fn meter_lines(&self, provider: &ProviderId, now: Millis) -> Vec<String> {
        if !self.can_usage() {
            return Vec::new();
        }
        let zone = self.usage.zone;
        let reports: Vec<&UsageReport> = self.usage.status.providers.iter().filter(|r| &r.provider == provider).collect();
        let several = reports.len() > 1;
        let mut lines = Vec::new();
        for r in reports {
            let account = if several { format!("{}: ", if r.account == SUBSCRIPTION { "subscription" } else { r.account.as_str() }) } else { String::new() };
            match &r.meter {
                UsageMeter::Windows { windows } => {
                    for w in windows {
                        lines.push(format!("{account}{}", window_line(w, now, zone)));
                    }
                }
                UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd } => {
                    let mut tokens = format!("{account}{} tokens in · {} out", group(*input_tokens), group(*output_tokens));
                    if *cached_tokens > 0 {
                        tokens.push_str(&format!(" · {} cached", group(*cached_tokens)));
                    }
                    lines.push(tokens);
                    if let Some(spent) = spent_micro_usd {
                        let how = match cost_source {
                            CostSource::Provider => " (the provider's figure)",
                            CostSource::Estimate => " (estimate from list prices)",
                            CostSource::None => "",
                        };
                        lines.push(format!("{account}{} spent{how}", format_usd(*spent)));
                    }
                    match (credits_left_micro_usd, credit_limit_micro_usd) {
                        (Some(left), Some(limit)) => lines.push(format!("{account}{} of {} credits left", format_usd(*left), format_usd(*limit))),
                        (Some(left), None) => lines.push(format!("{account}{} credits left", format_usd(*left))),
                        _ => {}
                    }
                }
                UsageMeter::Unknown { turns_5h, note } => {
                    lines.push(format!("{account}{}", turns_text(*turns_5h)));
                    if let Some(note) = note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                        lines.push(format!("{account}{note}"));
                    }
                }
            }
            lines.push(format!("{account}Updated {}", clock_text(r.observed_ms, now, zone)));
        }
        lines
    }

    /// The hold bar above the composer: "Waiting for Claude's 5-hour limit · resumes at 2:00 pm (in 1 h 12 m) ·
    /// 2 messages queued", "Stopped at its $5.00 cap ($5.03 spent)", "Paused at 90% of Claude's weekly limit ·
    /// resumes Fri 2:00 pm (in 2 d 3 h)". `None` while the agent does not wait. A `SpendCap` hold offers
    /// Raise cap… and Cancel, the others Resume now and Cancel.
    pub fn hold_text(&self, agent: AgentId, now: Millis) -> Option<String> {
        if !self.can_usage() {
            return None;
        }
        let h = self.hold_of(agent)?;
        let mut text = match h.reason {
            HoldReason::LimitReached => format!("Waiting for {}{}", self.window_words(h), self.resume_detail(h, now, true)),
            HoldReason::PauseOnWarning => format!("Paused {}{}", self.pause_words(h), self.resume_detail(h, now, true)),
            HoldReason::SpendCap => match self.cap_hit(agent) {
                Some((cap, spent, swarm)) if spent >= cap => {
                    format!("Stopped at its {}{} cap ({} spent)", if swarm { "swarm's " } else { "" }, format_usd(cap), format_usd(spent))
                }
                Some((cap, spent, _)) => format!("Stopped at its dollar cap ({} spent) · the cap is now {}: Resume now to continue", format_usd(spent), format_usd(cap)),
                None => note_or(h, "Stopped at its dollar cap"),
            },
            HoldReason::Other => format!("{}{}", note_or(h, "Waiting"), self.resume_detail(h, now, true)),
        };
        match h.queued.len() {
            0 => {}
            1 => text.push_str(" · 1 message queued"),
            n => text.push_str(&format!(" · {n} messages queued")),
        }
        Some(text)
    }

    /// The agent header's status after its name: "waiting for Claude's 5-hour limit · resumes at 2:00 pm",
    /// "stopped at its $5.00 cap", "paused near Claude's weekly limit · resumes Fri 2:00 pm".
    pub fn hold_status(&self, agent: AgentId, now: Millis) -> Option<String> {
        if !self.can_usage() {
            return None;
        }
        let h = self.hold_of(agent)?;
        Some(match h.reason {
            HoldReason::LimitReached => format!("waiting for {}{}", self.window_words(h), self.resume_detail(h, now, false)),
            HoldReason::PauseOnWarning => format!("paused near {}{}", self.window_words(h), self.resume_detail(h, now, false)),
            HoldReason::SpendCap => match self.cap_hit(agent) {
                Some((cap, spent, swarm)) if spent >= cap => format!("stopped at its {}{} cap", if swarm { "swarm's " } else { "" }, format_usd(cap)),
                _ => "stopped at its dollar cap".into(),
            },
            HoldReason::Other => format!("waiting{}", self.resume_detail(h, now, false)),
        })
    }

    /// A short state for dense rows: "waiting until 2:00 pm", "waiting until Fri 2:00 pm", "resuming",
    /// "waiting for you", "stopped at its cap", "paused until 2:00 pm".
    pub fn hold_label(&self, agent: AgentId, now: Millis) -> Option<String> {
        if !self.can_usage() {
            return None;
        }
        let h = self.hold_of(agent)?;
        if h.reason == HoldReason::SpendCap {
            return Some("stopped at its cap".into());
        }
        let verb = if h.reason == HoldReason::PauseOnWarning { "paused" } else { "waiting" };
        Some(match (h.until_ms, h.auto_resumes()) {
            (Some(t), true) if t > now => format!("{verb} until {}", clock_text(t, now, self.usage.zone)),
            (Some(_), true) => "resuming".into(),
            _ => "waiting for you".into(),
        })
    }

    /// When the next of these texts changes after `now` (a countdown's minute, a reset passing, midnight turning
    /// "Fri 2:00 pm" into "2:00 pm" or "11:00 am" into "Tue 11:00 am"); `None` when nothing will by itself. The app
    /// re-renders then.
    pub fn next_usage_change(&self, now: Millis) -> Option<Millis> {
        if !self.can_usage() {
            return None;
        }
        let mut next: Option<Millis> = None;
        let mut at = |t: Millis| {
            if t > now {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        };
        // Any time shown names its day relative to today.
        let mut dated = !self.usage.status.providers.is_empty();
        for h in self.agents.values().filter_map(|a| a.meta.hold.as_ref()) {
            if let Some(until) = h.until_ms {
                dated = true;
                if until > now {
                    // The countdown shows whole minutes, rounded up.
                    at(now + (until - now - 1) % MINUTE_MS + 1);
                }
            }
        }
        for t in self.usage.status.providers.iter().flat_map(|r| r.meter.windows()).filter_map(|w| w.resets_at_ms) {
            at(t);
        }
        if dated {
            at(next_midnight(now, self.usage.zone));
        }
        next
    }

    // ── pieces of the hold texts ──

    /// "Claude's 5-hour limit": the hold's window, else the provider's rejected (or binding) window; else
    /// "Claude's limit".
    fn window_words(&self, h: &UsageHold) -> String {
        let who = possessive(&payer_name(&h.provider));
        let label = h.window.clone().filter(|w| !w.trim().is_empty()).or_else(|| {
            let r = self.usage_report(&h.provider, &h.account).or_else(|| self.report_for(&h.provider))?;
            r.meter.windows().iter().find(|w| w.status.is_rejected()).or_else(|| r.meter.binding_window()).map(|w| w.label.clone())
        });
        match label {
            Some(l) => format!("{who} {l} limit"),
            None => format!("{who} limit"),
        }
    }

    /// "at 90% of Claude's weekly limit" (the window's use, else the threshold), else "near Claude's weekly limit".
    fn pause_words(&self, h: &UsageHold) -> String {
        let window = self.usage_report(&h.provider, &h.account).or_else(|| self.report_for(&h.provider)).and_then(|r| {
            r.meter.windows().iter().find(|w| h.window.as_deref().is_some_and(|l| l == w.label || l == w.id)).or_else(|| r.meter.binding_window())
        });
        let pct = window.and_then(|w| w.used_pct).map(|p| p.round() as u32).or(self.usage.status.pause_at_pct.map(u32::from));
        match pct {
            Some(p) => format!("at {p}% of {}", self.window_words(h)),
            None => format!("near {}", self.window_words(h)),
        }
    }

    /// " · resumes at 2:00 pm (in 1 h 12 m)" (`countdown`) or " · resumes at 2:00 pm", " · resuming now",
    /// " · waiting for you…", " · no reset time…".
    fn resume_detail(&self, h: &UsageHold, now: Millis, countdown: bool) -> String {
        match (h.until_ms, h.auto_resumes()) {
            (Some(t), true) if t > now => {
                let when = resumes_at(t, now, self.usage.zone);
                if countdown { format!(" · {when} ({})", countdown_text(t, now)) } else { format!(" · {when}") }
            }
            (Some(_), true) => " · resuming now".into(),
            (Some(_), false) if countdown => format!(" · still refused after {MAX_AUTO_REHOLDS} tries: Resume now to try again"),
            (Some(_), false) => " · waiting for you".into(),
            (None, _) if countdown && h.reason != HoldReason::Other => " · no reset time given: Resume now to try again".into(),
            (None, _) => String::new(),
        }
    }

    /// After "Claude: " in the status bar.
    fn held_phrase(&self, h: &UsageHold, agent: Option<AgentId>, now: Millis) -> String {
        let tail = match (h.until_ms, h.auto_resumes()) {
            (Some(t), true) if t > now => format!(" · resumes {}", clock_text(t, now, self.usage.zone)),
            (Some(_), true) => " · resuming now".into(),
            (Some(_), false) => " · waiting for you".into(),
            (None, _) => String::new(),
        };
        match h.reason {
            HoldReason::LimitReached => format!("limit reached{tail}"),
            HoldReason::PauseOnWarning => format!("paused near the limit{tail}"),
            HoldReason::Other => format!("waiting{tail}"),
            HoldReason::SpendCap => match agent.and_then(|id| self.cap_hit(id)) {
                Some((cap, spent, swarm)) if spent >= cap => format!("stopped at its {}{} cap", if swarm { "swarm's " } else { "" }, format_usd(cap)),
                _ => "stopped at its dollar cap".into(),
            },
        }
    }
}

// ───────────────────────────────── helpers ─────────────────────────────────

fn add(total: AgentSpend, s: AgentSpend) -> AgentSpend {
    AgentSpend { micro_usd: total.micro_usd.saturating_add(s.micro_usd), estimated: total.estimated || s.estimated, turns: total.turns.saturating_add(s.turns) }
}

fn dollars(spend: AgentSpend, cap: Option<u64>) -> String {
    let mut text = format_usd(spend.micro_usd);
    if let Some(cap) = cap {
        text = format!("{text} of {}", format_usd(cap));
    }
    if spend.estimated {
        text.push_str(" (est.)");
    }
    text
}

fn note_or(h: &UsageHold, fallback: &str) -> String {
    h.note.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or(fallback).to_string()
}

fn turns_text(turns: u32) -> String {
    match turns {
        1 => "1 turn in the last 5 h (estimate)".into(),
        n => format!("{n} turns in the last 5 h (estimate)"),
    }
}

/// "42%"; never "100%" for a window that is not at its limit.
fn pct_text(pct: f32, status: LimitStatus) -> String {
    let shown = pct.clamp(0.0, 100.0).round() as u32;
    let shown = if shown >= 100 && !status.is_rejected() { 99 } else { shown };
    format!("{shown}%")
}

/// Its reset passed: nothing is known about it until the next turn.
fn is_stale(w: &UsageWindow, now: Millis) -> bool { w.resets_at_ms.is_some_and(|t| t <= now) }

/// The window the provider marks binding, else the worst status, then the fullest, then the first.
fn pick<'a, I>(windows: I) -> Option<&'a UsageWindow>
where
    I: DoubleEndedIterator<Item = &'a UsageWindow> + Clone,
{
    windows.clone().find(|w| w.binding).or_else(|| {
        // Reversed: of equal windows `max_by` keeps the last, which is then the first one.
        windows.rev().max_by(|a, b| a.status.severity().cmp(&b.status.severity()).then(a.used_pct.unwrap_or(-1.0).total_cmp(&b.used_pct.unwrap_or(-1.0))))
    })
}

fn live_binding(meter: &UsageMeter, now: Millis) -> Option<&UsageWindow> {
    let all = meter.windows();
    pick(all.iter().filter(move |w| !is_stale(w, now))).or_else(|| pick(all.iter()))
}

/// "5-hour: 42% used · resets 2:00 pm", "weekly: 90% used, near the limit · resets Fri 2:00 pm",
/// "5-hour: limit reached · resets 2:00 pm", "5-hour: reset at 2:00 pm, nothing known since".
fn window_line(w: &UsageWindow, now: Millis, zone: Zone) -> String {
    if let Some(t) = w.resets_at_ms.filter(|_| is_stale(w, now)) {
        return format!("{}: reset at {}, nothing known since", w.label, clock_text(t, now, zone));
    }
    let level = match (w.used_pct, w.status) {
        (_, LimitStatus::Rejected) => "limit reached".to_string(),
        (Some(p), LimitStatus::Warning) => format!("{} used, near the limit", pct_text(p, w.status)),
        (Some(p), _) => format!("{} used", pct_text(p, w.status)),
        (None, status) => status.label().to_string(),
    };
    match w.resets_at_ms {
        Some(t) => format!("{}: {level} · resets {}", w.label, clock_text(t, now, zone)),
        None => format!("{}: {level}", w.label),
    }
}

/// 1234567 → "1,234,567".
fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Who a person pays for a provider, in usage words: "Claude" (Claude Code), "ChatGPT" (the ChatGPT sign-in), else
/// the provider's own name ("xAI", "OpenRouter").
pub fn payer_name(provider: &ProviderId) -> String {
    match provider {
        ProviderId::ClaudeCode => "Claude".into(),
        ProviderId::OpenAi => "ChatGPT".into(),
        other => other.display_name(),
    }
}

/// "Claude's", "Fireworks'".
pub(crate) fn possessive(name: &str) -> String { if name.ends_with('s') { format!("{name}'") } else { format!("{name}'s") } }

// ───────────────────────────────── time ─────────────────────────────────

/// How reset and resume times are shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Zone {
    /// The Mac's time zone (UTC when it cannot be read).
    #[default]
    Local,
    /// A fixed offset east of UTC, in seconds (tests).
    Fixed(i32),
}

impl Zone {
    /// Seconds east of UTC at `at` (daylight saving time included).
    pub fn offset_secs(self, at: Millis) -> i64 {
        match self {
            Zone::Fixed(secs) => i64::from(secs),
            Zone::Local => local_offset_secs(at).unwrap_or(0),
        }
    }
}

fn unix_secs(at: Millis) -> i64 { i64::try_from(at / 1000).unwrap_or(i64::MAX / 2) }

fn local_day(at: Millis, offset: i64) -> i64 { unix_secs(at).saturating_add(offset).div_euclid(86_400) }

/// A time for people: "2:00 pm" today, "Fri 2:00 pm" within six days of today, else "Dec 26, 2:00 pm".
pub fn clock_text(at: Millis, now: Millis, zone: Zone) -> String {
    let offset = zone.offset_secs(at);
    let t = CivilTime::from_unix(unix_secs(at), offset);
    let (hour, half) = match t.hour {
        0 => (12, "am"),
        h @ 1..=11 => (h, "am"),
        12 => (12, "pm"),
        h => (h - 12, "pm"),
    };
    let time = format!("{hour}:{:02} {half}", t.minute);
    match local_day(at, offset) - local_day(now, zone.offset_secs(now)) {
        0 => time,
        -6..=6 => format!("{} {time}", WEEKDAYS[t.weekday as usize % 7]),
        _ => format!("{} {}, {time}", MONTHS[(t.month as usize + 11) % 12], t.day),
    }
}

/// "resumes at 2:00 pm" today, "resumes Fri 2:00 pm" on another day.
pub(crate) fn resumes_at(at: Millis, now: Millis, zone: Zone) -> String {
    let clock = clock_text(at, now, zone);
    if local_day(at, zone.offset_secs(at)) == local_day(now, zone.offset_secs(now)) { format!("resumes at {clock}") } else { format!("resumes {clock}") }
}

/// The time left until `until`, rounded up to the minute: "in 1 h 12 m", "in 45 m", "in 2 h", "in 2 d 3 h";
/// "now" once it has passed.
pub fn countdown_text(until: Millis, now: Millis) -> String {
    if until <= now {
        return "now".into();
    }
    let minutes = (until - now).div_ceil(MINUTE_MS);
    match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (0, 0, m) => format!("in {m} m"),
        (0, h, 0) => format!("in {h} h"),
        (0, h, m) => format!("in {h} h {m} m"),
        (d, 0, _) => format!("in {d} d"),
        (d, h, _) => format!("in {d} d {h} h"),
    }
}

/// The next local midnight after `now`.
fn next_midnight(now: Millis, zone: Zone) -> Millis {
    let offset = zone.offset_secs(now);
    let next_day_secs = (local_day(now, offset) + 1) * 86_400 - offset;
    u64::try_from(next_day_secs).map_or(now + 1, |s| s.saturating_mul(1000).max(now + 1))
}

/// The local zone's offset at `at`, from `localtime_r` (this crate has no libc dependency: the two fields read are
/// declared here, with room to spare after them).
#[cfg(all(unix, target_pointer_width = "64"))]
fn local_offset_secs(at: Millis) -> Option<i64> {
    use std::ffi::{c_char, c_int, c_long};

    #[repr(C)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
        /// Room for a C library whose `struct tm` is longer.
        _spare: [u64; 8],
    }

    unsafe extern "C" {
        fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    }

    let secs = unix_secs(at);
    // SAFETY: `Tm` is plain data (integers and a pointer that is never read), so all zeroes is a valid value.
    let mut tm: Tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; `localtime_r` only writes the `struct tm` it is given, which
    // `Tm` covers (the fields of macOS and glibc, then spare room).
    let ok = unsafe { !localtime_r(&secs, &mut tm).is_null() };
    ok.then_some(tm.tm_gmtoff)
}

/// The local zone's offset at `at` (summer time included).
#[cfg(not(all(unix, target_pointer_width = "64")))]
fn local_offset_secs(at: Millis) -> Option<i64> {
    use mlc_protocol::when::jiff::{Timestamp, tz::TimeZone};
    let at = Timestamp::from_second(unix_secs(at)).ok()?;
    Some(i64::from(TimeZone::system().to_offset(at).seconds()))
}

// ───────────────────────────────── actions ─────────────────────────────────

/// A refusal for people: without its `Code: ` prefix (`RpcError`'s display).
fn plain(error: &str) -> String {
    const CODES: [&str; 7] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "PermissionDenied: ", "Unavailable: ", "Internal: "];
    CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error).to_string()
}

fn too_old() -> String { mlc_client::USAGE_TOO_OLD.to_string() }

impl AppStore {
    /// Send one usage request. An answer with a status is applied (never over a report pushed meanwhile); `Ok`
    /// runs `on_ok`. A failure is returned as text for people; `report` also toasts it. Without `usage.v1` nothing
    /// is sent.
    fn usage_call(
        &mut self,
        request: Request,
        report: bool,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut StoreState) + 'static,
    ) -> Task<Result<(), String>> {
        if !self.state.can_usage() {
            return Task::ready(Err(too_old()));
        }
        let seen = self.state.usage.events;
        let fut = self.source.call(request);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(|r| match r {
                Response::Usage(status) => Ok(Some(status)),
                Response::Ok => Ok(None),
                other => Err(unexpected(other)),
            });
            let out = res.as_ref().map(|_| ()).map_err(|e| plain(e));
            let _ = this.update(cx, |store, cx| {
                let before = store.state.revision;
                match res {
                    Ok(status) => {
                        if let Some(status) = status {
                            store.state.set_usage_status(status, seen);
                        }
                        on_ok(&mut store.state);
                    }
                    Err(e) if report => store.report_error(plain(&e), cx),
                    Err(e) => tracing::debug!("mlc-ui-state: usage: {e}"),
                }
                if store.state.revision != before {
                    cx.notify();
                }
            });
            out
        })
    }

    /// Fetch the daemon's usage status (on connect, after a lag). Quiet. A daemon without `usage.v1` is not asked:
    /// whatever an earlier daemon said is dropped and the answer is `Ok`.
    pub fn refresh_usage_status(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.can_usage() {
            if self.state.clear_usage() {
                cx.notify();
            }
            return Task::ready(Ok(()));
        }
        self.usage_call(Request::UsageStatus { agent: None }, false, cx, |_| {})
    }

    /// Ask the providers for fresh numbers where they can be asked (OpenRouter's credits); `None` for all. Quiet.
    pub fn refresh_usage(&mut self, provider: Option<ProviderId>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.usage_call(Request::RefreshUsage { provider }, false, cx, |_| {})
    }

    /// Resume now: an agent's hold, or every hold on a provider account (`agent: None`). The agent's
    /// `AgentUpserted` brings the change; a provider that still refuses holds it again.
    pub fn resume_hold(&mut self, agent: Option<AgentId>, provider: Option<ProviderId>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.usage_call(Request::ResumeHold { agent, provider }, true, cx, |_| {})
    }

    /// Cancel a hold without continuing: queued messages stay posted but are not delivered.
    pub fn cancel_hold(&mut self, agent: Option<AgentId>, provider: Option<ProviderId>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.usage_call(Request::CancelHold { agent, provider }, true, cx, |_| {})
    }

    /// Set (`Some`) or clear (`None`) a dollar cap. Quiet: the refusal is returned for the editor to show. Raising
    /// the cap of a stopped agent does not resume it (Resume now does).
    pub fn set_spend_cap(&mut self, scope: CapScope, micro_usd: Option<u64>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.usage_call(Request::SetSpendCap { scope, micro_usd }, false, cx, move |s| {
            if s.usage.status.caps.get(&scope) != micro_usd {
                s.usage.status.caps.set(&scope, micro_usd);
                s.touch_usage();
            }
        })
    }

    /// Pause subscription agents when a window reaches its warning (`at_pct: None`) or this percentage (1..=100).
    /// Quiet.
    pub fn set_pause_on_warning(&mut self, on: bool, at_pct: Option<u8>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if at_pct.is_some_and(|p| !(1..=100).contains(&p)) {
            return Task::ready(Err("Pick a percentage from 1 to 100.".into()));
        }
        self.usage_call(Request::SetPauseOnWarning { on, at_pct }, false, cx, move |s| {
            let status = &mut s.usage.status;
            if status.pause_on_warning != on || status.pause_at_pct != at_pct {
                status.pause_on_warning = on;
                status.pause_at_pct = at_pct;
                s.touch_usage();
            }
        })
    }
}
