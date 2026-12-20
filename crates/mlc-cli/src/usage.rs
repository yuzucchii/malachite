//! `mlc usage`: limits, spend, waiting agents and dollar caps (docs/specs/usage.md §5). **Owner: package
//! cli-usage.**
//!
//! * `mlc usage`: every provider account (a subscription's windows with their use and reset, an API key's dollars
//!   and credits, or the turns-in-5-hours estimate), the agents that spent something, wait or have a cap, the caps
//!   and pause-on-warning ([`render`]).
//! * `mlc usage resume|cancel [<agent>|--provider P]` end a hold now. With neither, whatever waits, when that is one
//!   agent or the agents of one provider account ([`pick_target`]); otherwise the choices are listed.
//! * `mlc usage cap [set (--default|--agent A|--swarm A) <dollars|none>]`, `mlc usage refresh [P]`,
//!   `mlc usage pause [on [--at N]|off]`.
//! * For the other commands: [`agent_state`] / [`agent_dot`] show a waiting agent in `mlc agent ls` ("waiting until
//!   14:00"), [`lifecycle_state`] / [`hold_task`] in `mlc agent status`, [`status_lines`] are the usage lines of
//!   `mlc status`.
//!
//! Money is micro-dollars: read with `usage::parse_usd` ([`parse_amount`]) and shown with `usage::format_usd` only.
//! An mlcd without `usage.v1` is told it is too old before anything is sent.

use crate::cli::{CapCmd, CapSetArgs, HoldTarget, PauseCmd, UsageCmd};
use crate::commands::Ctx;
use crate::format::{ago, parse_provider, state_colored, state_dot, table, tokens};
use crate::room::{Directory, resolve_agent};
use crate::style::{bold, dim, green, name_color, red, visible_width, yellow};
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow};
use mlc_client::Client;
use mlc_protocol::build::caps::USAGE_V1;
use mlc_protocol::lifecycle::{AgentStatusEntry, Lifecycle};
use mlc_protocol::usage::{MAX_AUTO_REHOLDS, SUBSCRIPTION, format_usd, parse_usd, window_label};
use mlc_protocol::{
    AgentId, AgentInfo, AgentSpend, AgentState, AgentUsage, CapScope, CostSource, HoldReason, LimitStatus, Millis, ProviderId, SpendCaps,
    UsageHold, UsageMeter, UsageReport, UsageStatus, UsageWindow, now_ms,
};
use serde_json::json;
use std::collections::HashMap;

const MINUTE_MS: u64 = 60_000;

// ───────────────────────────────── the daemon ─────────────────────────────────

fn too_old() -> anyhow::Error {
    anyhow!(
        "mlcd is too old for usage limits, spend and caps (it lacks {USAGE_V1}): update Malachite, or restart mlcd so it runs the current build (`mlc daemon --restart`)"
    )
}

/// A mistake in what was asked: on stderr, exit code 2, nothing sent.
fn refuse(msg: impl std::fmt::Display) -> Result<i32> {
    eprintln!("{} {msg}", red("error:"));
    Ok(2)
}

/// `mlc usage …`.
pub async fn run(ctx: &Ctx, c: &Client, cmd: Option<UsageCmd>) -> Result<i32> {
    if !c.provides_usage() {
        return Err(too_old());
    }
    match cmd {
        None => show(ctx, c).await,
        Some(UsageCmd::Resume(t)) => end_hold(ctx, c, t, Ending::Resume).await,
        Some(UsageCmd::Cancel(t)) => end_hold(ctx, c, t, Ending::Cancel).await,
        Some(UsageCmd::Cap { cmd: None }) => show_caps(ctx, c).await,
        Some(UsageCmd::Cap { cmd: Some(CapCmd::Set(a)) }) => set_cap(ctx, c, a).await,
        Some(UsageCmd::Refresh { provider }) => refresh(ctx, c, provider).await,
        Some(UsageCmd::Pause { cmd }) => pause(ctx, c, cmd).await,
    }
}

async fn show(ctx: &Ctx, c: &Client) -> Result<i32> {
    let status = c.usage_status(None).await?;
    if ctx.json {
        out_json(&status);
        return Ok(0);
    }
    let agents = c.agents(None).await?;
    out(&render(&status, &agents, ctx.verbose, now_ms(), Zone::Local));
    Ok(0)
}

// ───────────────────────────────── time ─────────────────────────────────

/// How reset and resume times are shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Zone {
    /// The Mac's time zone (honours `TZ`).
    #[default]
    Local,
    /// A fixed offset east of UTC, in seconds (tests).
    Fixed(i32),
}

impl Zone {
    fn offset_secs(self, at: Millis) -> i64 {
        match self {
            Zone::Fixed(secs) => i64::from(secs),
            Zone::Local => local_offset_secs(at),
        }
    }
}

/// Seconds east of UTC at `at` in the local zone (daylight saving time included); 0 when it cannot be read.
#[allow(clippy::useless_conversion)] // `tm_gmtoff` is a C long: i64 here, i32 on 32-bit targets.
fn local_offset_secs(at: Millis) -> i64 {
    let secs = (at / 1000) as libc::time_t;
    // SAFETY: localtime_r only writes into `tm`, which we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok { i64::from(tm.tm_gmtoff) } else { 0 }
}

/// A local date and time.
struct Civil {
    /// Days since 1970-01-01 in the zone.
    day: i64,
    month: u32,
    mday: u32,
    /// 0 = Sunday.
    weekday: usize,
    hour: u32,
    minute: u32,
}

fn civil(at: Millis, zone: Zone) -> Civil {
    let secs = i64::try_from(at / 1000).unwrap_or(i64::MAX / 2).saturating_add(zone.offset_secs(at));
    let day = secs.div_euclid(86_400);
    let of_day = secs.rem_euclid(86_400);
    // Days to a civil date (H. Hinnant's algorithm, proleptic Gregorian).
    let z = day + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let mday = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    Civil { day, month, mday, weekday: (day + 4).rem_euclid(7) as usize, hour: (of_day / 3600) as u32, minute: (of_day % 3600 / 60) as u32 }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// A time for people: "14:00" today, "Fri 14:00" within six days of today, else "Dec 26 14:00".
pub fn clock_text(at: Millis, now: Millis, zone: Zone) -> String {
    let t = civil(at, zone);
    let time = format!("{:02}:{:02}", t.hour, t.minute);
    match t.day - civil(now, zone).day {
        0 => time,
        -6..=6 => format!("{} {time}", WEEKDAYS[t.weekday % 7]),
        _ => format!("{} {} {time}", MONTHS[(t.month as usize + 11) % 12], t.mday),
    }
}

/// The time left until `until`, rounded up to the minute: "in 45m", "in 1h 12m", "in 2h", "in 2d 3h"; "now" once it
/// has passed.
pub fn countdown_text(until: Millis, now: Millis) -> String {
    if until <= now {
        return "now".into();
    }
    let minutes = (until - now).div_ceil(MINUTE_MS);
    match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (0, 0, m) => format!("in {m}m"),
        (0, h, 0) => format!("in {h}h"),
        (0, h, m) => format!("in {h}h {m}m"),
        (d, 0, _) => format!("in {d}d"),
        (d, h, _) => format!("in {d}d {h}h"),
    }
}

/// "at 14:00 (in 1h 12m)" today, "Fri 09:00 (in 2d 3h)" on another day.
fn at_with_countdown(at: Millis, now: Millis, zone: Zone) -> String {
    let clock = clock_text(at, now, zone);
    let prefix = if civil(at, zone).day == civil(now, zone).day { "at " } else { "" };
    format!("{prefix}{clock} ({})", countdown_text(at, now))
}

// ───────────────────────────────── words ─────────────────────────────────

/// Who a person pays for a provider: "Claude" (Claude Code), "ChatGPT" (the ChatGPT sign-in), else the provider's
/// own name ("xAI", "OpenRouter").
pub fn payer_name(provider: &ProviderId) -> String {
    match provider {
        ProviderId::ClaudeCode => "Claude".into(),
        ProviderId::OpenAi => "ChatGPT".into(),
        other => other.display_name(),
    }
}

/// "Claude's", "Fireworks'".
fn possessive(name: &str) -> String {
    if name.ends_with('s') { format!("{name}'") } else { format!("{name}'s") }
}

/// "Claude · subscription", "OpenRouter · key work".
fn account_title(provider: &ProviderId, account: &str) -> String {
    let name = payer_name(provider);
    match account.trim() {
        "" => name,
        SUBSCRIPTION => format!("{name} · subscription"),
        slot => format!("{name} · key {slot}"),
    }
}

/// "42%"; never "100%" for a window that is not at its limit, "<1%" for a sliver.
fn pct_text(pct: f32, status: LimitStatus) -> String {
    let pct = pct.clamp(0.0, 100.0);
    if pct > 0.0 && pct < 0.5 {
        return "<1%".into();
    }
    let shown = pct.round() as u32;
    let shown = if shown >= 100 && !status.is_rejected() { 99 } else { shown };
    format!("{shown}%")
}

