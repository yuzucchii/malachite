//! Provider limits in a turn (docs/specs/usage.md §4). A limit that lasts longer than a retry (a rate-limit hint over
//! [`HOLD_AFTER_MS`], or a request refused after the provider said a window is at its limit) ends the turn Complete
//! with a notice ("Paused: Claude's 5-hour limit. Resumes at 2:00 pm.") and asks the daemon to hold the agent until the
//! reset ([`AgentEnv::limit_reached`](crate::AgentEnv::limit_reached)). No retries are spent on it. Short hints keep
//! the chat loop's retry policy.

use crate::env::HoldRequest;
use mlc_llm::LlmError;
use mlc_protocol::cron::CivilTime;
use mlc_protocol::usage::{window_label, HoldReason, UsageMeter, UsageWindow, HOLD_AFTER_MS};
use mlc_protocol::ProviderId;

/// A reset time this close to a window's own reset names that window in the notice.
const WINDOW_MATCH_MS: u64 = 15 * 60 * 1000;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// What one agent's provider said about its limits: this turn's meters, and the last windows it saw.
#[derive(Debug, Default)]
pub(crate) struct Limits {
    /// The windows of the latest windows meter (kept across turns), to name the window a bare rate limit refers to.
    last_windows: Vec<UsageWindow>,
    /// This turn's latest windows meter says a window is at its limit: the hold that asks for.
    rejected: Option<HoldRequest>,
}

impl Limits {
    /// Forget what the last turn's meters said (the last windows stay, for their labels).
    pub fn begin_turn(&mut self) { self.rejected = None; }

    /// A meter of this turn. The latest windows meter decides whether a window is at its limit.
    pub fn observe(&mut self, provider: &ProviderId, meter: &UsageMeter) {
        if let UsageMeter::Windows { windows } = meter {
            self.rejected = rejected_hold(provider, windows);
            if !windows.is_empty() {
                self.last_windows = windows.clone();
            }
        }
    }

    /// The hold this turn's meters ask for when the turn fails: a window is at its limit.
    pub fn rejected(&self) -> Option<HoldRequest> { self.rejected.clone() }

    /// The hold a failed request asks for: a limit error after a window said it is at its limit (until that window's
    /// reset), or a rate limit whose hint is longer than [`HOLD_AFTER_MS`] (until now + the hint). `None`: the error
    /// keeps its usual handling (short hints are retried).
    pub fn hold_for(&self, provider: &ProviderId, err: &LlmError, now_ms: u64) -> Option<HoldRequest> {
        let hint = match err {
            LlmError::RateLimited { retry_after_ms, .. } => *retry_after_ms,
            LlmError::Http { status: 429, .. } => None,
            _ => return None,
        };
        let long = hint.filter(|ms| *ms > HOLD_AFTER_MS).map(|ms| now_ms.saturating_add(ms));
        if let Some(mut req) = self.rejected.clone() {
            if req.until_ms.is_none() {
                req.until_ms = long;
            }
            return Some(req);
        }
        let until = long?;
        Some(HoldRequest { provider: provider.clone(), until_ms: Some(until), window: self.window_resetting_at(until), reason: HoldReason::LimitReached, note: None })
    }

    /// The label of the last seen window that resets at about `until` (a ChatGPT 429 carries the reset, not the window).
    fn window_resetting_at(&self, until: u64) -> Option<String> {
        self.last_windows
            .iter()
            .filter(|w| w.resets_at_ms.is_some_and(|t| t.abs_diff(until) <= WINDOW_MATCH_MS))
            .max_by(|a, b| a.status.severity().cmp(&b.status.severity()).then(a.used_pct.unwrap_or(-1.0).total_cmp(&b.used_pct.unwrap_or(-1.0))))
            .map(label_of)
    }
}

fn label_of(w: &UsageWindow) -> String {
    if w.label.trim().is_empty() { window_label(&w.id, w.window_minutes) } else { w.label.clone() }
}

/// The hold a windows meter asks for when a window is at its limit: until the latest reset of the windows at their
/// limit (work continues only when all of them have reset), named after that window.
fn rejected_hold(provider: &ProviderId, windows: &[UsageWindow]) -> Option<HoldRequest> {
    let w = windows
        .iter()
        .filter(|w| w.status.is_rejected())
        .max_by(|a, b| a.resets_at_ms.unwrap_or(0).cmp(&b.resets_at_ms.unwrap_or(0)).then(a.binding.cmp(&b.binding)))?;
    Some(HoldRequest { provider: provider.clone(), until_ms: w.resets_at_ms, window: Some(label_of(w)), reason: HoldReason::LimitReached, note: None })
}

