//! Usage that matches how the owner pays (docs/specs/usage.md §3).
//!
//! * Subscriptions (Claude Code through the `claude` CLI, the ChatGPT sign-in) report **windows**: "5-hour 42%,
//!   resets 2:00 pm" ([`UsageMeter::Windows`]).
//! * API keys report tokens and dollars ([`UsageMeter::Metered`]).
//! * Without either, an honest estimate: turns in the last 5 hours ([`UsageMeter::Unknown`]).
//!
//! A provider that says "limit reached, resets at T" puts the agent on a [`UsageHold`] (Waiting until T, not an
//! error); a dollar cap ([`SpendCaps`]) does the same without a T. Holds and spend ride on
//! [`crate::tuning::AgentMeta`], so every `AgentUpserted` carries them and older clients are unaffected.
//!
//! Money is micro-dollars (`u64`) everywhere: [`format_usd`] and [`parse_usd`] are the only conversions. Percentages
//! are normalised to 0..=100 in [`pct_from_fraction`] and [`pct_from_percent`] only.

use crate::ids::{AgentId, MessageId};
use crate::model::ProviderId;
use crate::Millis;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ───────────────────────────────── constants ──────────────────────────────────

/// The account of a subscription login (Claude Code, ChatGPT sign-in); API-key accounts use the key slot's id.
pub const SUBSCRIPTION: &str = "subscription";
/// A rate-limit hint longer than this is a limit to wait out (a hold), not a retry (docs/specs/usage.md §4).
pub const HOLD_AFTER_MS: u64 = 120_000;
/// Holds resume this long after the provider's reset time.
pub const RESUME_SLACK_MS: u64 = 60_000;
/// Agents resuming at the same reset start this far apart.
pub const RESUME_STAGGER_MS: u64 = 2_000;
/// The hold timer looks at the wall clock at least this often (monotonic time stops while the Mac sleeps).
pub const CLOCK_POLL_MS: u64 = 30_000;
/// After this many automatic re-holds an agent waits for the owner.
pub const MAX_AUTO_REHOLDS: u8 = 3;
/// At most this many messages wait on one hold ([`UsageHold::queued`]).
pub const MAX_QUEUED: usize = 64;
/// The span of [`UsageMeter::Unknown::turns_5h`].
pub const TURNS_WINDOW_MS: u64 = 5 * 60 * 60 * 1000;
/// Posted when a hold ends by itself.
pub const RESUMED_NOTICE: &str = "The limit reset; continuing.";
/// What the room is told when the owner resumes.
pub const RESUMED_BY_OWNER_NOTICE: &str = "Resumed; continuing.";
/// What the room is told when an agent that was offline at its hold's end comes online and continues.
pub const CONTINUED_ONLINE_NOTICE: &str = "Back online; continuing where the limit stopped it.";
/// What an agent whose turn a restart of mlcd cut short is told when it is back.
pub const CUT_SHORT_NOTICE: &str = "Malachite restarted while you were working, so your last turn was cut short. \
Continue where you stopped; do not repeat finished steps. A command that was waiting for the owner's approval was \
cancelled: ask again if you still need it.";

/// The answer of an image agent that is told to go on when its last request has its picture.
pub const NOTHING_LEFT_ANSWER: &str = "_(Nothing is left to go on with: the last request has its answer. Ask again if something is missing.)_";

/// Does this system message tell an agent to go on with the request it was working on?
pub fn is_continue_notice(text: &str) -> bool {
    [RESUMED_NOTICE, RESUMED_BY_OWNER_NOTICE, CONTINUED_ONLINE_NOTICE, CUT_SHORT_NOTICE].iter().any(|n| text.starts_with(n))
}

// ──────────────────────────────────── windows ─────────────────────────────────

/// What a provider says about one limit window. Newer or unreadable values read as `Unknown`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus {
    Allowed,
    /// Near the limit.
    Warning,
    /// The limit is reached: new work waits for the reset.
    Rejected,
    #[default]
    #[serde(other)]
    Unknown,
}

