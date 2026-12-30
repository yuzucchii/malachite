//! Usage meters from what providers already send with each request (docs/specs/usage.md §2, §3), and the one place
//! their units are normalised: percentages go through [`mlc_protocol::usage::pct_from_percent`], reset times become
//! epoch milliseconds ([`epoch_ms`], [`reset_at_ms`]), waits become milliseconds from now ([`wait_until_ms`]) and
//! dollars become micro-dollars ([`usd_to_micro`]).
//!
//! * ChatGPT sign-in: the `x-codex-{primary,secondary}-{used-percent,window-minutes,reset-at}` response headers
//!   ([`codex_from_headers`]), the `codex.rate_limits` stream event ([`codex_from_event`]) and the reset of a
//!   `usage_limit_reached` refusal ([`codex_retry_after_ms`]), and the answer of `GET /wham/usage`
//!   ([`codex_from_usage`]). All undocumented (the open-source Codex client reads them), so every field is optional and
//!   junk is skipped.
//! * OpenRouter: `usage.cost` in the last chunk ([`openrouter_cost`]), the `X-RateLimit-*` headers of a 429
//!   ([`openrouter_rate_limit`]) and the answer of `GET /key` ([`openrouter_key`]).
//!
//! Nothing here reads, keeps or logs account ids, tokens or key values.

use mlc_protocol::usage::{CostSource, LimitStatus, UsageMeter, UsageWindow, pct_from_percent, window_label};
use reqwest::header::HeaderMap;
use serde_json::Value;

/// A ChatGPT window this full (percent) is near its limit ([`LimitStatus::Warning`]). The backend sends no status of
/// its own; Claude's CLI sends one, and this keeps "near the limit" (and pause-on-warning) about as late for both.
pub const CODEX_WARNING_PCT: f32 = 90.0;

/// A reset further away than this is not believed (no provider window is longer than a week): it gives no wait.
pub const MAX_RESET_AHEAD_MS: u64 = 8 * 24 * 60 * 60 * 1000;

/// The limit family of the plain `x-codex-*` headers. A model with its own limit has a family of its own.
const CODEX_FAMILY: &str = "codex";

// ───────────────────────────────── units ──────────────────────────────────────

/// Dollars as micro-dollars, rounded to the nearest. `None` for a negative amount, NaN or infinity.
pub fn usd_to_micro(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let micro = (usd * 1_000_000.0).round();
    (micro < u64::MAX as f64).then_some(micro as u64)
}

/// An absolute time as epoch milliseconds, whether it was given in epoch seconds (10 digits, the Codex headers) or
/// epoch milliseconds (13 digits, OpenRouter). `None` for zero, negative, NaN, infinity, or a number too small to be
/// either (it is then not a point in time).
pub fn epoch_ms(value: f64) -> Option<u64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    // 1e11 seconds is the year 5138 and 1e11 milliseconds is 1973: nothing a provider sends is between the two
    // readings, so the size tells the unit.
    let ms = if value >= 1e11 { value } else if value >= 1e9 { value * 1000.0 } else { return None };
    (ms < u64::MAX as f64).then_some(ms as u64)
}

/// A reset time as epoch milliseconds from a field that names a point in time but may be lenient about it: epoch
/// seconds or milliseconds ([`epoch_ms`]), else a small number read as seconds from `now_ms`.
pub fn reset_at_ms(value: f64, now_ms: u64) -> Option<u64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    epoch_ms(value).or_else(|| in_seconds_ms(value, now_ms))
}

/// `now_ms` plus `seconds` (a relative reset such as `resets_in_seconds`). `None` for zero or less, NaN or infinity.
pub fn in_seconds_ms(seconds: f64, now_ms: u64) -> Option<u64> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let ms = (seconds * 1000.0).ceil();
    (ms < u64::MAX as f64).then(|| now_ms.saturating_add(ms as u64))
}

/// How long from `now_ms` until `at_ms`: `None` when it has passed or is further than [`MAX_RESET_AHEAD_MS`].
pub fn wait_until_ms(at_ms: u64, now_ms: u64) -> Option<u64> {
    let wait = at_ms.checked_sub(now_ms).filter(|w| *w > 0)?;
    (wait <= MAX_RESET_AHEAD_MS).then_some(wait)
}

/// The longer of two waits (the provider's `retry-after` and a reset): retrying before either says is refused again.
fn longer(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// A number given as a JSON number or a numeric string ("12.5", " 80 ", "80%").
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => parse_number(s),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

fn parse_number(s: &str) -> Option<f64> { s.trim().trim_end_matches('%').trim().parse::<f64>().ok().filter(|n| n.is_finite()) }

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim).filter(|s| !s.is_empty())
}