/// Who a person pays for a provider, in usage words: "Claude" (Claude Code), "ChatGPT" (the ChatGPT sign-in), else
/// the provider's own name.
fn payer_name(provider: &ProviderId) -> String {
    match provider {
        ProviderId::ClaudeCode => "Claude".into(),
        ProviderId::OpenAi => "ChatGPT".into(),
        other => other.display_name(),
    }
}

/// "Claude's", "Fireworks'".
fn possessive(name: &str) -> String { if name.ends_with('s') { format!("{name}'") } else { format!("{name}'s") } }

/// The notice that ends a turn held at a limit: "Paused: Claude's 5-hour limit. Resumes at 2:00 pm." (local time).
pub(crate) fn notice(req: &HoldRequest, now_ms: u64) -> String { notice_in(req, now_ms, local_offset_secs) }

fn notice_in(req: &HoldRequest, now_ms: u64, offset: impl Fn(u64) -> i64) -> String {
    let who = possessive(&payer_name(&req.provider));
    let what = match req.window.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => format!("{who} {w} limit"),
        None => format!("{who} limit"),
    };
    let when = match req.until_ms {
        // The daemon resumes a minute after the reset.
        Some(t) if t <= now_ms => "Resumes in about a minute.".to_string(),
        Some(t) => {
            let clock = clock_text(t, now_ms, &offset);
            if day(t, offset(t)) == day(now_ms, offset(now_ms)) { format!("Resumes at {clock}.") } else { format!("Resumes {clock}.") }
        }
        None => "No reset time was given: Resume now to try again.".to_string(),
    };
    format!("Paused: {what}. {when}")
}

/// End a turn with a notice: in italics, after the text so far.
pub(crate) fn notice_text(text_so_far: &str, notice: &str) -> String {
    let notice = notice.trim();
    let sentence = if notice.ends_with(['.', '!', '?', ')']) { notice.to_string() } else { format!("{notice}.") };
    if text_so_far.trim().is_empty() { format!("_({sentence})_") } else { format!("\n\n_({sentence})_") }
}

/// Does this text of a stored answer end with a notice that its turn stopped before the request was finished: a limit, a
/// cap, a pause ([`notice_text`]), a wait for the owner, or no steps left?
pub(crate) fn cut_off(text: &str) -> bool {
    text.trim_end().strip_suffix(")_").and_then(|t| t.rsplit_once("_(")).is_some_and(|(_, n)| ["Paused", "Stopped a", "Waiting for you:"].iter().any(|w| n.starts_with(w)))
}

fn secs(ms: u64) -> i64 { i64::try_from(ms / 1000).unwrap_or(i64::MAX / 2) }

fn day(ms: u64, offset: i64) -> i64 { secs(ms).saturating_add(offset).div_euclid(86_400) }

/// "2:00 pm" today, "Fri 2:00 pm" within six days, else "Dec 26, 2:00 pm" (as the app shows reset times).
fn clock_text(at: u64, now: u64, offset: &impl Fn(u64) -> i64) -> String {
    let off = offset(at);
    let t = CivilTime::from_unix(secs(at), off);
    let (hour, half) = match t.hour {
        0 => (12, "am"),
        h @ 1..=11 => (h, "am"),
        12 => (12, "pm"),
        h => (h - 12, "pm"),
    };
    let time = format!("{hour}:{:02} {half}", t.minute);
    match day(at, off) - day(now, offset(now)) {
        0 => time,
        -6..=6 => format!("{} {time}", WEEKDAYS[t.weekday as usize % 7]),
        _ => format!("{} {}, {time}", MONTHS[(t.month as usize + 11) % 12], t.day),
    }
}