impl LimitStatus {
    /// Read a provider's own word for it, leniently: `allowed`, `allowed_warning` / `warning`, `rejected` /
    /// `blocked` / `limited` / `exceeded`; anything else is `Unknown`.
    pub fn from_provider(s: &str) -> LimitStatus {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "allowed" | "ok" => LimitStatus::Allowed,
            "allowed_warning" | "warning" | "warn" => LimitStatus::Warning,
            "rejected" | "blocked" | "limited" | "exceeded" | "limit_reached" => LimitStatus::Rejected,
            _ => LimitStatus::Unknown,
        }
    }

    pub fn is_rejected(self) -> bool { matches!(self, LimitStatus::Rejected) }

    /// How bad it is, for picking the window to show: Rejected 3, Warning 2, Allowed 1, Unknown 0.
    pub fn severity(self) -> u8 {
        match self {
            LimitStatus::Rejected => 3,
            LimitStatus::Warning => 2,
            LimitStatus::Allowed => 1,
            LimitStatus::Unknown => 0,
        }
    }

    /// In words for a person: "ok", "near the limit", "limit reached", "unknown".
    pub fn label(self) -> &'static str {
        match self {
            LimitStatus::Allowed => "ok",
            LimitStatus::Warning => "near the limit",
            LimitStatus::Rejected => "limit reached",
            LimitStatus::Unknown => "unknown",
        }
    }
}

/// One limit window of a subscription ("5-hour", "weekly").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// `five_hour`, `seven_day`, `seven_day_opus`, `primary`, `secondary`, ...
    pub id: String,
    /// "5-hour", "weekly" ([`window_label`]).
    pub label: String,
    /// 0..=100, set only through [`pct_from_fraction`] or [`pct_from_percent`]. `None`: the provider gave no number.
    #[serde(default)]
    pub used_pct: Option<f32>,
    #[serde(default)]
    pub status: LimitStatus,
    #[serde(default)]
    pub resets_at_ms: Option<u64>,
    #[serde(default)]
    pub window_minutes: Option<u32>,
    /// The window the provider says is the limiting one.
    #[serde(default)]
    pub binding: bool,
}

impl UsageWindow {
    /// A window with its label from [`window_label`] and nothing else known yet.
    pub fn new(id: impl Into<String>, status: LimitStatus) -> Self {
        let id = id.into();
        UsageWindow { label: window_label(&id, None), id, used_pct: None, status, resets_at_ms: None, window_minutes: None, binding: false }
    }
}

/// The label of a window for a person, from its id or its length: `five_hour` or 300 minutes is "5-hour",
/// `seven_day` or 10080 minutes is "weekly", `seven_day_opus` is "weekly (Opus)". Anything else is named from its
/// length ("90-minute", "2-hour", "3-day"), else from its id (`primary` → "primary").
pub fn window_label(id: &str, minutes: Option<u32>) -> String {
    let known = match id {
        "five_hour" | "5h" => Some("5-hour"),
        "seven_day" | "weekly" | "7d" => Some("weekly"),
        "seven_day_opus" => Some("weekly (Opus)"),
        "seven_day_sonnet" => Some("weekly (Sonnet)"),
        "daily" | "one_day" => Some("daily"),
        "monthly" => Some("monthly"),
        _ => None,
    };
    if let Some(k) = known {
        return k.to_string();
    }
    match minutes {
        Some(300) => "5-hour".into(),
        Some(1440) => "daily".into(),
        Some(10080) => "weekly".into(),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}-day", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}-hour", m / 60),
        Some(m) if m > 0 => format!("{m}-minute"),
        _ if id.trim().is_empty() => "limit".into(),
        _ => id.replace('_', " "),
    }
}

/// A used share given as a fraction (Claude's `utilization`, 0..1) as a percentage, clamped to 0..=100. `None` for
/// NaN or infinity.
pub fn pct_from_fraction(fraction: f64) -> Option<f32> { pct_from_percent(fraction * 100.0) }

/// A used share given as a percentage (ChatGPT's `used_percent`, 0..100), clamped to 0..=100. `None` for NaN or
/// infinity.
pub fn pct_from_percent(percent: f64) -> Option<f32> { percent.is_finite().then(|| percent.clamp(0.0, 100.0) as f32) }

// ───────────────────────────────────── meters ─────────────────────────────────

/// Where a dollar figure came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    /// The provider reported it (OpenRouter `usage.cost`).
    Provider,
    /// Catalog price × tokens.
    Estimate,
    /// No dollars (a subscription, or a model without a price).
    #[default]
    #[serde(other)]
    None,
}