fn header_number(headers: &HeaderMap, name: &str) -> Option<f64> { header(headers, name).and_then(parse_number) }

fn header_bool(headers: &HeaderMap, name: &str) -> Option<bool> { header(headers, name).and_then(parse_bool) }

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Window minutes as the contract keeps them: whole, positive and within `u32`.
fn minutes(v: f64) -> Option<u32> { (v.is_finite() && v >= 1.0 && v <= u32::MAX as f64).then(|| v.round() as u32) }

// ─────────────────────────────── ChatGPT (Codex) ──────────────────────────────

/// What the ChatGPT backend says about the account's limits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexLimits {
    /// The windows reported, `primary` (usually 5 hours) before `secondary` (usually a week).
    pub windows: Vec<UsageWindow>,
    /// Bought credits, which keep requests going past a used-up window.
    pub credits: Option<CodexCredits>,
    /// The limit's own name, when the backend gives one (a model with a limit of its own).
    pub limit_name: Option<String>,
}

/// `x-codex-credits-*` or the event's `credits`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexCredits {
    pub has_credits: bool,
    pub unlimited: bool,
    /// As the backend wrote it (a count of credits, not dollars).
    pub balance: Option<String>,
}

impl CodexLimits {
    /// The meter for the stream: the windows, or `None` when no window was reported (an empty meter would only
    /// hide the account's last known windows).
    pub fn meter(&self) -> Option<UsageMeter> { (!self.windows.is_empty()).then(|| UsageMeter::Windows { windows: self.windows.clone() }) }
}

/// The status of a ChatGPT window from how full it is. A response that was served never says
/// [`LimitStatus::Rejected`], even at 100 %: bought credits carry on past it, and a refused request answers 429
/// with the reset ([`codex_retry_after_ms`]).
fn codex_status(used_pct: f32) -> LimitStatus { if used_pct >= CODEX_WARNING_PCT { LimitStatus::Warning } else { LimitStatus::Allowed } }

/// `codex_bengalfox` for `x-codex-bengalfox-*`, `codex` for the plain headers.
fn family_id(name: &str) -> String { name.trim().to_ascii_lowercase().replace('-', "_") }

/// One window, or `None` when it says nothing (0 %, no length, no reset: what the Codex client skips too).
fn codex_window(family: &str, name: Option<&str>, which: &str, used_percent: f64, mins: Option<u32>, resets_at_ms: Option<u64>) -> Option<UsageWindow> {
    if used_percent == 0.0 && mins.is_none() && resets_at_ms.is_none() {
        return None;
    }
    let used_pct = pct_from_percent(used_percent)?;
    let (id, label) = if family == CODEX_FAMILY {
        (which.to_string(), window_label(which, mins))
    } else {
        (format!("{family}_{which}"), format!("{} ({})", window_label(which, mins), name.unwrap_or(family).replace('_', " ")))
    };
    Some(UsageWindow { id, label, used_pct: Some(used_pct), status: codex_status(used_pct), resets_at_ms, window_minutes: mins, binding: false })
}

/// The account's windows from the headers of a ChatGPT response (`x-codex-primary-used-percent` and the rest).
/// Only the account's own family is read: a model with a limit of its own sends a second family that would pause
/// every ChatGPT agent if it were taken for the account's.
pub fn codex_from_headers(headers: &HeaderMap, now_ms: u64) -> CodexLimits {
    let prefix = format!("x-{CODEX_FAMILY}");
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|which| {
            let get = |field: &str| header_number(headers, &format!("{prefix}-{which}-{field}"));
            let used = get("used-percent")?;
            let mins = get("window-minutes").and_then(minutes);
            let resets = get("reset-at").and_then(|v| reset_at_ms(v, now_ms)).or_else(|| get("reset-after-seconds").and_then(|s| in_seconds_ms(s, now_ms)));
            codex_window(CODEX_FAMILY, None, which, used, mins, resets)
        })
        .collect();
    let credits = match (header_bool(headers, "x-codex-credits-has-credits"), header_bool(headers, "x-codex-credits-unlimited")) {
        (None, None) => None,
        (has, unlimited) => Some(CodexCredits {
            has_credits: has.unwrap_or(false),
            unlimited: unlimited.unwrap_or(false),
            balance: header(headers, "x-codex-credits-balance").map(str::to_string),
        }),
    };
    let limit_name = header(headers, &format!("{prefix}-limit-name")).map(str::to_string);
    CodexLimits { windows, credits, limit_name }
}