fn turns_text(turns: u32) -> String {
    match turns {
        1 => "1 turn in the last 5 h (estimate)".into(),
        n => format!("{n} turns in the last 5 h (estimate)"),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// The label of a window, from the id when the label is missing.
fn label_of(w: &UsageWindow) -> String {
    if w.label.trim().is_empty() { window_label(&w.id, w.window_minutes) } else { w.label.clone() }
}

/// Its reset passed: nothing is known about it until the next turn.
fn is_stale(w: &UsageWindow, now: Millis) -> bool {
    w.resets_at_ms.is_some_and(|t| t <= now)
}

/// How full a window is, coloured by its status: "42% used", "90% used, near the limit", "limit reached", "ok".
fn level_text(w: &UsageWindow) -> String {
    match (w.status, w.used_pct) {
        (LimitStatus::Rejected, _) => red("limit reached"),
        (LimitStatus::Warning, Some(p)) => yellow(&format!("{} used, near the limit", pct_text(p, w.status))),
        (LimitStatus::Warning, None) => yellow("near the limit"),
        (LimitStatus::Allowed, None) => green("ok"),
        (LimitStatus::Unknown, None) => dim("no figure given"),
        (_, Some(p)) => format!("{} used", pct_text(p, w.status)),
    }
}

/// The cells of one window: label, level, reset.
fn window_cells(w: &UsageWindow, now: Millis, zone: Zone) -> Vec<String> {
    if let Some(t) = w.resets_at_ms.filter(|_| is_stale(w, now)) {
        return vec![label_of(w), dim(&format!("reset at {}, nothing known since", clock_text(t, now, zone))), String::new()];
    }
    let reset = match w.resets_at_ms {
        Some(t) => format!("resets {}", dim_paren(&clock_text(t, now, zone), &countdown_text(t, now))),
        None => String::new(),
    };
    vec![label_of(w), level_text(w), reset]
}

fn dim_paren(main: &str, extra: &str) -> String {
    format!("{main} {}", dim(&format!("({extra})")))
}

/// One window in a sentence, for `mlc status`: "5-hour 42% (resets 14:00)", "weekly 90% near the limit (resets Fri
/// 09:00)", "5-hour limit reached (resets 14:00)", "5-hour reset at 14:00".
fn window_short(w: &UsageWindow, now: Millis, zone: Zone) -> String {
    let label = label_of(w);
    if let Some(t) = w.resets_at_ms.filter(|_| is_stale(w, now)) {
        return format!("{label} reset at {}", clock_text(t, now, zone));
    }
    let level = match (w.status, w.used_pct) {
        (LimitStatus::Rejected, _) => red("limit reached"),
        (LimitStatus::Warning, Some(p)) => yellow(&format!("{} near the limit", pct_text(p, w.status))),
        (status, Some(p)) => pct_text(p, status),
        (LimitStatus::Warning, None) => yellow("near the limit"),
        (status, None) => status.label().to_string(),
    };
    match w.resets_at_ms {
        Some(t) => format!("{label} {level} (resets {})", clock_text(t, now, zone)),
        None => format!("{label} {level}"),
    }
}

/// Pad the cells of `rows` into columns (two spaces apart, the last one unpadded).
fn align(rows: &[Vec<String>]) -> Vec<String> {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut width = vec![0usize; cols];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            width[i] = width[i].max(visible_width(c));
        }
    }
    rows.iter()
        .map(|r| {
            let mut line = String::new();
            for (i, c) in r.iter().enumerate() {
                line.push_str(c);
                if i + 1 < r.len() {
                    line.push_str(&" ".repeat(width[i].saturating_sub(visible_width(c)) + 2));
                }
            }
            line.trim_end().to_string()
        })
        .collect()
}

/// What a meter says, one line each (windows aligned): its windows, or dollars and credits, or the estimate. Tokens
/// with `verbose`, or when nothing else is known.
pub fn meter_lines(meter: &UsageMeter, verbose: bool, now: Millis, zone: Zone) -> Vec<String> {
    match meter {
        UsageMeter::Windows { windows } if windows.is_empty() => vec![dim("no limit windows reported")],
        UsageMeter::Windows { windows } => align(&windows.iter().map(|w| window_cells(w, now, zone)).collect::<Vec<_>>()),
        UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd } => {
            let mut lines = Vec::new();
            if let Some(spent) = spent_micro_usd {
                let how = match cost_source {
                    CostSource::Provider => " (the provider's figure)",
                    CostSource::Estimate => " (estimate from list prices)",
                    CostSource::None => "",
                };
                lines.push(format!("{} spent{}", bold(&format_usd(*spent)), dim(how)));
            }
            match (credits_left_micro_usd, credit_limit_micro_usd) {
                (Some(left), Some(limit)) => {
                    let text = format!("{} of {} credits left", format_usd(*left), format_usd(*limit));
                    // Under a tenth left is worth noticing.
                    lines.push(if *limit > 0 && left.saturating_mul(10) < *limit { yellow(&text) } else { text });
                }
                (Some(left), None) => lines.push(format!("{} credits left", format_usd(*left))),
                _ => {}
            }
            if verbose || lines.is_empty() {
                let mut t = format!("{} tokens in · {} out", tokens(*input_tokens), tokens(*output_tokens));
                if *cached_tokens > 0 {
                    t.push_str(&format!(" · {} cached", tokens(*cached_tokens)));
                }
                if spent_micro_usd.is_none() {
                    t.push_str(" · no price known");
                }
                lines.push(dim(&t));
            }
            lines
        }
        UsageMeter::Unknown { turns_5h, note } => {
            let mut lines = vec![turns_text(*turns_5h)];
            if let Some(n) = note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                lines.push(dim(n));
            }
            lines
        }
    }
}

// ───────────────────────────────── holds ─────────────────────────────────

/// "Claude's 5-hour limit", "Claude's limit".
fn limit_words(h: &UsageHold) -> String {
    let who = possessive(&payer_name(&h.provider));
    match h.window.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        // A window id ("five_hour") reads as its label; a label stays as it is.
        Some(w) => format!("{who} {} limit", window_label(w, None)),
        None => format!("{who} limit"),
    }
}

/// A waiting agent in a few words, for dense rows (`mlc agent ls`): "waiting until 14:00", "waiting until Fri 09:00",
/// "paused until 14:00", "resuming", "waiting for you", "stopped at its cap".
pub fn hold_label(h: &UsageHold, now: Millis, zone: Zone) -> String {
    if h.reason == HoldReason::SpendCap {
        return "stopped at its cap".into();
    }
    let verb = if h.reason == HoldReason::PauseOnWarning { "paused" } else { "waiting" };
    match (h.until_ms, h.auto_resumes()) {
        (Some(t), true) if t > now => format!("{verb} until {}", clock_text(t, now, zone)),
        (Some(_), true) => "resuming".into(),
        _ => "waiting for you".into(),
    }
}