/// What one turn (or one refresh) says about an account's usage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageMeter {
    /// An API key: tokens and dollars.
    Metered {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        cached_tokens: u64,
        #[serde(default)]
        spent_micro_usd: Option<u64>,
        #[serde(default)]
        cost_source: CostSource,
        /// Credits left on the key (OpenRouter `/key`).
        #[serde(default)]
        credits_left_micro_usd: Option<u64>,
        #[serde(default)]
        credit_limit_micro_usd: Option<u64>,
    },
    /// A subscription: its limit windows.
    Windows {
        #[serde(default)]
        windows: Vec<UsageWindow>,
    },
    /// Nothing reported: turns in the last 5 hours, an estimate.
    Unknown {
        #[serde(default)]
        turns_5h: u32,
        #[serde(default)]
        note: Option<String>,
    },
}

impl UsageMeter {
    /// The windows of a [`UsageMeter::Windows`] (empty for the others).
    pub fn windows(&self) -> &[UsageWindow] {
        match self {
            UsageMeter::Windows { windows } => windows,
            _ => &[],
        }
    }

    /// A window is at its limit.
    pub fn is_rejected(&self) -> bool { self.windows().iter().any(|w| w.status.is_rejected()) }

    /// The window to show: the one the provider marks binding, else the worst status, then the fullest.
    pub fn binding_window(&self) -> Option<&UsageWindow> {
        let windows = self.windows();
        windows.iter().find(|w| w.binding).or_else(|| {
            // Reversed: of equal windows `max_by` keeps the last, which is then the first one.
            windows.iter().rev().max_by(|a, b| {
                a.status.severity().cmp(&b.status.severity()).then(a.used_pct.unwrap_or(-1.0).total_cmp(&b.used_pct.unwrap_or(-1.0)))
            })
        })
    }

    /// The reset time of the window that is at its limit (the latest, when several are).
    pub fn rejected_until_ms(&self) -> Option<u64> {
        self.windows().iter().filter(|w| w.status.is_rejected()).filter_map(|w| w.resets_at_ms).max()
    }
}

/// How a meter was obtained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterSource {
    /// An event in a turn's stream (Claude's `rate_limit_event`, OpenRouter's final `usage`).
    Stream,
    /// Response headers (ChatGPT's `x-codex-*`).
    Headers,
    /// An endpoint asked on refresh (OpenRouter `/key`).
    Endpoint,
    /// Counted by Malachite.
    Estimate,
}

/// The latest meter of one provider account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub provider: ProviderId,
    /// [`SUBSCRIPTION`] or the key slot's id.
    pub account: String,
    pub meter: UsageMeter,
    pub source: MeterSource,
    pub observed_ms: Millis,
}

// ───────────────────────────────── spend and holds ────────────────────────────

/// What an agent has spent (no floats: [`crate::tuning::AgentMeta`] derives `Eq`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentSpend {
    #[serde(default)]
    pub micro_usd: u64,
    /// Part of it is catalog price × tokens, not what the provider charged.
    #[serde(default)]
    pub estimated: bool,
    /// Turns counted.
    #[serde(default)]
    pub turns: u32,
}

impl AgentSpend {
    /// Nothing recorded (it is then left out of `AgentMeta`'s JSON).
    pub fn is_zero(&self) -> bool { self.micro_usd == 0 && self.turns == 0 && !self.estimated }

    /// "$1.24", or "$1.24 (est.)" when part of it is estimated.
    pub fn label(&self) -> String {
        if self.estimated { format!("{} (est.)", format_usd(self.micro_usd)) } else { format_usd(self.micro_usd) }
    }
}

/// Why an agent waits. Newer reasons read as `Other` (an older client keeps reading `AgentMeta`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// The provider's limit is reached; it resumes at the reset.
    LimitReached,
    /// The owner asked subscription agents to pause near the limit.
    PauseOnWarning,
    /// Its dollar cap is reached; only Resume (after raising the cap) continues.
    SpendCap,
    #[serde(other)]
    Other,
}