/// The windows of a `codex.rate_limits` stream event:
/// `{rate_limits:{primary,secondary:{used_percent, window_minutes, reset_at}}, credits, limit_name, metered_limit_name}`.
/// The windows may also sit at the top level. An event about another limit family (`metered_limit_name`) gets
/// window ids and labels of its own ("5-hour (codex bengalfox)"), so it never stands in for the account's windows.
pub fn codex_from_event(event: &Value, now_ms: u64) -> CodexLimits {
    let limits = event.get("rate_limits").filter(|v| v.is_object()).unwrap_or(event);
    let named = ["metered_limit_name", "limit_name"].iter().find_map(|k| event.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
    let family = named.map(family_id).unwrap_or_else(|| CODEX_FAMILY.to_string());
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|which| {
            let w = limits.get(which).filter(|w| w.is_object())?;
            let used = w.get("used_percent").and_then(number)?;
            let mins = w.get("window_minutes").and_then(number).and_then(minutes);
            let resets = ["reset_at", "resets_at"]
                .iter()
                .find_map(|k| w.get(*k).and_then(number).and_then(|v| reset_at_ms(v, now_ms)))
                .or_else(|| ["reset_after_seconds", "resets_in_seconds"].iter().find_map(|k| w.get(*k).and_then(number).and_then(|s| in_seconds_ms(s, now_ms))));
            codex_window(&family, named, which, used, mins, resets)
        })
        .collect();
    CodexLimits { windows, credits: codex_credits(event), limit_name: named.map(str::to_string) }
}

fn codex_credits(body: &Value) -> Option<CodexCredits> {
    body.get("credits").filter(|c| c.is_object()).map(|c| CodexCredits {
        has_credits: c.get("has_credits").and_then(Value::as_bool).unwrap_or(false),
        unlimited: c.get("unlimited").and_then(Value::as_bool).unwrap_or(false),
        balance: match c.get("balance") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        },
    })
}

/// The account's windows from the answer of `GET /wham/usage`:
/// `{rate_limit:{allowed, limit_reached, primary_window, secondary_window}, credits, additional_rate_limits}`, each window
/// `{used_percent, limit_window_seconds, reset_after_seconds, reset_at}`. The limits of single models
/// (`additional_rate_limits`) are not the account's. A full window is [`LimitStatus::Rejected`] only where the backend
/// says that it refuses requests.
pub fn codex_from_usage(body: &Value, now_ms: u64) -> CodexLimits {
    let limit = body.get("rate_limit").unwrap_or(&Value::Null);
    let refused = limit.get("allowed").and_then(Value::as_bool) == Some(false);
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|which| {
            let w = limit.get(format!("{which}_window")).filter(|w| w.is_object())?;
            let get = |k: &str| w.get(k).and_then(number);
            let mins = get("limit_window_seconds").and_then(|s| minutes((s / 60.0).ceil()));
            let resets = get("reset_at").and_then(|v| reset_at_ms(v, now_ms)).or_else(|| get("reset_after_seconds").and_then(|s| in_seconds_ms(s, now_ms)));
            let mut window = codex_window(CODEX_FAMILY, None, which, get("used_percent")?, mins, resets)?;
            if refused && window.used_pct.is_some_and(|p| p >= 100.0) {
                window.status = LimitStatus::Rejected;
            }
            Some(window)
        })
        .collect();
    CodexLimits { windows, credits: codex_credits(body), limit_name: None }
}

/// The reset an error object of the ChatGPT backend gives, as epoch milliseconds: `resets_in_seconds` (from now) or
/// `resets_at` (epoch seconds).
pub fn codex_error_reset_at_ms(err: &Value, now_ms: u64) -> Option<u64> {
    err.get("resets_in_seconds")
        .and_then(number)
        .and_then(|s| in_seconds_ms(s, now_ms))
        .or_else(|| err.get("resets_at").and_then(number).and_then(|v| reset_at_ms(v, now_ms)))
}