/// A waiting agent in full: "waiting for Claude's 5-hour limit · resumes at 14:00 (in 1h 12m) · 2 messages queued",
/// "paused near Claude's weekly limit · resumes Fri 09:00 (in 2d 3h)", "stopped at its $5.00 cap ($5.03 spent)".
/// `cap` is the cap the agent's own spend is held to, when known.
pub fn hold_detail(h: &UsageHold, spend: AgentSpend, cap: Option<u64>, now: Millis, zone: Zone) -> String {
    let resume = match (h.until_ms, h.auto_resumes()) {
        (Some(t), true) if t > now => format!(" · resumes {}", at_with_countdown(t, now, zone)),
        (Some(_), true) => " · resuming now".into(),
        (Some(_), false) => format!(" · still refused after {MAX_AUTO_REHOLDS} tries: waiting for you"),
        (None, _) => " · no reset time given: waiting for you".into(),
    };
    let note = h.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let mut text = match h.reason {
        HoldReason::LimitReached => format!("waiting for {}{resume}", limit_words(h)),
        HoldReason::PauseOnWarning => format!("paused near {}{resume}", limit_words(h)),
        HoldReason::SpendCap => match (cap, note) {
            (Some(c), _) if spend.micro_usd >= c => format!("stopped at its {} cap ({} spent)", format_usd(c), format_usd(spend.micro_usd)),
            (_, Some(n)) => lower_first(n),
            (Some(c), None) => format!("stopped at its dollar cap ({} spent); the cap is now {}", format_usd(spend.micro_usd), format_usd(c)),
            (None, None) => format!("stopped at its dollar cap ({} spent)", format_usd(spend.micro_usd)),
        },
        HoldReason::Other => match (note, h.until_ms) {
            (Some(n), Some(_)) => format!("{}{resume}", lower_first(n)),
            (Some(n), None) => lower_first(n),
            (None, Some(_)) => format!("waiting{resume}"),
            (None, None) => "waiting for you".into(),
        },
    };
    if !h.queued.is_empty() {
        text.push_str(&format!(" · {} queued", plural(h.queued.len(), "message", "messages")));
    }
    text
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The STATE cell of `mlc agent ls`: a waiting agent's hold ("waiting until 14:00") in place of "idle" or "failed",
/// after its state while it is still busy or offline; else its state.
pub fn agent_state(a: &AgentInfo, now: Millis, zone: Zone) -> String {
    let Some(h) = a.meta.hold.as_ref() else { return state_colored(&a.state) };
    let label = hold_label(h, now, zone);
    match a.state {
        AgentState::Idle | AgentState::Failed { .. } => yellow(&label),
        _ => format!("{} {}", state_colored(&a.state), dim(&format!("· {label}"))),
    }
}

/// The dot before an agent's name: yellow while it waits instead of working.
pub fn agent_dot(a: &AgentInfo) -> String {
    match (&a.meta.hold, &a.state) {
        (Some(_), AgentState::Idle | AgentState::Failed { .. }) => yellow("●"),
        _ => state_dot(&a.state),
    }
}

/// The STATE cell of `mlc agent status` for a waiting agent: the hold in place of "online" or "error", after "busy" or
/// "offline" (`plain` is the cell it would have otherwise). `None` when it does not wait.
pub fn lifecycle_state(e: &AgentStatusEntry, plain: &str, now: Millis, zone: Zone) -> Option<String> {
    let h = e.agent.meta.hold.as_ref()?;
    let label = hold_label(h, now, zone);
    Some(match e.lifecycle {
        Lifecycle::OnlineIdle | Lifecycle::Error => yellow(&label),
        Lifecycle::Busy | Lifecycle::Offline => format!("{plain} {}", dim(&format!("· {label}"))),
    })
}

/// The TASK cell of `mlc agent status` for a waiting agent without a task: what it waits for. `None` otherwise.
pub fn hold_task(e: &AgentStatusEntry, now: Millis, zone: Zone) -> Option<String> {
    if e.current_task.is_some() {
        return None;
    }
    let h = e.agent.meta.hold.as_ref()?;
    Some(hold_detail(h, e.agent.meta.spend, None, now, zone))
}

// ───────────────────────────────── `mlc usage` ─────────────────────────────────

/// A subscription costs no dollars per turn.
fn is_subscription(p: &ProviderId) -> bool {
    !p.uses_api_keys()
}

/// The root of an agent's spawn family (its swarm): the agent nobody spawned. A parent no longer listed still names
/// it.
pub fn swarm_root(agents: &[AgentInfo], agent: AgentId) -> AgentId {
    let by_id: HashMap<AgentId, &AgentInfo> = agents.iter().map(|a| (a.id, a)).collect();
    let mut id = agent;
    for _ in 0..=agents.len() {
        match by_id.get(&id).and_then(|a| a.meta.parent) {
            Some(parent) if parent != id => id = parent,
            _ => break,
        }
    }
    id
}

/// "@coder", or the id when the agent is not listed.
fn at_name(agents: &[AgentInfo], id: AgentId) -> String {
    match agents.iter().find(|a| a.id == id) {
        Some(a) => format!("@{}", a.spec.name),
        None => format!("ag_{id}"),
    }
}

/// Every agent's usage: the daemon's entries, plus listed agents that wait or spent but are not among them.
fn usage_entries(status: &UsageStatus, agents: &[AgentInfo]) -> Vec<AgentUsage> {
    let mut entries = status.agents.clone();
    for a in agents {
        if !entries.iter().any(|u| u.agent == a.id) && (a.meta.hold.is_some() || !a.meta.spend.is_zero()) {
            entries.push(AgentUsage { agent: a.id, spend: a.meta.spend, hold: a.meta.hold.clone(), cap_micro_usd: status.caps.agent_cap(&a.id) });
        }
    }
    // A hold the daemon left out of the entry is still on the agent.
    for u in &mut entries {
        if u.hold.is_none() {
            u.hold = agents.iter().find(|a| a.id == u.agent).and_then(|a| a.meta.hold.clone());
        }
    }
    entries
}

/// The agents worth a row: waiting, spent something, or on an API key with a cap.
fn agent_rows(status: &UsageStatus, agents: &[AgentInfo], verbose: bool, now: Millis, zone: Zone) -> Vec<Vec<String>> {
    let info = |id: AgentId| agents.iter().find(|a| a.id == id);
    let mut entries: Vec<AgentUsage> = usage_entries(status, agents)
        .into_iter()
        .filter(|u| {
            let live_api = info(u.agent).is_some_and(|a| a.state != AgentState::Stopped && !is_subscription(&a.spec.provider));
            u.hold.is_some() || !u.spend.is_zero() || (u.cap_micro_usd.is_some() && live_api)
        })
        .collect();
    // Waiting first (longest first), then by spend.
    entries.sort_by(|a, b| {
        let since = |u: &AgentUsage| u.hold.as_ref().map(|h| h.since_ms);
        (since(a).is_none(), since(a), std::cmp::Reverse(a.spend.micro_usd)).cmp(&(since(b).is_none(), since(b), std::cmp::Reverse(b.spend.micro_usd)))
    });
    entries
        .iter()
        .map(|u| {
            let a = info(u.agent);
            let name = match a {
                Some(a) => format!("{} {}", if u.hold.is_some() { yellow("●") } else { state_dot(&a.state) }, name_color(&a.spec.name)),
                None => format!("{} {}", dim("○"), dim("(gone)")),
            };
            let model = a.map(|a| format!("{} {}", a.spec.provider, a.spec.model)).unwrap_or_default();
            let spent = if u.spend.is_zero() {
                dim(if a.is_some_and(|a| is_subscription(&a.spec.provider)) { "subscription" } else { "—" })
            } else if verbose {
                format!("{} {}", u.spend.label(), dim(&format!("· {}", plural(u.spend.turns as usize, "turn", "turns"))))
            } else {
                u.spend.label()
            };
            let cap = match u.cap_micro_usd {
                // A subscription spends no dollars: the default cap means nothing to it.
                Some(_) if u.spend.is_zero() && a.is_some_and(|a| is_subscription(&a.spec.provider)) => dim("—"),
                Some(c) if !status.caps.agents.contains_key(&u.agent) && status.caps.default_micro_usd == Some(c) => {
                    format!("{} {}", format_usd(c), dim("(default)"))
                }
                Some(c) => format_usd(c),
                None => dim("—"),
            };
            let state = match (&u.hold, a) {
                (Some(h), _) => yellow(&hold_detail(h, u.spend, u.cap_micro_usd, now, zone)),
                (None, Some(a)) => state_colored(&a.state),
                (None, None) => String::new(),
            };
            vec![name, dim(&format!("ag_{}", u.agent)), model, spent, cap, state]
        })
        .collect()
}

/// What a swarm (the root and every agent it spawned) has spent together.
fn swarm_spend(status: &UsageStatus, agents: &[AgentInfo], root: AgentId) -> AgentSpend {
    usage_entries(status, agents).iter().filter(|u| swarm_root(agents, u.agent) == root).fold(AgentSpend::default(), |t, u| AgentSpend {
        micro_usd: t.micro_usd.saturating_add(u.spend.micro_usd),
        estimated: t.estimated || u.spend.estimated,
        turns: t.turns.saturating_add(u.spend.turns),
    })
}

/// The caps, one line each: "default  $5.00  every agent on an API key without its own".
pub fn caps_lines(status: &UsageStatus, agents: &[AgentInfo]) -> Vec<String> {
    let caps: &SpendCaps = &status.caps;
    let mut rows = Vec::new();
    if let Some(d) = caps.default_micro_usd {
        rows.push(vec!["default".into(), bold(&format_usd(d)), dim("every agent on an API key without its own")]);
    }
    let spent_of = |id: AgentId| usage_entries(status, agents).iter().find(|u| u.agent == id).map(|u| u.spend).unwrap_or_default();
    for (id, c) in &caps.agents {
        rows.push(vec![at_name(agents, *id), bold(&format_usd(*c)), dim(&format!("its own · {} spent", spent_of(*id).label()))]);
    }
    for (root, c) in &caps.swarms {
        let name = at_name(agents, *root);
        let spent = swarm_spend(status, agents, *root);
        rows.push(vec![format!("swarm {name}"), bold(&format_usd(*c)), dim(&format!("{name} and every agent it spawned · {} spent", spent.label()))]);
    }
    align(&rows)
}

fn pause_text(on: bool, at_pct: Option<u8>) -> String {
    match (on, at_pct) {
        (false, _) => format!("{} {}", bold("off"), dim("(subscription agents keep working up to the limit)")),
        (true, None) => format!("{} {}", bold("on"), dim("(new work for a subscription waits for the reset once a window reaches the provider's warning)")),
        (true, Some(p)) => format!(
            "{} {}",
            bold(&format!("on at {p}%")),
            dim(&format!("(new work for a subscription waits for the reset once a window is {p}% full)"))
        ),
    }
}

/// The limits of every account: a title line, then what its meter says.
fn limits_text(reports: &[UsageReport], verbose: bool, now: Millis, zone: Zone) -> String {
    let mut sorted: Vec<&UsageReport> = reports.iter().collect();
    sorted.sort_by_key(|r| (r.account != SUBSCRIPTION, payer_name(&r.provider).to_lowercase(), r.account.clone()));
    let mut s = String::new();
    for r in sorted {
        let seen = if r.observed_ms == 0 { String::new() } else { format!("  {}", dim(&format!("updated {}", ago(r.observed_ms, now)))) };
        s.push_str(&format!("{}{seen}\n", bold(&account_title(&r.provider, &r.account))));
        for line in meter_lines(&r.meter, verbose, now, zone) {
            s.push_str(&format!("  {line}\n"));
        }
    }
    s
}

/// All of `mlc usage`: limits per account, the agents that spent, wait or have a cap, the caps and pause-on-warning.
pub fn render(status: &UsageStatus, agents: &[AgentInfo], verbose: bool, now: Millis, zone: Zone) -> String {
    let mut s = String::new();
    if status.providers.is_empty() {
        s.push_str(&dim("No limits or spend seen yet: providers report them with each turn (`mlc usage refresh` asks the ones that can be asked)."));
        s.push('\n');
    } else {
        s.push_str(&limits_text(&status.providers, verbose, now, zone));
    }
    s.push('\n');
    let rows = agent_rows(status, agents, verbose, now, zone);
    if rows.is_empty() {
        s.push_str(&dim("No agent has spent anything, waits or has a cap."));
        s.push('\n');
    } else {
        s.push_str(&table(&["AGENT", "ID", "MODEL", "SPENT", "CAP", "STATE"], &rows));
    }
    s.push('\n');
    let caps = caps_lines(status, agents);
    if caps.is_empty() {
        s.push_str(&format!("{} {}\n", bold("Caps:"), dim("none (`mlc usage cap set --default <dollars>`, or --agent / --swarm)")));
    } else {
        s.push_str(&format!("{}\n", bold("Caps:")));
        for l in caps {
            s.push_str(&format!("  {l}\n"));
        }
    }
    s.push_str(&format!("{} {}\n", bold("Pause on warning:"), pause_text(status.pause_on_warning, status.pause_at_pct)));
    if usage_entries(status, agents).iter().any(|u| u.hold.is_some()) {
        s.push_str(&dim("Continue now: `mlc usage resume <agent>` (or --provider <provider>); stop waiting: `mlc usage cancel …`"));
        s.push('\n');
    }
    s
}

// ───────────────────────────────── `mlc status` ─────────────────────────────────

/// The usage lines of `mlc status`: one per subscription account ("● Claude: 5-hour 42% (resets 14:00), weekly 90%
/// near the limit (resets Fri 09:00)"), with the agents waiting on it, and one for the other waiting agents. Works
/// without `usage.v1` (`status` `None`) from the holds on the agents alone.
pub fn status_lines(status: Option<&UsageStatus>, agents: &[AgentInfo], now: Millis, zone: Zone) -> Vec<String> {
    let held: Vec<(&AgentInfo, &UsageHold)> = agents.iter().filter_map(|a| a.meta.hold.as_ref().map(|h| (a, h))).collect();
    let mut accounts: Vec<(ProviderId, Option<&UsageReport>)> = Vec::new();
    for r in status.map(|s| s.providers.as_slice()).unwrap_or_default().iter().filter(|r| r.account == SUBSCRIPTION) {
        if !accounts.iter().any(|(p, _)| *p == r.provider) {
            accounts.push((r.provider.clone(), Some(r)));
        }
    }
    for (_, h) in &held {
        if h.account == SUBSCRIPTION && h.reason != HoldReason::SpendCap && !accounts.iter().any(|(p, _)| *p == h.provider) {
            accounts.push((h.provider.clone(), None));
        }
    }
    accounts.sort_by_key(|(p, _)| payer_name(p).to_lowercase());
    let mut lines = Vec::new();
    for (provider, report) in &accounts {
        let mut text = format!("{}:", payer_name(provider));
        let mut worst = LimitStatus::Unknown;
        match report.map(|r| &r.meter) {
            Some(UsageMeter::Windows { windows }) if !windows.is_empty() => {
                let parts: Vec<String> = windows.iter().map(|w| window_short(w, now, zone)).collect();
                text.push_str(&format!(" {}", parts.join(", ")));
                worst = windows.iter().filter(|w| !is_stale(w, now)).map(|w| w.status).max_by_key(|s| s.severity()).unwrap_or(LimitStatus::Unknown);
            }
            Some(UsageMeter::Unknown { turns_5h, .. }) => text.push_str(&format!(" {}", turns_text(*turns_5h))),
            Some(UsageMeter::Metered { spent_micro_usd: Some(spent), .. }) => text.push_str(&format!(" {} spent", format_usd(*spent))),
            _ => text.push_str(" no limits seen yet"),
        }
        let waiting: Vec<&UsageHold> = held.iter().filter(|(_, h)| h.provider == *provider && h.account == SUBSCRIPTION && h.reason != HoldReason::SpendCap).map(|(_, h)| *h).collect();
        if let Some(latest) = waiting.iter().max_by_key(|h| (h.until_ms.unwrap_or(0), h.since_ms)) {
            text.push_str(&format!(" · {} {} (mlc usage)", plural(waiting.len(), "agent", "agents"), hold_label(latest, now, zone)));
            worst = LimitStatus::Rejected;
        }
        let dot = match worst {
            LimitStatus::Rejected => red("●"),
            LimitStatus::Warning => yellow("●"),
            LimitStatus::Allowed => green("●"),
            LimitStatus::Unknown => dim("●"),
        };
        lines.push(format!("{dot} {text}"));
    }
    // Agents waiting for anything else: a cap, an API key's limit.
    let others: Vec<String> = held
        .iter()
        .filter(|(_, h)| h.account != SUBSCRIPTION || h.reason == HoldReason::SpendCap)
        .map(|(a, h)| format!("@{} {}", a.spec.name, hold_label(h, now, zone)))
        .collect();
    if !others.is_empty() {
        let shown: Vec<String> = others.iter().take(3).cloned().collect();
        let more = if others.len() > 3 { format!(", {} more", others.len() - 3) } else { String::new() };
        lines.push(format!("{} {} waiting: {}{more} (mlc usage)", yellow("●"), plural(others.len(), "agent", "agents"), shown.join(", ")));
    }
    lines
}

// ───────────────────────────────── resume / cancel ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    Resume,
    Cancel,
}