/// Seconds east of UTC on this Mac at `at_ms` (0 when the zone cannot be read).
fn local_offset_secs(at_ms: u64) -> i64 {
    #[cfg(unix)]
    {
        let t = secs(at_ms) as libc::time_t;
        // SAFETY: `tm` is plain data, so all zeroes is a valid value.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the call; `localtime_r` only writes into `tm`, which we own.
        if !unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return tm.tm_gmtoff as i64;
        }
    }
    let _ = at_ms;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::usage::LimitStatus;

    const H: u64 = 3_600_000;
    /// Thu 2026-12-17 10:00 UTC.
    const NOW: u64 = 1_797_501_600_000;

    fn utc(_: u64) -> i64 { 0 }

    fn window(id: &str, status: LimitStatus, resets: Option<u64>) -> UsageWindow {
        UsageWindow { resets_at_ms: resets, ..UsageWindow::new(id, status) }
    }

    fn hold(provider: ProviderId, window: Option<&str>, until: Option<u64>) -> HoldRequest {
        HoldRequest { provider, until_ms: until, window: window.map(String::from), reason: HoldReason::LimitReached, note: None }
    }

    #[test]
    fn the_notice_names_who_which_window_and_when() {
        assert_eq!(CivilTime::from_unix(secs(NOW), 0), CivilTime::new(2026, 12, 17, 10, 0));
        let claude = |w, t| notice_in(&hold(ProviderId::ClaudeCode, w, t), NOW, utc);
        assert_eq!(claude(Some("5-hour"), Some(NOW + 4 * H)), "Paused: Claude's 5-hour limit. Resumes at 2:00 pm.");
        assert_eq!(claude(Some("weekly"), Some(NOW + 24 * H)), "Paused: Claude's weekly limit. Resumes Fri 10:00 am.");
        assert_eq!(claude(Some("weekly"), Some(NOW + 9 * 24 * H)), "Paused: Claude's weekly limit. Resumes Dec 26, 10:00 am.");
        assert_eq!(claude(None, Some(NOW + 14 * H)), "Paused: Claude's limit. Resumes Fri 12:00 am.");
        assert_eq!(claude(Some(" "), Some(NOW - 1000)), "Paused: Claude's limit. Resumes in about a minute.");
        assert_eq!(claude(Some("5-hour"), None), "Paused: Claude's 5-hour limit. No reset time was given: Resume now to try again.");
        let gpt = notice_in(&hold(ProviderId::OpenAi, Some("weekly"), Some(NOW + 2 * H + 90_000)), NOW, utc);
        assert_eq!(gpt, "Paused: ChatGPT's weekly limit. Resumes at 12:01 pm.");
        let custom = notice_in(&hold(ProviderId::Custom("Fireworks".into()), None, Some(NOW + 3 * H)), NOW, utc);
        assert_eq!(custom, "Paused: Fireworks' limit. Resumes at 1:00 pm.");
        // In New York the same reset is 9:00 am, and 10:00 UTC is still the same day.
        let ny = notice_in(&hold(ProviderId::ClaudeCode, Some("5-hour"), Some(NOW + 4 * H)), NOW, |_| -5 * 3600);
        assert_eq!(ny, "Paused: Claude's 5-hour limit. Resumes at 9:00 am.");
        // The local clock is read (any zone gives a sentence of this shape).
        let local = notice(&hold(ProviderId::ClaudeCode, Some("5-hour"), Some(NOW + 4 * H)), NOW);
        assert!(local.starts_with("Paused: Claude's 5-hour limit. Resumes ") && (local.ends_with(" pm.") || local.ends_with(" am.")), "{local}");
    }

    #[test]
    fn notices_end_the_text_in_italics() {
        assert_eq!(notice_text("", "Stopped at its $5.00 cap: $5.03 spent"), "_(Stopped at its $5.00 cap: $5.03 spent.)_");
        assert_eq!(notice_text("Half done", "Paused: Claude's limit. Resumes at 2:00 pm."), "\n\n_(Paused: Claude's limit. Resumes at 2:00 pm.)_");
    }

    #[test]
    fn a_stored_answer_says_that_its_turn_was_cut_off() {
        for notice in ["Stopped at its $5.00 cap: $5.03 spent", "Paused: Claude's limit. Resumes at 2:00 pm.", "Paused: the provider broke off (transport: reset). Resumes at 2:00 pm.", "Stopped after 64 steps. Send a message to continue.", mlc_protocol::skills::hold::WAITING_NOTICE] {
            assert!(cut_off(&notice_text("", notice)) && cut_off(&notice_text("Half done", notice)), "{notice}");
        }
        assert!(!cut_off("Done.") && !cut_off("Paused: no.") && !cut_off("Done.\n\n_(A file the model produced could not be saved.)_"));
    }

    #[test]
    fn a_long_hint_holds_and_a_short_one_is_retried() {
        let mut l = Limits::default();
        let p = ProviderId::OpenAi;
        let rl = |ms: Option<u64>| LlmError::RateLimited { message: "slow down".into(), retry_after_ms: ms };
        assert_eq!(l.hold_for(&p, &rl(Some(5_000)), NOW), None);
        assert_eq!(l.hold_for(&p, &rl(Some(HOLD_AFTER_MS)), NOW), None, "over 120 s, not at it");
        assert_eq!(l.hold_for(&p, &rl(None), NOW), None);
        assert_eq!(l.hold_for(&p, &LlmError::Transport("reset".into()), NOW), None);
        assert_eq!(l.hold_for(&p, &rl(Some(3 * H)), NOW), Some(hold(p.clone(), None, Some(NOW + 3 * H))));
        // A window seen earlier that resets then names it.
        let mut weekly = window("secondary", LimitStatus::Warning, Some(NOW + 3 * H - 40_000));
        weekly.label = "weekly".into();
        l.observe(&p, &UsageMeter::Windows { windows: vec![window("primary", LimitStatus::Allowed, Some(NOW + H)), weekly] });
        l.begin_turn();
        assert_eq!(l.hold_for(&p, &rl(Some(3 * H)), NOW).unwrap().window.as_deref(), Some("weekly"));
        assert_eq!(l.hold_for(&p, &rl(Some(5 * H)), NOW).unwrap().window, None, "no window resets then");
    }

    #[test]
    fn a_window_at_its_limit_makes_a_limit_error_a_hold() {
        let mut l = Limits::default();
        let p = ProviderId::ClaudeCode;
        let five = window("five_hour", LimitStatus::Rejected, Some(NOW + 2 * H));
        let week = window("seven_day", LimitStatus::Rejected, Some(NOW + 50 * H));
        l.observe(&p, &UsageMeter::Windows { windows: vec![five.clone(), window("seven_day", LimitStatus::Allowed, Some(NOW + 50 * H))] });
        assert_eq!(l.rejected(), Some(hold(p.clone(), Some("5-hour"), Some(NOW + 2 * H))));
        let none = LlmError::RateLimited { message: "x".into(), retry_after_ms: None };
        let short = LlmError::RateLimited { message: "x".into(), retry_after_ms: Some(5_000) };
        assert_eq!(l.hold_for(&p, &none, NOW), l.rejected());
        assert_eq!(l.hold_for(&p, &short, NOW), l.rejected(), "the window's reset wins over a short hint");
        assert_eq!(l.hold_for(&p, &LlmError::Http { status: 429, body: String::new() }, NOW), l.rejected());
        assert_eq!(l.hold_for(&p, &LlmError::Transport("gone".into()), NOW), None, "only a limit error");
        // Both at their limit: work continues when both have reset.
        l.observe(&p, &UsageMeter::Windows { windows: vec![five.clone(), week] });
        assert_eq!(l.rejected(), Some(hold(p.clone(), Some("weekly"), Some(NOW + 50 * H))));
        // No reset time: a long hint gives one.
        l.observe(&p, &UsageMeter::Windows { windows: vec![window("five_hour", LimitStatus::Rejected, None)] });
        assert_eq!(l.hold_for(&p, &LlmError::RateLimited { message: "x".into(), retry_after_ms: Some(3 * H) }, NOW).unwrap().until_ms, Some(NOW + 3 * H));
        assert_eq!(l.hold_for(&p, &none, NOW), Some(hold(p.clone(), Some("5-hour"), None)));
        // A later meter that says the windows are fine again clears it; dollars and estimates do not change it.
        l.observe(&p, &UsageMeter::Windows { windows: vec![window("five_hour", LimitStatus::Rejected, Some(NOW + H))] });
        l.observe(&p, &UsageMeter::Unknown { turns_5h: 3, note: None });
        assert!(l.rejected().is_some());
        l.observe(&p, &UsageMeter::Windows { windows: vec![window("five_hour", LimitStatus::Allowed, Some(NOW + H))] });
        assert_eq!(l.rejected(), None);
        assert_eq!(l.hold_for(&p, &none, NOW), None);
        l.observe(&p, &UsageMeter::Windows { windows: vec![five] });
        l.begin_turn();
        assert_eq!(l.rejected(), None, "a new turn starts clean");
    }
}