/// An agent (or a whole provider account) waiting: until the window resets, or until the owner resumes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageHold {
    pub provider: ProviderId,
    pub account: String,
    pub reason: HoldReason,
    /// The window's label ("5-hour").
    #[serde(default)]
    pub window: Option<String>,
    pub since_ms: Millis,
    /// When it resumes by itself. `None` (a cap): only Resume continues.
    #[serde(default)]
    pub until_ms: Option<u64>,
    /// Messages that arrived meanwhile, delivered in order on resume (at most [`MAX_QUEUED`]).
    #[serde(default)]
    pub queued: Vec<MessageId>,
    /// Automatic re-holds so far; after [`MAX_AUTO_REHOLDS`] the agent waits for the owner.
    #[serde(default)]
    pub rehold_count: u8,
    /// What the agent's room says about it ("Stopped at its $5.00 cap: $5.03 spent").
    #[serde(default)]
    pub note: Option<String>,
}

impl UsageHold {
    pub fn new(provider: ProviderId, account: impl Into<String>, reason: HoldReason, since_ms: Millis) -> Self {
        UsageHold { provider, account: account.into(), reason, window: None, since_ms, until_ms: None, queued: Vec::new(), rehold_count: 0, note: None }
    }

    /// Park `message` for the resume. False when it is already queued or the queue is full.
    pub fn queue(&mut self, message: MessageId) -> bool {
        if self.queued.len() >= MAX_QUEUED || self.queued.contains(&message) {
            return false;
        }
        self.queued.push(message);
        true
    }

    /// It resumes by itself (it has a reset time and has not used up its automatic re-holds).
    pub fn auto_resumes(&self) -> bool { self.until_ms.is_some() && self.rehold_count < MAX_AUTO_REHOLDS }

    /// When it resumes by itself: [`RESUME_SLACK_MS`] after a limit's reset, which is a time of the provider's clock; at
    /// the time itself when mlcd chose it (the provider broke off).
    pub fn resume_at_ms(&self) -> Option<u64> {
        if !self.auto_resumes() {
            return None;
        }
        let slack = if self.reason == HoldReason::Other { 0 } else { RESUME_SLACK_MS };
        self.until_ms.map(|t| t.saturating_add(slack))
    }

    /// Time to resume by itself at `now_ms`.
    pub fn is_due(&self, now_ms: Millis) -> bool { self.resume_at_ms().is_some_and(|t| now_ms >= t) }
}

/// "Stopped at its $5.00 cap: $5.03 spent" (the [`UsageHold::note`] of a cap hold).
pub fn cap_notice(cap_micro_usd: u64, spent_micro_usd: u64) -> String {
    format!("Stopped at its {} cap: {} spent", format_usd(cap_micro_usd), format_usd(spent_micro_usd))
}

// ───────────────────────────────────── caps ───────────────────────────────────

/// Which dollar cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapScope {
    /// Every API-metered agent without its own cap.
    Default,
    Agent(AgentId),
    /// A spawn tree: this root agent and everything it spawned, together.
    Swarm(AgentId),
}

/// The dollar caps (settings key [`settings::CAPS`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendCaps {
    #[serde(default)]
    pub default_micro_usd: Option<u64>,
    #[serde(default)]
    pub agents: BTreeMap<AgentId, u64>,
    /// Keyed by the spawn tree's root.
    #[serde(default)]
    pub swarms: BTreeMap<AgentId, u64>,
}

impl SpendCaps {
    /// The setting's value; missing or unreadable is no caps.
    pub fn from_setting(value: Option<&serde_json::Value>) -> SpendCaps {
        value.and_then(|v| SpendCaps::deserialize(v).ok()).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool { self.default_micro_usd.is_none() && self.agents.is_empty() && self.swarms.is_empty() }

    /// The cap set for exactly `scope`.
    pub fn get(&self, scope: &CapScope) -> Option<u64> {
        match scope {
            CapScope::Default => self.default_micro_usd,
            CapScope::Agent(a) => self.agents.get(a).copied(),
            CapScope::Swarm(a) => self.swarms.get(a).copied(),
        }
    }

    /// Set (`Some`) or clear (`None`) the cap of `scope`.
    pub fn set(&mut self, scope: &CapScope, micro_usd: Option<u64>) {
        match (scope, micro_usd) {
            (CapScope::Default, v) => self.default_micro_usd = v,
            (CapScope::Agent(a), Some(v)) => {
                self.agents.insert(*a, v);
            }
            (CapScope::Agent(a), None) => {
                self.agents.remove(a);
            }
            (CapScope::Swarm(a), Some(v)) => {
                self.swarms.insert(*a, v);
            }
            (CapScope::Swarm(a), None) => {
                self.swarms.remove(a);
            }
        }
    }

    /// The cap an agent's own spend is held to: its own, else the default. (A swarm cap is checked against the
    /// whole tree's spend.)
    pub fn agent_cap(&self, agent: &AgentId) -> Option<u64> { self.agents.get(agent).copied().or(self.default_micro_usd) }
}

// ──────────────────────────────────── status ──────────────────────────────────

/// One agent's spend, hold and cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsage {
    pub agent: AgentId,
    #[serde(default)]
    pub spend: AgentSpend,
    #[serde(default)]
    pub hold: Option<UsageHold>,
    /// The cap that applies to it ([`SpendCaps::agent_cap`]).
    #[serde(default)]
    pub cap_micro_usd: Option<u64>,
}