impl Ending {
    fn word(self) -> &'static str {
        match self {
            Ending::Resume => "resume",
            Ending::Cancel => "cancel",
        }
    }
}

/// What `mlc usage resume|cancel` without an agent or a provider acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Nothing waits.
    Nothing,
    Agent(AgentId),
    /// Every hold of this provider's account (all its waiting agents wait for the same limit).
    Provider(ProviderId),
    /// Several agents wait for different things: the owner names one.
    Several,
}

/// The one thing that waits, if there is one: the agents of one provider account waiting for its limit, or a single
/// agent.
pub fn pick_target(held: &[(AgentId, &UsageHold)]) -> Target {
    let Some((first_id, first)) = held.first() else { return Target::Nothing };
    let shared = held.iter().all(|(_, h)| {
        matches!(h.reason, HoldReason::LimitReached | HoldReason::PauseOnWarning) && h.provider == first.provider && h.account == first.account
    });
    if shared {
        Target::Provider(first.provider.clone())
    } else if held.len() == 1 {
        Target::Agent(*first_id)
    } else {
        Target::Several
    }
}

/// The holds as they stand: (agent, hold) of every waiting agent.
fn holds_of(status: &UsageStatus, agents: &[AgentInfo]) -> Vec<(AgentId, UsageHold)> {
    usage_entries(status, agents).into_iter().filter_map(|u| u.hold.map(|h| (u.agent, h))).collect()
}

/// `amount` of a cap: dollars, or `None` to remove it.
pub fn parse_amount(amount: &str) -> std::result::Result<Option<u64>, String> {
    let a = amount.trim();
    if matches!(a.to_ascii_lowercase().as_str(), "none" | "off" | "no" | "clear" | "remove" | "unset") {
        return Ok(None);
    }
    if a.is_empty() || a == "$" {
        return Err("no amount given: write dollars without the $ (5, 12.50) or quote it ('$5'), or none to remove the cap".into());
    }
    match parse_usd(a) {
        Some(0) => Err("a $0.00 cap would stop the agent before its first step: give an amount, or none to remove the cap".into()),
        Some(v) => Ok(Some(v)),
        None if a.starts_with('-') => Err(format!("`{a}` is not a cap: a cap is a positive number of dollars (5, 12.50) or none")),
        None => Err(format!("`{a}` is not an amount of dollars: write 5, 12.50 or 1,000 (at most six decimals), or none")),
    }
}