/// The wait for a ChatGPT 429. A used-up window (`usage_limit_reached`) waits for its reset: the error's
/// `resets_in_seconds` or `resets_at`, else the latest reset of a window the headers show at 100 %. That wins over a
/// shorter `retry-after` (`current`), so the agent waits for the window instead of spending its retries. Any other
/// 429 keeps `current`.
pub fn codex_retry_after_ms(current: Option<u64>, body: &str, headers: &HeaderMap, now_ms: u64) -> Option<u64> {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return current };
    let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
    let code = ["code", "type"].iter().find_map(|k| err.get(*k).and_then(Value::as_str)).unwrap_or("");
    let from_body = codex_error_reset_at_ms(err, now_ms);
    if code != "usage_limit_reached" && from_body.is_none() {
        return current;
    }
    let reset = from_body.or_else(|| {
        let used_up = codex_from_headers(headers, now_ms).windows.into_iter().filter(|w| w.used_pct.is_some_and(|p| p >= 100.0));
        used_up.filter_map(|w| w.resets_at_ms).max()
    });
    longer(current, reset.and_then(|t| wait_until_ms(t, now_ms)))
}

// ───────────────────────────────── OpenRouter ─────────────────────────────────

/// The request's cost from the `usage` object of OpenRouter's last chunk (`usage: {include: true}`), with its tokens:
/// `cost` in dollars, plus `cost_details.upstream_inference_cost` when the request ran on the person's own provider
/// key (`is_byok`: OpenRouter's `cost` is then only its fee). `None` without a readable cost.
///
/// The meter is this one request (one model step), not a running total.
pub fn openrouter_cost(usage: &Value) -> Option<UsageMeter> {
    let mut spent = usage.get("cost").and_then(number).and_then(usd_to_micro)?;
    if usage.get("is_byok").and_then(Value::as_bool) == Some(true)
        && let Some(upstream) = usage.pointer("/cost_details/upstream_inference_cost").and_then(number).and_then(usd_to_micro)
    {
        spent = spent.saturating_add(upstream);
    }
    let tokens = |path: &str| usage.pointer(path).and_then(Value::as_u64).unwrap_or(0);
    Some(UsageMeter::Metered {
        input_tokens: tokens("/prompt_tokens"),
        output_tokens: tokens("/completion_tokens"),
        cached_tokens: tokens("/prompt_tokens_details/cached_tokens"),
        spent_micro_usd: Some(spent),
        cost_source: CostSource::Provider,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    })
}

/// OpenRouter's `X-RateLimit-Limit`, `-Remaining` and `-Reset` headers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenRouterRateLimit {
    /// Requests allowed in the interval.
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    /// When the interval resets, epoch milliseconds.
    pub reset_at_ms: Option<u64>,
}

impl OpenRouterRateLimit {
    /// The wait for a 429: the time until the reset when it is longer than `retry_after_ms` (the `Retry-After`
    /// header or the message's hint), else `retry_after_ms`.
    pub fn retry_after_ms(&self, retry_after_ms: Option<u64>, now_ms: u64) -> Option<u64> {
        longer(retry_after_ms, self.reset_at_ms.and_then(|t| wait_until_ms(t, now_ms)))
    }
}

/// The `X-RateLimit-*` headers of an OpenRouter response. The reset is epoch milliseconds; epoch seconds and
/// seconds from now are read too ([`reset_at_ms`]).
pub fn openrouter_rate_limit(headers: &HeaderMap, now_ms: u64) -> OpenRouterRateLimit {
    let count = |name: &str| header_number(headers, name).filter(|n| *n >= 0.0 && *n < u64::MAX as f64).map(|n| n as u64);
    OpenRouterRateLimit {
        limit: count("x-ratelimit-limit"),
        remaining: count("x-ratelimit-remaining"),
        reset_at_ms: header_number(headers, "x-ratelimit-reset").and_then(|v| reset_at_ms(v, now_ms)),
    }
}

/// The key's credit from OpenRouter's `GET /key` answer (`{data: {usage, limit, limit_remaining}}`, dollars), as a
/// snapshot of the key (`MeterSource::Endpoint`): `spent_micro_usd` is everything the key has spent, not one
/// request. `None` when the answer has none of the three.
pub fn openrouter_key(body: &Value) -> Option<UsageMeter> {
    let data = body.get("data").filter(|d| d.is_object()).unwrap_or(body);
    let usd = |k: &str| data.get(k).and_then(number);
    let (spent, limit, left) = (usd("usage"), usd("limit"), usd("limit_remaining"));
    if spent.is_none() && limit.is_none() && left.is_none() {
        return None;
    }
    Some(UsageMeter::Metered {
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        spent_micro_usd: spent.and_then(usd_to_micro),
        cost_source: if spent.is_some() { CostSource::Provider } else { CostSource::None },
        // An overdrawn key reports a negative remainder: nothing is left.
        credits_left_micro_usd: left.and_then(|l| usd_to_micro(l.max(0.0))),
        credit_limit_micro_usd: limit.and_then(usd_to_micro),
    })
}