/// Answer to `Request::UsageStatus` and `Request::RefreshUsage`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageStatus {
    /// The latest meter of each provider account.
    #[serde(default)]
    pub providers: Vec<UsageReport>,
    #[serde(default)]
    pub agents: Vec<AgentUsage>,
    #[serde(default)]
    pub caps: SpendCaps,
    /// Subscription agents pause when a window reaches its warning (or `pause_at_pct`).
    #[serde(default)]
    pub pause_on_warning: bool,
    #[serde(default)]
    pub pause_at_pct: Option<u8>,
}

// ───────────────────────────────────── money ──────────────────────────────────

/// Micro-dollars for a person: "$0.00", "$1.24", "$1,234.56" (rounded to the cent); below a cent two significant
/// digits ("$0.003", "$0.0035", "$0.000001").
pub fn format_usd(micro: u64) -> String {
    if micro == 0 {
        return "$0.00".into();
    }
    if micro < 10_000 {
        let digits = micro.ilog10() + 1;
        let rounded = if digits <= 2 {
            micro
        } else {
            let scale = 10u64.pow(digits - 2);
            (micro + scale / 2) / scale * scale
        };
        if rounded < 10_000 {
            let frac = format!("{rounded:06}");
            return format!("$0.{}", frac.trim_end_matches('0'));
        }
    }
    let cents = micro / 10_000 + u64::from(micro % 10_000 >= 5_000);
    format!("${}.{:02}", group_thousands(cents / 100), cents % 100)
}