async fn end_hold(ctx: &Ctx, c: &Client, t: HoldTarget, how: Ending) -> Result<i32> {
    let agents = c.agents(None).await?;
    if let Some(p) = t.provider {
        let p = match parse_provider(&p) {
            Ok(p) => p,
            Err(e) => return refuse(e),
        };
        let status = c.usage_status(None).await?;
        return end_provider(ctx, c, how, p, &status, &agents).await;
    }
    if let Some(q) = t.agent {
        let a = resolve_agent(c, &q).await?;
        let status = c.usage_status(Some(a.id)).await?;
        return end_agent(ctx, c, how, &a, &status, &agents).await;
    }
    let status = c.usage_status(None).await?;
    let held = holds_of(&status, &agents);
    let refs: Vec<(AgentId, &UsageHold)> = held.iter().map(|(id, h)| (*id, h)).collect();
    match pick_target(&refs) {
        Target::Nothing => {
            if ctx.json {
                out_json(&json!({ "action": how.word(), "agent": null, "provider": null, "agents": [] }));
            } else {
                outln(&dim("No agent is waiting: nothing to do."));
            }
            Ok(0)
        }
        Target::Provider(p) => end_provider(ctx, c, how, p, &status, &agents).await,
        Target::Agent(id) => match agents.iter().find(|a| a.id == id) {
            Some(a) => end_agent(ctx, c, how, a, &status, &agents).await,
            // Not listed any more: end it by id all the same.
            None => {
                send(c, how, Some(id), None).await?;
                if ctx.json {
                    out_json(&json!({ "action": how.word(), "agent": id, "provider": null, "agents": [id] }));
                } else {
                    outln(&format!("{}d the hold of ag_{id}", how.word()));
                }
                Ok(0)
            }
        },
        Target::Several => {
            let now = now_ms();
            let mut rows = Vec::new();
            for (id, h) in &held {
                let name = at_name(&agents, *id);
                let u = status.agents.iter().find(|u| u.agent == *id);
                let detail = hold_detail(h, u.map(|u| u.spend).unwrap_or_default(), u.and_then(|u| u.cap_micro_usd), now, Zone::Local);
                rows.push(vec![name.clone(), detail, dim(&format!("mlc usage {} {name}", how.word()))]);
            }
            let mut msg = format!("{} wait for different things: name one, or a provider\n", plural(held.len(), "agent", "agents"));
            for l in align(&rows) {
                msg.push_str(&format!("  {l}\n"));
            }
            let mut providers: Vec<&ProviderId> = Vec::new();
            for (_, h) in held.iter().filter(|(_, h)| h.reason != HoldReason::SpendCap) {
                if !providers.contains(&&h.provider) {
                    providers.push(&h.provider);
                }
            }
            for p in providers {
                msg.push_str(&format!("  {}\n", dim(&format!("every agent waiting on {}: mlc usage {} --provider {p}", payer_name(p), how.word()))));
            }
            refuse(msg.trim_end())
        }
    }
}

async fn send(c: &Client, how: Ending, agent: Option<AgentId>, provider: Option<ProviderId>) -> Result<()> {
    match how {
        Ending::Resume => c.resume_hold(agent, provider).await?,
        Ending::Cancel => c.cancel_hold(agent, provider).await?,
    }
    Ok(())
}

async fn end_agent(ctx: &Ctx, c: &Client, how: Ending, a: &AgentInfo, status: &UsageStatus, agents: &[AgentInfo]) -> Result<i32> {
    let name = format!("@{}", a.spec.name);
    let u = status.agents.iter().find(|u| u.agent == a.id);
    let Some(hold) = u.and_then(|u| u.hold.clone()).or_else(|| a.meta.hold.clone()) else {
        if ctx.json {
            out_json(&json!({ "action": how.word(), "agent": a.id, "provider": null, "agents": [] }));
        } else {
            outln(&format!("{} is not waiting: nothing to {}", name_color(&name), how.word()));
        }
        return Ok(0);
    };
    let spend = u.map(|u| u.spend).unwrap_or(a.meta.spend);
    let cap = u.and_then(|u| u.cap_micro_usd);
    if how == Ending::Resume
        && hold.reason == HoldReason::SpendCap
        && let Some(cap) = cap.filter(|c| spend.micro_usd >= *c)
    {
        return refuse(format!(
            "{name} is still over its {} cap ({} spent): raise it first (`mlc usage cap set --agent {name} <dollars>`) or remove it (`mlc usage cap set --agent {name} none`), then resume",
            format_usd(cap),
            format_usd(spend.micro_usd)
        ));
    }
    send(c, how, Some(a.id), None).await?;
    if ctx.json {
        out_json(&json!({ "action": how.word(), "agent": a.id, "provider": null, "agents": [a.id] }));
        return Ok(0);
    }
    let queued = hold.queued.len();
    let shown = name_color(&name);
    match how {
        Ending::Resume => {
            let with = match queued {
                0 => String::new(),
                1 => " with its queued message".into(),
                n => format!(" with its {n} queued messages"),
            };
            outln(&format!("{shown} continues now{with}"));
            if hold.reason == HoldReason::SpendCap {
                let cap = match cap {
                    Some(c) => format!("its cap is {}", format_usd(c)),
                    None => "it has no cap now".into(),
                };
                outln(&dim(&format!("{} spent so far; {cap}", format_usd(spend.micro_usd))));
            } else {
                outln(&dim(&format!("If {} still refuses, it waits again until the reset.", payer_name(&hold.provider))));
                let others = holds_of(status, agents).iter().filter(|(id, h)| *id != a.id && h.provider == hold.provider && h.account == hold.account).count();
                if others > 0 {
                    outln(&dim(&format!(
                        "{} on {} still {}: mlc usage resume --provider {}",
                        plural(others, "other agent", "other agents"),
                        payer_name(&hold.provider),
                        if others == 1 { "waits" } else { "wait" },
                        hold.provider
                    )));
                }
            }
        }
        Ending::Cancel => {
            let left = match queued {
                0 => String::new(),
                n => format!("; {} sent meanwhile {} in its room, not delivered", plural(n, "message", "messages"), if n == 1 { "stays" } else { "stay" }),
            };
            outln(&format!("{shown} no longer waits{left}"));
        }
    }
    Ok(0)
}

async fn end_provider(ctx: &Ctx, c: &Client, how: Ending, p: ProviderId, status: &UsageStatus, agents: &[AgentInfo]) -> Result<i32> {
    let waiting: Vec<AgentId> =
        holds_of(status, agents).into_iter().filter(|(_, h)| h.provider == p && h.reason != HoldReason::SpendCap).map(|(id, _)| id).collect();
    // Sent even when no agent shows a hold: the account's own hold may have none listed yet.
    send(c, how, None, Some(p.clone())).await?;
    if ctx.json {
        out_json(&json!({ "action": how.word(), "agent": null, "provider": p, "agents": waiting }));
        return Ok(0);
    }
    let payer = payer_name(&p);
    if waiting.is_empty() {
        outln(&dim(&format!("No agent was waiting on {payer}; its account no longer waits either.")));
        return Ok(0);
    }
    let names: Vec<String> = waiting.iter().map(|id| name_color(&at_name(agents, *id))).collect();
    match how {
        Ending::Resume => {
            outln(&format!("{} waiting on {payer} {} now: {}", plural(waiting.len(), "agent", "agents"), if waiting.len() == 1 { "continues" } else { "continue" }, names.join(", ")));
            outln(&dim(&format!("If {payer} still refuses, they wait again until the reset.")));
        }
        Ending::Cancel => {
            outln(&format!("{} on {payer} no longer {}: {}", plural(waiting.len(), "agent", "agents"), if waiting.len() == 1 { "waits" } else { "wait" }, names.join(", ")));
            outln(&dim("Messages sent meanwhile stay in their rooms, not delivered."));
        }
    }
    Ok(0)
}

// ───────────────────────────────── caps ─────────────────────────────────

async fn show_caps(ctx: &Ctx, c: &Client) -> Result<i32> {
    let status = c.usage_status(None).await?;
    if ctx.json {
        out_json(&status.caps);
        return Ok(0);
    }
    let agents = c.agents(None).await?;
    let lines = caps_lines(&status, &agents);
    if lines.is_empty() {
        outln(&dim("No dollar caps. Set one: mlc usage cap set --default 5 (or --agent @name, --swarm @name)"));
    } else {
        for l in lines {
            outln(&l);
        }
    }
    Ok(0)
}

async fn set_cap(ctx: &Ctx, c: &Client, a: CapSetArgs) -> Result<i32> {
    let amount = match parse_amount(&a.amount) {
        Ok(v) => v,
        Err(m) => return refuse(m),
    };
    let agents = c.agents(None).await?;
    let (scope, named) = if a.default {
        (CapScope::Default, None)
    } else if let Some(q) = &a.agent {
        let ag = resolve_agent(c, q).await?;
        (CapScope::Agent(ag.id), Some(ag))
    } else if let Some(q) = &a.swarm {
        let ag = resolve_agent(c, q).await?;
        (CapScope::Swarm(swarm_root(&agents, ag.id)), Some(ag))
    } else {
        return refuse("say whose cap: --default, --agent <agent> or --swarm <agent>");
    };
    c.set_spend_cap(scope, amount).await?;
    let status = c.usage_status(None).await.ok();
    if ctx.json {
        out_json(&json!({ "scope": scope, "micro_usd": amount, "caps": status.as_ref().map(|s| &s.caps) }));
        return Ok(0);
    }
    let money = amount.map(format_usd);
    match (&scope, &money) {
        (CapScope::Default, Some(m)) => outln(&format!("default cap: {} {}", bold(m), dim("(every agent on an API key without its own)"))),
        (CapScope::Default, None) => outln("removed the default cap"),
        (CapScope::Agent(id), Some(m)) => outln(&format!("{}'s cap: {}", name_color(&at_name(&agents, *id)), bold(m))),
        (CapScope::Agent(id), None) => {
            let default = status.as_ref().and_then(|s| s.caps.default_micro_usd);
            let after = default.map(|d| format!(" (the default {} applies)", format_usd(d))).unwrap_or_default();
            outln(&format!("removed {}'s own cap{after}", name_color(&at_name(&agents, *id))));
        }
        (CapScope::Swarm(root), Some(m)) => {
            outln(&format!("cap of {}'s swarm: {} {}", name_color(&at_name(&agents, *root)), bold(m), dim("(it and every agent it spawned, together)")))
        }
        (CapScope::Swarm(root), None) => outln(&format!("removed the cap of {}'s swarm", name_color(&at_name(&agents, *root)))),
    }
    if let (CapScope::Swarm(root), Some(ag)) = (&scope, &named)
        && *root != ag.id
    {
        outln(&dim(&format!("@{} was spawned within {}'s swarm, so the cap covers all of it", ag.spec.name, at_name(&agents, *root))));
    }
    if let (CapScope::Agent(_), Some(ag)) = (&scope, &named)
        && is_subscription(&ag.spec.provider)
        && ag.meta.spend.is_zero()
    {
        outln(&dim(&format!(
            "@{} runs on {}'s subscription, which costs no dollars per turn: the cap counts only what it spends on an API key",
            ag.spec.name,
            payer_name(&ag.spec.provider)
        )));
    }
    // Agents stopped at a cap stay stopped until resumed.
    if let Some(s) = &status {
        let stopped: Vec<String> = holds_of(s, &agents).iter().filter(|(_, h)| h.reason == HoldReason::SpendCap).map(|(id, _)| at_name(&agents, *id)).collect();
        if !stopped.is_empty() {
            outln(&dim(&format!(
                "Stopped at a cap: {}. `mlc usage resume <agent>` continues one once its cap is above what it spent.",
                stopped.join(", ")
            )));
        }
    }
    Ok(0)
}

// ───────────────────────────────── refresh / pause ─────────────────────────────────

async fn refresh(ctx: &Ctx, c: &Client, provider: Option<String>) -> Result<i32> {
    let p = match provider.as_deref().map(parse_provider).transpose() {
        Ok(p) => p,
        Err(e) => return refuse(e),
    };
    let status = c.refresh_usage(p.clone()).await?;
    if ctx.json {
        out_json(&status);
        return Ok(0);
    }
    let reports: Vec<UsageReport> = status.providers.iter().filter(|r| p.as_ref().is_none_or(|p| r.provider == *p)).cloned().collect();
    if reports.is_empty() {
        let whose = p.as_ref().map(payer_name).unwrap_or_else(|| "any provider".into());
        outln(&dim(&format!("Nothing reported for {whose} yet: limits and spend come with each turn.")));
    } else {
        out(&limits_text(&reports, ctx.verbose, now_ms(), Zone::Local));
    }
    if p.as_ref().is_none_or(is_subscription) && (reports.iter().any(|r| r.account == SUBSCRIPTION) || p.is_some()) {
        outln(&dim("Subscriptions (Claude, ChatGPT) report their windows with each turn; they cannot be asked in between."));
    }
    Ok(0)
}