fn group_thousands(n: u64) -> String {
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

/// Dollars a person typed, as micro-dollars: "$5", "5.00", "0.5", "$1,250.75", ".25". `None` for anything else
/// (empty, negative, letters, more than six decimals that are not zeros, too large).
pub fn parse_usd(s: &str) -> Option<u64> {
    let s = s.trim();
    let s = s.strip_prefix('$').unwrap_or(s).trim();
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    // Thousands separators only in groups of three ("1,250", not "1,2,5").
    let whole_digits: String = if whole.contains(',') {
        let mut groups = whole.split(',');
        let first = groups.next()?;
        if first.is_empty() || first.len() > 3 || groups.clone().any(|g| g.len() != 3) {
            return None;
        }
        whole.replace(',', "")
    } else {
        whole.to_string()
    };
    if !whole_digits.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if frac.len() > 6 && frac[6..].bytes().any(|b| b != b'0') {
        return None;
    }
    let dollars: u64 = if whole_digits.is_empty() { 0 } else { whole_digits.parse().ok()? };
    let frac6 = &frac[..frac.len().min(6)];
    let micros: u64 = if frac6.is_empty() { 0 } else { frac6.parse::<u64>().ok()? * 10u64.pow(6 - frac6.len() as u32) };
    dollars.checked_mul(1_000_000)?.checked_add(micros)
}

// ──────────────────────────────────── settings ────────────────────────────────

/// Keys of the settings table used by usage. Values are JSON.
pub mod settings {
    use crate::model::ProviderId;

    /// JSON of [`super::SpendCaps`].
    pub const CAPS: &str = "usage.caps";
    /// `true`: subscription agents pause when a window reaches its warning. Unset: off.
    pub const PAUSE_ON_WARNING: &str = "usage.pause_on_warning";
    /// 1..=100: pause at this percentage instead of the provider's warning. Unset: the provider's warning.
    pub const PAUSE_AT_PCT: &str = "usage.pause_at_pct";
    /// Every provider-wide hold key starts with this.
    pub const HOLD_PREFIX: &str = "usage.hold.";
    /// A provider-wide hold: `usage.hold.<provider>.<account>` (JSON of [`super::UsageHold`]).
    pub fn hold(provider: &ProviderId, account: &str) -> String { format!("{HOLD_PREFIX}{provider}.{account}") }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_lines_that_say_to_go_on_are_continue_notices() {
        for n in [super::RESUMED_NOTICE, super::RESUMED_BY_OWNER_NOTICE, super::CONTINUED_ONLINE_NOTICE, super::CUT_SHORT_NOTICE] {
            assert!(super::is_continue_notice(n) && super::is_continue_notice(&format!("{n}\n\n[context of a fork]")), "{n}");
        }
        assert!(!super::is_continue_notice("Workflow \"job\" is done.") && !super::is_continue_notice(""));
    }

    use super::*;

    #[test]
    fn dollars_format_to_the_cent_and_small_amounts_keep_two_digits() {
        assert_eq!(format_usd(0), "$0.00");
        assert_eq!(format_usd(1), "$0.000001");
        assert_eq!(format_usd(3_000), "$0.003");
        assert_eq!(format_usd(3_456), "$0.0035");
        assert_eq!(format_usd(9_960), "$0.01");
        assert_eq!(format_usd(1_240_000), "$1.24");
        assert_eq!(format_usd(1_234_999), "$1.23");
        assert_eq!(format_usd(1_235_000), "$1.24");
        assert_eq!(format_usd(5_000_000), "$5.00");
        assert_eq!(format_usd(1_234_560_000), "$1,234.56");
        assert!(format_usd(u64::MAX).starts_with("$18,446,744,073,709.55"));
    }

    #[test]
    fn typed_dollars_parse_to_micro_dollars() {
        assert_eq!(parse_usd("$5"), Some(5_000_000));
        assert_eq!(parse_usd(" 5.00 "), Some(5_000_000));
        assert_eq!(parse_usd("0.5"), Some(500_000));
        assert_eq!(parse_usd(".25"), Some(250_000));
        assert_eq!(parse_usd("5."), Some(5_000_000));
        assert_eq!(parse_usd("$ 1,250.75"), Some(1_250_750_000));
        assert_eq!(parse_usd("0.000001"), Some(1));
        assert_eq!(parse_usd("0.0000010"), Some(1));
        assert_eq!(parse_usd("$0"), Some(0));
        for bad in ["", "$", ".", "-5", "+5", "abc", "5$", "1e3", "1,2,3", ",100", "5.5.5", "0.0000001", "none", "5 usd", "99999999999999999999"] {
            assert_eq!(parse_usd(bad), None, "{bad:?}");
        }
        for micro in [0, 1, 3_000, 1_240_000, 5_000_000, 1_234_560_000] {
            assert_eq!(parse_usd(&format_usd(micro)), Some(micro), "{micro}");
        }
    }

    #[test]
    fn percentages_are_clamped_and_nonsense_is_none() {
        assert_eq!(pct_from_fraction(0.22), Some(22.0));
        assert_eq!(pct_from_fraction(1.7), Some(100.0));
        assert_eq!(pct_from_percent(-3.0), Some(0.0));
        assert_eq!(pct_from_percent(42.5), Some(42.5));
        assert_eq!(pct_from_percent(f64::NAN), None);
        assert_eq!(pct_from_fraction(f64::INFINITY), None);
    }

    #[test]
    fn windows_are_named_for_people() {
        assert_eq!(window_label("five_hour", None), "5-hour");
        assert_eq!(window_label("seven_day", None), "weekly");
        assert_eq!(window_label("seven_day_opus", None), "weekly (Opus)");
        assert_eq!(window_label("primary", Some(300)), "5-hour");
        assert_eq!(window_label("secondary", Some(10080)), "weekly");
        assert_eq!(window_label("primary", Some(120)), "2-hour");
        assert_eq!(window_label("primary", Some(90)), "90-minute");
        assert_eq!(window_label("primary", None), "primary");
        assert_eq!(window_label("", None), "limit");
        assert_eq!(LimitStatus::from_provider("allowed_warning"), LimitStatus::Warning);
        assert_eq!(LimitStatus::from_provider("Rejected"), LimitStatus::Rejected);
        assert_eq!(LimitStatus::from_provider("overage"), LimitStatus::Unknown);
    }

    #[test]
    fn the_binding_window_is_marked_else_the_worst() {
        let mut five = UsageWindow::new("five_hour", LimitStatus::Allowed);
        five.used_pct = Some(80.0);
        let mut week = UsageWindow::new("seven_day", LimitStatus::Allowed);
        week.used_pct = Some(30.0);
        let meter = UsageMeter::Windows { windows: vec![five.clone(), week.clone()] };
        assert_eq!(meter.binding_window().map(|w| w.id.as_str()), Some("five_hour"));
        week.status = LimitStatus::Rejected;
        week.resets_at_ms = Some(9_000);
        let meter = UsageMeter::Windows { windows: vec![five.clone(), week.clone()] };
        assert_eq!(meter.binding_window().map(|w| w.id.as_str()), Some("seven_day"));
        assert!(meter.is_rejected());
        assert_eq!(meter.rejected_until_ms(), Some(9_000));
        five.binding = true;
        let meter = UsageMeter::Windows { windows: vec![week, five] };
        assert_eq!(meter.binding_window().map(|w| w.id.as_str()), Some("five_hour"));
        // Equal windows: the first one.
        let a = UsageWindow::new("primary", LimitStatus::Unknown);
        let b = UsageWindow::new("secondary", LimitStatus::Unknown);
        assert_eq!(UsageMeter::Windows { windows: vec![a, b] }.binding_window().map(|w| w.id.as_str()), Some("primary"));
        assert!(UsageMeter::Unknown { turns_5h: 3, note: None }.binding_window().is_none());
    }

    #[test]
    fn holds_queue_a_bounded_set_and_resume_after_the_slack() {
        let mut h = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, 1_000);
        assert!(!h.is_due(u64::MAX), "no reset time: only Resume continues");
        h.until_ms = Some(10_000);
        assert!(!h.is_due(10_000 + RESUME_SLACK_MS - 1));
        assert!(h.is_due(10_000 + RESUME_SLACK_MS));
        let broke_off = UsageHold { reason: HoldReason::Other, ..h.clone() };
        assert_eq!(broke_off.resume_at_ms(), Some(10_000), "the time that is shown is the time it goes on");
        let m = MessageId::new();
        assert!(h.queue(m));
        assert!(!h.queue(m), "once");
        while h.queued.len() < MAX_QUEUED {
            h.queue(MessageId::new());
        }
        assert!(!h.queue(MessageId::new()), "bounded");
        h.rehold_count = MAX_AUTO_REHOLDS;
        assert!(!h.is_due(u64::MAX), "waits for the owner after the automatic re-holds");
    }

    #[test]
    fn caps_set_clear_and_fall_back_to_the_default() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let mut caps = SpendCaps::default();
        assert!(caps.is_empty());
        caps.set(&CapScope::Default, Some(5_000_000));
        caps.set(&CapScope::Agent(a), Some(1_000_000));
        caps.set(&CapScope::Swarm(b), Some(20_000_000));
        assert_eq!(caps.agent_cap(&a), Some(1_000_000));
        assert_eq!(caps.agent_cap(&b), Some(5_000_000));
        assert_eq!(caps.get(&CapScope::Swarm(b)), Some(20_000_000));
        let json = serde_json::to_value(&caps).unwrap();
        assert_eq!(SpendCaps::from_setting(Some(&json)), caps);
        caps.set(&CapScope::Agent(a), None);
        caps.set(&CapScope::Swarm(b), None);
        caps.set(&CapScope::Default, None);
        assert!(caps.is_empty());
        assert_eq!(SpendCaps::from_setting(Some(&serde_json::json!("garbage"))), SpendCaps::default());
        assert_eq!(cap_notice(5_000_000, 5_030_000), "Stopped at its $5.00 cap: $5.03 spent");
        assert_eq!(settings::hold(&ProviderId::ClaudeCode, SUBSCRIPTION), "usage.hold.claude-code.subscription");
    }
}