async fn pause(ctx: &Ctx, c: &Client, cmd: Option<PauseCmd>) -> Result<i32> {
    let (on, at) = match cmd {
        None => {
            let s = c.usage_status(None).await?;
            (s.pause_on_warning, s.pause_at_pct)
        }
        Some(PauseCmd::On { at }) => {
            c.set_pause_on_warning(true, at).await?;
            (true, at)
        }
        Some(PauseCmd::Off) => {
            c.set_pause_on_warning(false, None).await?;
            (false, None)
        }
    };
    if ctx.json {
        out_json(&json!({ "pause_on_warning": on, "pause_at_pct": at }));
    } else {
        outln(&format!("pause on warning: {}", pause_text(on, at)));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::usage::UsageHold;
    use mlc_protocol::{ChannelId, CategoryId, MessageId, PermissionMode, Room};

    /// 2026-12-18 (a Friday) 12:00 UTC.
    const NOON: Millis = 1_797_595_200_000;
    const UTC: Zone = Zone::Fixed(0);
    const HOUR: u64 = 3_600_000;

    fn window(id: &str, pct: Option<f32>, status: LimitStatus, resets: Option<u64>) -> UsageWindow {
        UsageWindow { used_pct: pct, resets_at_ms: resets, ..UsageWindow::new(id, status) }
    }

    fn agent(name: &str, provider: ProviderId) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            spec: mlc_protocol::AgentSpec {
                name: name.into(),
                provider,
                model: "m".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state: AgentState::Idle,
            branch: "b".into(),
            workdir: "/tmp/w".into(),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 0,
            meta: Default::default(),
        }
    }

    fn limit_hold(until: Option<u64>) -> UsageHold {
        let mut h = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, NOON - HOUR);
        h.until_ms = until;
        h.window = Some("5-hour".into());
        h
    }

    fn plain(s: &str) -> String {
        // Colours are off in tests unless switched on; strip them anyway.
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, 'm') => esc = false,
                (true, _) => {}
                (false, c) => out.push(c),
            }
        }
        out
    }

    #[test]
    fn the_test_clock_is_a_friday_noon() {
        let t = civil(NOON, UTC);
        assert_eq!((t.month, t.mday, WEEKDAYS[t.weekday], t.hour, t.minute), (12, 18, "Fri", 12, 0));
    }

    #[test]
    fn times_read_as_today_a_weekday_or_a_date() {
        assert_eq!(clock_text(NOON + 2 * HOUR, NOON, UTC), "14:00");
        assert_eq!(clock_text(NOON + 2 * HOUR, NOON, Zone::Fixed(3600)), "15:00", "the zone moves the hour");
        assert_eq!(clock_text(NOON + 24 * HOUR, NOON, UTC), "Sat 12:00");
        assert_eq!(clock_text(NOON + 6 * 24 * HOUR, NOON, UTC), "Thu 12:00");
        assert_eq!(clock_text(NOON + 8 * 24 * HOUR, NOON, UTC), "Dec 26 12:00");
        assert_eq!(clock_text(NOON + 14 * 24 * HOUR, NOON, UTC), "Jan 1 12:00");
        // Midnight is another day even an hour away.
        assert_eq!(clock_text(NOON + 12 * HOUR + 30 * MINUTE_MS, NOON + 11 * HOUR, UTC), "Sat 00:30");
        assert_eq!(countdown_text(NOON + HOUR + 12 * MINUTE_MS, NOON), "in 1h 12m");
        assert_eq!(countdown_text(NOON + 45 * MINUTE_MS - 1, NOON), "in 45m", "rounded up to the minute");
        assert_eq!(countdown_text(NOON + 2 * HOUR, NOON), "in 2h");
        assert_eq!(countdown_text(NOON + 51 * HOUR, NOON), "in 2d 3h");
        assert_eq!(countdown_text(NOON - 1, NOON), "now");
    }

    #[test]
    fn windows_with_and_without_a_percentage() {
        let now = NOON;
        let w = window("five_hour", Some(42.4), LimitStatus::Allowed, Some(now + 2 * HOUR));
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "5-hour|42% used|resets 14:00 (in 2h)");
        let w = window("seven_day", Some(90.0), LimitStatus::Warning, Some(now + 3 * 24 * HOUR));
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "weekly|90% used, near the limit|resets Mon 12:00 (in 3d)");
        // No number given: the status alone, never a made-up percentage.
        let w = window("five_hour", None, LimitStatus::Allowed, None);
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "5-hour|ok|");
        let w = window("five_hour", None, LimitStatus::Rejected, Some(now + HOUR));
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "5-hour|limit reached|resets 13:00 (in 1h)");
        let w = window("primary", None, LimitStatus::Unknown, None);
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "primary|no figure given|");
        // A window whose reset passed says so instead of its old number.
        let w = window("five_hour", Some(97.0), LimitStatus::Warning, Some(now - HOUR));
        assert_eq!(plain(&window_cells(&w, now, UTC).join("|")), "5-hour|reset at 11:00, nothing known since|");
        // Never 100% unless the provider says the limit is reached; a sliver is not 0%.
        assert_eq!(pct_text(99.7, LimitStatus::Warning), "99%");
        assert_eq!(pct_text(100.0, LimitStatus::Rejected), "100%");
        assert_eq!(pct_text(0.2, LimitStatus::Allowed), "<1%");
        assert_eq!(pct_text(0.0, LimitStatus::Allowed), "0%");

        let lines = meter_lines(&UsageMeter::Windows { windows: vec![window("five_hour", Some(5.0), LimitStatus::Allowed, None), window("seven_day", None, LimitStatus::Warning, None)] }, false, now, UTC);
        assert_eq!(lines.iter().map(|l| plain(l)).collect::<Vec<_>>(), ["5-hour  5% used", "weekly  near the limit"], "aligned");
    }

    #[test]
    fn metered_and_unknown_meters() {
        let m = UsageMeter::Metered {
            input_tokens: 12_300,
            output_tokens: 4_100,
            cached_tokens: 0,
            spent_micro_usd: Some(1_240_000),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: Some(8_760_000),
            credit_limit_micro_usd: Some(10_000_000),
        };
        let lines: Vec<String> = meter_lines(&m, false, NOON, UTC).iter().map(|l| plain(l)).collect();
        assert_eq!(lines, ["$1.24 spent (the provider's figure)", "$8.76 of $10.00 credits left"]);
        let lines: Vec<String> = meter_lines(&m, true, NOON, UTC).iter().map(|l| plain(l)).collect();
        assert_eq!(lines[2], "12.3k tokens in · 4.1k out", "tokens with -v");
        let bare = UsageMeter::Metered { input_tokens: 10, output_tokens: 5, cached_tokens: 2, spent_micro_usd: None, cost_source: CostSource::None, credits_left_micro_usd: None, credit_limit_micro_usd: None };
        assert_eq!(plain(&meter_lines(&bare, false, NOON, UTC)[0]), "10 tokens in · 5 out · 2 cached · no price known");
        let est = UsageMeter::Metered { input_tokens: 0, output_tokens: 0, cached_tokens: 0, spent_micro_usd: Some(3_500), cost_source: CostSource::Estimate, credits_left_micro_usd: None, credit_limit_micro_usd: None };
        assert_eq!(plain(&meter_lines(&est, false, NOON, UTC)[0]), "$0.0035 spent (estimate from list prices)");
        let unknown = UsageMeter::Unknown { turns_5h: 1, note: Some("xAI reports no limits".into()) };
        assert_eq!(meter_lines(&unknown, false, NOON, UTC).iter().map(|l| plain(l)).collect::<Vec<_>>(), ["1 turn in the last 5 h (estimate)", "xAI reports no limits"]);
    }

    #[test]
    fn holds_in_a_few_words_and_in_full() {
        let now = NOON;
        let h = limit_hold(Some(now + 2 * HOUR));
        assert_eq!(hold_label(&h, now, UTC), "waiting until 14:00");
        let mut q = h.clone();
        q.queue(MessageId::new());
        q.queue(MessageId::new());
        assert_eq!(hold_detail(&q, AgentSpend::default(), None, now, UTC), "waiting for Claude's 5-hour limit · resumes at 14:00 (in 2h) · 2 messages queued");
        let weekly = UsageHold { window: Some("seven_day".into()), reason: HoldReason::PauseOnWarning, until_ms: Some(now + 51 * HOUR), ..h.clone() };
        assert_eq!(hold_label(&weekly, now, UTC), "paused until Sun 15:00");
        assert_eq!(hold_detail(&weekly, AgentSpend::default(), None, now, UTC), "paused near Claude's weekly limit · resumes Sun 15:00 (in 2d 3h)");
        // Past its reset: the timer resumes it within a minute.
        assert_eq!(hold_label(&limit_hold(Some(now - 1)), now, UTC), "resuming");
        // Refused again too often, or no reset time: only the owner continues it.
        let tired = UsageHold { rehold_count: MAX_AUTO_REHOLDS, ..h.clone() };
        assert_eq!(hold_label(&tired, now, UTC), "waiting for you");
        assert!(hold_detail(&tired, AgentSpend::default(), None, now, UTC).ends_with("still refused after 3 tries: waiting for you"));
        let open = UsageHold { window: None, ..limit_hold(None) };
        assert_eq!(hold_detail(&open, AgentSpend::default(), None, now, UTC), "waiting for Claude's limit · no reset time given: waiting for you");
        let chatgpt = UsageHold { provider: ProviderId::OpenAi, ..h.clone() };
        assert!(hold_detail(&chatgpt, AgentSpend::default(), None, now, UTC).starts_with("waiting for ChatGPT's 5-hour limit"));

        // Caps: the cap and what was spent, from the agent's own numbers, else the note.
        let mut cap = UsageHold::new(ProviderId::OpenRouter, "default", HoldReason::SpendCap, now);
        cap.note = Some("Stopped at its swarm's $20.00 cap: $20.10 spent".into());
        let spent = AgentSpend { micro_usd: 5_030_000, estimated: false, turns: 9 };
        assert_eq!(hold_label(&cap, now, UTC), "stopped at its cap");
        assert_eq!(hold_detail(&cap, spent, Some(5_000_000), now, UTC), "stopped at its $5.00 cap ($5.03 spent)");
        assert_eq!(hold_detail(&cap, spent, None, now, UTC), "stopped at its swarm's $20.00 cap: $20.10 spent");
        cap.note = None;
        assert_eq!(hold_detail(&cap, spent, Some(10_000_000), now, UTC), "stopped at its dollar cap ($5.03 spent); the cap is now $10.00");
    }

    #[test]
    fn agent_ls_shows_a_waiting_agent_by_its_reset() {
        let mut a = agent("coder", ProviderId::ClaudeCode);
        assert_eq!(plain(&agent_state(&a, NOON, UTC)), "idle");
        a.meta.hold = Some(limit_hold(Some(NOON + 2 * HOUR)));
        assert_eq!(plain(&agent_state(&a, NOON, UTC)), "waiting until 14:00");
        assert_eq!(plain(&agent_dot(&a)), "●");
        a.state = AgentState::Thinking;
        assert_eq!(plain(&agent_state(&a, NOON, UTC)), "thinking · waiting until 14:00", "still busy: its state first");
    }

    #[test]
    fn amounts_of_a_cap() {
        assert_eq!(parse_amount("5"), Ok(Some(5_000_000)));
        assert_eq!(parse_amount("$12.50"), Ok(Some(12_500_000)));
        assert_eq!(parse_amount(" 1,000 "), Ok(Some(1_000_000_000)));
        assert_eq!(parse_amount("0.5"), Ok(Some(500_000)));
        for none in ["none", "NONE", "off", "clear"] {
            assert_eq!(parse_amount(none), Ok(None), "{none}");
        }
        assert!(parse_amount("0").unwrap_err().contains("$0.00 cap"));
        assert!(parse_amount("").unwrap_err().contains("quote it"), "a shell that ate `$5`");
        assert!(parse_amount("-5").unwrap_err().contains("positive"));
        assert!(parse_amount("5 USD").unwrap_err().contains("not an amount of dollars"));
        assert!(parse_amount("1.0000001").is_err());
    }

    #[test]
    fn one_waiting_thing_is_picked_several_are_not() {
        let a = AgentId::new();
        let b = AgentId::new();
        assert_eq!(pick_target(&[]), Target::Nothing);
        let limit = limit_hold(Some(NOON + HOUR));
        // Every agent waiting for Claude's limit: the account's hold.
        assert_eq!(pick_target(&[(a, &limit), (b, &limit)]), Target::Provider(ProviderId::ClaudeCode));
        assert_eq!(pick_target(&[(a, &limit)]), Target::Provider(ProviderId::ClaudeCode));
        let cap = UsageHold::new(ProviderId::OpenRouter, "default", HoldReason::SpendCap, NOON);
        assert_eq!(pick_target(&[(b, &cap)]), Target::Agent(b));
        assert_eq!(pick_target(&[(a, &limit), (b, &cap)]), Target::Several);
        let other = UsageHold { provider: ProviderId::OpenAi, ..limit.clone() };
        assert_eq!(pick_target(&[(a, &limit), (b, &other)]), Target::Several);
    }

    #[test]
    fn swarms_are_named_by_their_root() {
        let lead = agent("lead", ProviderId::OpenRouter);
        let mut child = agent("child", ProviderId::OpenRouter);
        child.meta.parent = Some(lead.id);
        let mut grandchild = agent("grandchild", ProviderId::OpenRouter);
        grandchild.meta.parent = Some(child.id);
        let gone = AgentId::new();
        let mut orphan = agent("orphan", ProviderId::OpenRouter);
        orphan.meta.parent = Some(gone);
        let all = vec![lead.clone(), child.clone(), grandchild.clone(), orphan.clone()];
        assert_eq!(swarm_root(&all, grandchild.id), lead.id);
        assert_eq!(swarm_root(&all, lead.id), lead.id);
        assert_eq!(swarm_root(&all, orphan.id), gone, "a parent no longer listed still names the swarm");
    }

    #[test]
    fn the_whole_page_with_holds_spend_and_caps() {
        let now = NOON;
        let mut coder = agent("coder", ProviderId::ClaudeCode);
        coder.meta.hold = Some(limit_hold(Some(now + 2 * HOUR)));
        let mut api = agent("api", ProviderId::OpenRouter);
        api.meta.spend = AgentSpend { micro_usd: 5_030_000, estimated: false, turns: 12 };
        let mut cap_hold = UsageHold::new(ProviderId::OpenRouter, "default", HoldReason::SpendCap, now - 30 * MINUTE_MS);
        cap_hold.note = Some(usage_cap_note());
        api.meta.hold = Some(cap_hold.clone());
        let mut helper = agent("helper", ProviderId::OpenRouter);
        helper.meta.parent = Some(api.id);
        let quiet = agent("quiet", ProviderId::ClaudeCode);
        let agents = vec![coder.clone(), api.clone(), helper.clone(), quiet.clone()];
        let mut caps = SpendCaps { default_micro_usd: Some(2_000_000), ..Default::default() };
        caps.agents.insert(api.id, 5_000_000);
        caps.swarms.insert(api.id, 20_000_000);
        let status = UsageStatus {
            providers: vec![
                UsageReport {
                    provider: ProviderId::OpenRouter,
                    account: "default".into(),
                    meter: UsageMeter::Metered { input_tokens: 1, output_tokens: 1, cached_tokens: 0, spent_micro_usd: Some(5_030_000), cost_source: CostSource::Provider, credits_left_micro_usd: None, credit_limit_micro_usd: None },
                    source: mlc_protocol::MeterSource::Stream,
                    observed_ms: now - 5 * MINUTE_MS,
                },
                UsageReport {
                    provider: ProviderId::ClaudeCode,
                    account: SUBSCRIPTION.into(),
                    meter: UsageMeter::Windows {
                        windows: vec![window("five_hour", None, LimitStatus::Rejected, Some(now + 2 * HOUR)), window("seven_day", Some(61.0), LimitStatus::Allowed, Some(now + 72 * HOUR))],
                    },
                    source: mlc_protocol::MeterSource::Stream,
                    observed_ms: now - HOUR,
                },
            ],
            agents: vec![
                AgentUsage { agent: coder.id, spend: AgentSpend::default(), hold: coder.meta.hold.clone(), cap_micro_usd: Some(2_000_000) },
                AgentUsage { agent: api.id, spend: api.meta.spend, hold: Some(cap_hold), cap_micro_usd: Some(5_000_000) },
                AgentUsage { agent: helper.id, spend: AgentSpend::default(), hold: None, cap_micro_usd: Some(2_000_000) },
                AgentUsage { agent: quiet.id, spend: AgentSpend::default(), hold: None, cap_micro_usd: Some(2_000_000) },
            ],
            caps,
            pause_on_warning: true,
            pause_at_pct: Some(90),
        };
        let page = plain(&render(&status, &agents, false, now, UTC));
        let line = |needle: &str| page.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle} in\n{page}")).to_string();
        // Subscriptions first.
        assert!(page.find("Claude · subscription").unwrap() < page.find("OpenRouter · key default").unwrap(), "{page}");
        assert!(line("Claude · subscription").contains("updated 1h ago"), "{page}");
        assert!(line("5-hour").contains("limit reached") && line("5-hour").contains("resets 14:00 (in 2h)"), "{page}");
        assert!(line("weekly").contains("61% used") && line("weekly").contains("resets Mon 12:00 (in 3d)"), "{page}");
        assert!(line("$5.03 spent").contains("the provider's figure"), "{page}");
        // Agents: the waiting ones first, with what they wait for; a quiet subscription agent has no row.
        let coder_row = line(&format!("ag_{}", coder.id));
        assert!(coder_row.contains("subscription") && coder_row.contains("waiting for Claude's 5-hour limit · resumes at 14:00 (in 2h)"), "{coder_row}");
        assert!(!coder_row.contains("$2.00"), "a subscription that spends nothing shows no cap: {coder_row}");
        let api_row = line(&format!("ag_{}", api.id));
        assert!(api_row.contains("$5.03") && api_row.contains("$5.00") && api_row.contains("stopped at its $5.00 cap ($5.03 spent)"), "{api_row}");
        let helper_row = line(&format!("ag_{}", helper.id));
        assert!(helper_row.contains("$2.00 (default)") && helper_row.contains("idle"), "{helper_row}");
        assert!(!page.contains(&format!("ag_{}", quiet.id)), "{page}");
        assert!(page.find(&format!("ag_{}", coder.id)).unwrap() < page.find(&format!("ag_{}", api.id)).unwrap(), "longest waiting first");
        // Caps and pause.
        let cap_line = |head: &str| page.lines().find(|l| l.trim_start().starts_with(head)).unwrap_or_else(|| panic!("{head} in\n{page}")).to_string();
        assert!(cap_line("default ").contains("$2.00") && cap_line("default ").contains("every agent on an API key without its own"), "{page}");
        assert!(cap_line("@api ").contains("$5.00") && cap_line("@api ").contains("its own · $5.03 spent"), "{page}");
        assert!(cap_line("swarm @api").contains("$20.00") && cap_line("swarm @api").contains("@api and every agent it spawned · $5.03 spent"), "{page}");
        assert!(line("Pause on warning:").contains("on at 90%"), "{page}");
        assert!(page.contains("mlc usage resume <agent>"), "{page}");

        // Nothing at all yet.
        let empty = plain(&render(&UsageStatus::default(), &[], false, now, UTC));
        assert!(empty.contains("No limits or spend seen yet") && empty.contains("No agent has spent anything") && empty.contains("Caps: none"), "{empty}");
        assert!(empty.contains("Pause on warning: off"), "{empty}");
        assert!(!empty.contains("mlc usage resume"), "{empty}");
    }

    fn usage_cap_note() -> String {
        mlc_protocol::usage::cap_notice(5_000_000, 5_030_000)
    }

    #[test]
    fn status_has_a_line_per_subscription_and_one_for_other_waits() {
        let now = NOON;
        let mut coder = agent("coder", ProviderId::ClaudeCode);
        coder.meta.hold = Some(limit_hold(Some(now + 2 * HOUR)));
        let mut coder2 = agent("coder2", ProviderId::ClaudeCode);
        coder2.meta.hold = Some(limit_hold(Some(now + 2 * HOUR)));
        let mut api = agent("api", ProviderId::OpenRouter);
        api.meta.hold = Some(UsageHold::new(ProviderId::OpenRouter, "default", HoldReason::SpendCap, now));
        let agents = vec![coder, coder2, api];
        let status = UsageStatus {
            providers: vec![
                UsageReport {
                    provider: ProviderId::ClaudeCode,
                    account: SUBSCRIPTION.into(),
                    meter: UsageMeter::Windows { windows: vec![window("five_hour", None, LimitStatus::Rejected, Some(now + 2 * HOUR)), window("seven_day", Some(90.0), LimitStatus::Warning, Some(now + 24 * HOUR))] },
                    source: mlc_protocol::MeterSource::Stream,
                    observed_ms: now,
                },
                UsageReport { provider: ProviderId::OpenAi, account: SUBSCRIPTION.into(), meter: UsageMeter::Unknown { turns_5h: 3, note: None }, source: mlc_protocol::MeterSource::Estimate, observed_ms: now },
                // Not a subscription: no line of its own.
                UsageReport { provider: ProviderId::Xai, account: "work".into(), meter: UsageMeter::Unknown { turns_5h: 3, note: None }, source: mlc_protocol::MeterSource::Estimate, observed_ms: now },
            ],
            ..Default::default()
        };
        let lines: Vec<String> = status_lines(Some(&status), &agents, now, UTC).iter().map(|l| plain(l)).collect();
        assert_eq!(
            lines,
            [
                "● ChatGPT: 3 turns in the last 5 h (estimate)",
                "● Claude: 5-hour limit reached (resets 14:00), weekly 90% near the limit (resets Sat 12:00) · 2 agents waiting until 14:00 (mlc usage)",
                "● 1 agent waiting: @api stopped at its cap (mlc usage)",
            ]
        );
        // Without usage.v1 the holds still show.
        let lines: Vec<String> = status_lines(None, &agents, now, UTC).iter().map(|l| plain(l)).collect();
        assert_eq!(lines[0], "● Claude: no limits seen yet · 2 agents waiting until 14:00 (mlc usage)");
        assert!(status_lines(None, &[], now, UTC).is_empty());
    }
}
