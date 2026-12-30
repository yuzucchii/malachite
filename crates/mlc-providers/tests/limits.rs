//! Usage meters from what providers send with each request (docs/specs/usage.md §2): unit normalisation, ChatGPT's
//! `x-codex-*` headers and `codex.rate_limits` event, OpenRouter's `usage.cost`, `X-RateLimit-*` and `/key`, and both
//! backends end to end against a fake local server (127.0.0.1, no internet).

use futures::StreamExt;
use mlc_auth::{AuthManager, MemoryTokenStore, ProviderAuthConfig, TokenSet};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult, StopReason, Turn, Usage};
use mlc_protocol::ProviderId;
use mlc_protocol::usage::{CostSource, LimitStatus, UsageMeter, UsageWindow};
use mlc_providers::limits::{self, CodexCredits, OpenRouterRateLimit};
use mlc_providers::openai::ResponsesMapper;
use mlc_providers::sse::map_all;
use mlc_providers::{OpenAiChat, OpenRouterChat};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const NOW: u64 = 1_766_150_000_000; // 2025-12-19, epoch ms
const HOUR: u64 = 3_600_000;

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

fn window(id: &str, label: &str, pct: f32, status: LimitStatus, resets_at_ms: Option<u64>, minutes: Option<u32>) -> UsageWindow {
    UsageWindow { id: id.into(), label: label.into(), used_pct: Some(pct), status, resets_at_ms, window_minutes: minutes, binding: false }
}

// ───────────────────────────────── units ──────────────────────────────────────

#[test]
fn dollars_become_micro_dollars_rounded_and_junk_is_none() {
    assert_eq!(limits::usd_to_micro(1.24), Some(1_240_000));
    assert_eq!(limits::usd_to_micro(0.0004215), Some(422));
    assert_eq!(limits::usd_to_micro(0.0000004), Some(0));
    assert_eq!(limits::usd_to_micro(0.0), Some(0));
    for junk in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
        assert_eq!(limits::usd_to_micro(junk), None, "{junk}");
    }
}

#[test]
fn reset_times_are_epoch_milliseconds_whatever_unit_came_in() {
    // Epoch seconds (Codex) and epoch milliseconds (OpenRouter) both read as the same instant.
    assert_eq!(limits::epoch_ms(1_766_150_000.0), Some(NOW));
    assert_eq!(limits::epoch_ms(NOW as f64), Some(NOW));
    assert_eq!(limits::epoch_ms(3600.0), None, "too small to be a point in time");
    assert_eq!(limits::epoch_ms(-5.0), None);
    assert_eq!(limits::epoch_ms(f64::NAN), None);
    // A lenient reset field: small numbers are seconds from now.
    assert_eq!(limits::reset_at_ms(90.0, NOW), Some(NOW + 90_000));
    assert_eq!(limits::reset_at_ms(1_766_150_000.0, NOW), Some(NOW));
    assert_eq!(limits::reset_at_ms(0.0, NOW), None);
    assert_eq!(limits::in_seconds_ms(1.5, NOW), Some(NOW + 1500));
    assert_eq!(limits::in_seconds_ms(-1.0, NOW), None);
    // Waits: never negative, never absurd.
    assert_eq!(limits::wait_until_ms(NOW + 5 * HOUR, NOW), Some(5 * HOUR));
    assert_eq!(limits::wait_until_ms(NOW - 1, NOW), None, "already passed");
    assert_eq!(limits::wait_until_ms(NOW, NOW), None);
    assert_eq!(limits::wait_until_ms(NOW + 7 * 24 * HOUR, NOW), Some(7 * 24 * HOUR), "a weekly reset is believed");
    assert_eq!(limits::wait_until_ms(NOW + limits::MAX_RESET_AHEAD_MS + 1, NOW), None, "a reset weeks away is junk");
}

// ─────────────────────────────── ChatGPT headers ──────────────────────────────

#[test]
fn codex_headers_give_the_five_hour_and_weekly_windows() {
    let h = headers(&[
        ("x-codex-primary-used-percent", "42.5"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "1766160800"),
        ("x-codex-secondary-used-percent", "91"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", "1766500000"),
        ("x-codex-credits-has-credits", "False"),
        ("x-codex-credits-unlimited", "0"),
        ("x-codex-credits-balance", " 120 "),
    ]);
    let l = limits::codex_from_headers(&h, NOW);
    assert_eq!(
        l.windows,
        vec![
            window("primary", "5-hour", 42.5, LimitStatus::Allowed, Some(1_766_160_800_000), Some(300)),
            window("secondary", "weekly", 91.0, LimitStatus::Warning, Some(1_766_500_000_000), Some(10080)),
        ]
    );
    assert_eq!(l.credits, Some(CodexCredits { has_credits: false, unlimited: false, balance: Some("120".into()) }));
    assert_eq!(l.limit_name, None);
    assert_eq!(l.meter(), Some(UsageMeter::Windows { windows: l.windows.clone() }));
    assert_eq!(l.meter().unwrap().binding_window().map(|w| w.label.as_str()), Some("weekly"), "the fuller, warning window is the one shown");
}

#[test]
fn codex_headers_are_read_leniently() {
    // No headers at all: nothing, and no meter (an empty one would hide the last known windows).
    let none = limits::codex_from_headers(&HeaderMap::new(), NOW);
    assert!(none.windows.is_empty() && none.credits.is_none() && none.meter().is_none());
    // A window that says nothing (0 %, no length, no reset) is skipped, as the Codex client does.
    assert!(limits::codex_from_headers(&headers(&[("x-codex-primary-used-percent", "0")]), NOW).windows.is_empty());
    // 0 % with a length is a real, empty window.
    let empty = limits::codex_from_headers(&headers(&[("x-codex-primary-used-percent", "0"), ("x-codex-primary-window-minutes", "300")]), NOW);
    assert_eq!(empty.windows, vec![window("primary", "5-hour", 0.0, LimitStatus::Allowed, None, Some(300))]);
    // Junk numbers are no window; a percentage over 100 is clamped and still only a warning (a served request is
    // never "rejected": bought credits carry on past 100 %).
    for junk in ["", "abc", "NaN", "inf", "-"] {
        assert!(limits::codex_from_headers(&headers(&[("x-codex-primary-used-percent", junk)]), NOW).windows.is_empty(), "{junk:?}");
    }
    let over = limits::codex_from_headers(&headers(&[("x-codex-primary-used-percent", "150"), ("x-codex-primary-window-minutes", "junk")]), NOW);
    assert_eq!(over.windows, vec![window("primary", "primary", 100.0, LimitStatus::Warning, None, None)]);
    // A reset in milliseconds, a relative reset, an unusual length, upper-case names and a percent sign.
    let h = headers(&[
        ("X-Codex-Primary-Used-Percent", "12%"),
        ("x-codex-primary-reset-at", "1766160800000"),
        ("x-codex-primary-window-minutes", "120"),
        ("x-codex-secondary-used-percent", "3"),
        ("x-codex-secondary-reset-after-seconds", "3600"),
    ]);
    let l = limits::codex_from_headers(&h, NOW);
    assert_eq!(
        l.windows,
        vec![
            window("primary", "2-hour", 12.0, LimitStatus::Allowed, Some(1_766_160_800_000), Some(120)),
            window("secondary", "secondary", 3.0, LimitStatus::Allowed, Some(NOW + HOUR), None),
        ]
    );
    // Another family's headers (a model with its own limit) are not the account's windows.
    let other = headers(&[("x-codex-bengalfox-primary-used-percent", "99"), ("x-codex-bengalfox-limit-name", "gpt-5.2-codex-sonic")]);
    assert!(limits::codex_from_headers(&other, NOW).windows.is_empty());
    // Credits are reported when either flag is present.
    let c = limits::codex_from_headers(&headers(&[("x-codex-credits-unlimited", "true")]), NOW);
    assert_eq!(c.credits, Some(CodexCredits { has_credits: false, unlimited: true, balance: None }));
    assert_eq!(c.meter(), None, "credits alone are no windows");
}

// ─────────────────────────────── ChatGPT event ────────────────────────────────

fn rate_event() -> Value {
    json!({
        "type": "codex.rate_limits",
        "plan_type": "plus",
        "rate_limits": {
            "primary": {"used_percent": 97.0, "window_minutes": 300, "reset_at": 1_766_160_800i64},
            "secondary": {"used_percent": 20.5, "window_minutes": 10080, "reset_at": 1_766_500_000i64}
        },
        "credits": {"has_credits": true, "unlimited": false, "balance": "41.5"}
    })
}

#[test]
fn the_rate_limits_event_gives_the_same_windows() {
    let l = limits::codex_from_event(&rate_event(), NOW);
    assert_eq!(
        l.windows,
        vec![
            window("primary", "5-hour", 97.0, LimitStatus::Warning, Some(1_766_160_800_000), Some(300)),
            window("secondary", "weekly", 20.5, LimitStatus::Allowed, Some(1_766_500_000_000), Some(10080)),
        ]
    );
    assert_eq!(l.credits, Some(CodexCredits { has_credits: true, unlimited: false, balance: Some("41.5".into()) }));
    // Windows at the top level, strings for numbers, relative resets, a missing window.
    let flat = json!({"type":"codex.rate_limits","primary":{"used_percent":"5","window_minutes":"300","resets_in_seconds":60}});
    assert_eq!(limits::codex_from_event(&flat, NOW).windows, vec![window("primary", "5-hour", 5.0, LimitStatus::Allowed, Some(NOW + 60_000), Some(300))]);
    // Nothing usable: no meter.
    for junk in [json!({"type":"codex.rate_limits"}), json!({"rate_limits":null}), json!({"rate_limits":{"primary":"x","secondary":{"used_percent":null}}}), json!([1])] {
        assert_eq!(limits::codex_from_event(&junk, NOW).meter(), None, "{junk}");
    }
}

#[test]
fn the_usage_answer_gives_the_accounts_windows() {
    // As the backend answered for a plan with one weekly window, which it calls the primary one.
    let body = json!({
        "plan_type": "pro",
        "rate_limit": {
            "allowed": true, "limit_reached": false,
            "primary_window": {"used_percent": 1, "limit_window_seconds": 604800, "reset_after_seconds": 500000, "reset_at": 1_766_500_000i64},
            "secondary_window": null
        },
        "credits": {"has_credits": true, "unlimited": false, "balance": "62500.0"},
        "additional_rate_limits": [{"limit_name": "x", "metered_feature": "codex_x", "rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000}}}]
    });
    let l = limits::codex_from_usage(&body, NOW);
    assert_eq!(l.windows, vec![window("primary", "weekly", 1.0, LimitStatus::Allowed, Some(1_766_500_000_000), Some(10080))]);
    assert_eq!(l.credits, Some(CodexCredits { has_credits: true, unlimited: false, balance: Some("62500.0".into()) }));
    // Full: refused only where the backend says so.
    let full = |allowed: bool| {
        let body = json!({"rate_limit": {"allowed": allowed, "primary_window": {"used_percent": 100, "limit_window_seconds": 18000, "reset_after_seconds": 60}, "secondary_window": {"used_percent": 30, "limit_window_seconds": 604800}}});
        limits::codex_from_usage(&body, NOW).windows
    };
    assert_eq!(full(false)[0], window("primary", "5-hour", 100.0, LimitStatus::Rejected, Some(NOW + 60_000), Some(300)));
    assert_eq!((full(false)[1].status, full(true)[0].status), (LimitStatus::Allowed, LimitStatus::Warning));
    for junk in [json!({}), json!([]), json!({"rate_limit": null}), json!({"rate_limit": {"primary_window": {"limit_window_seconds": 5}}})] {
        assert_eq!(limits::codex_from_usage(&junk, NOW).meter(), None, "{junk}");
    }
}

#[test]
fn an_event_about_another_limit_family_never_stands_in_for_the_account() {
    let ev = json!({"type":"codex.rate_limits","metered_limit_name":"codex_bengalfox","rate_limits":{"primary":{"used_percent":50,"window_minutes":300}}});
    let l = limits::codex_from_event(&ev, NOW);
    assert_eq!(l.windows, vec![window("codex_bengalfox_primary", "5-hour (codex bengalfox)", 50.0, LimitStatus::Allowed, None, Some(300))]);
    assert_eq!(l.limit_name.as_deref(), Some("codex_bengalfox"));
    // The account's own family by name is the plain windows.
    let own = json!({"type":"codex.rate_limits","limit_name":"codex","rate_limits":{"primary":{"used_percent":50,"window_minutes":300}}});
    assert_eq!(limits::codex_from_event(&own, NOW).windows[0].id, "primary");
}

#[test]
fn the_responses_stream_turns_the_event_into_a_meter_that_is_not_content() {
    let sse = format!(
        "event: codex.rate_limits\ndata: {}\n\n\
event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"Hi\"}}\n\n\
event: codex.rate_limits\ndata: {{\"rate_limits\":{{}}}}\n\n\
event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{{\"input_tokens\":3,\"output_tokens\":1}}}}}}\n\n",
        rate_event()
    );
    let evs: Vec<ChatEvent> = map_all(ResponsesMapper::new(), sse.as_bytes()).into_iter().map(|e| e.expect("no error")).collect();
    assert!(matches!(&evs[0], ChatEvent::Meter(UsageMeter::Windows { windows }) if windows.len() == 2 && windows[0].label == "5-hour"), "{evs:?}");
    // The second event (the type only in the SSE `event:` line, no windows) gives no meter.
    assert_eq!(
        evs[1..],
        [
            ChatEvent::TextDelta { text: "Hi".into() },
            ChatEvent::Usage(Usage { input_tokens: 3, output_tokens: 1, cached_tokens: 0 }),
            ChatEvent::Done { stop: StopReason::EndTurn },
        ]
    );
}

#[test]
fn a_used_up_window_in_the_stream_waits_for_its_reset() {
    let sse = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"The usage limit has been reached\",\"resets_in_seconds\":7200}}}\n\n";
    match map_all(ResponsesMapper::new(), sse.as_bytes()).pop() {
        Some(Err(LlmError::RateLimited { retry_after_ms, message })) => {
            assert_eq!(retry_after_ms, Some(7_200_000));
            assert_eq!(message, "The usage limit has been reached");
        }
        other => panic!("{other:?}"),
    }
    // `resets_at` (epoch seconds) is read too.
    let at = mlc_protocol::now_ms() / 1000 + 3 * 3600;
    let sse = format!("data: {{\"type\":\"error\",\"error\":{{\"type\":\"usage_limit_reached\",\"message\":\"limit\",\"resets_at\":{at}}}}}\n\n");
    match map_all(ResponsesMapper::new(), sse.as_bytes()).pop() {
        Some(Err(LlmError::RateLimited { retry_after_ms: Some(ms), .. })) => assert!((3 * HOUR - 2000..=3 * HOUR).contains(&ms), "{ms}"),
        other => panic!("{other:?}"),
    }
}

// ─────────────────────────────── ChatGPT 429 ──────────────────────────────────

#[test]
fn a_usage_limit_429_waits_for_the_reset_not_a_short_retry_after() {
    let body = r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200}}"#;
    assert_eq!(limits::codex_retry_after_ms(Some(5_000), body, &HeaderMap::new(), NOW), Some(2 * HOUR));
    assert_eq!(limits::codex_retry_after_ms(None, body, &HeaderMap::new(), NOW), Some(2 * HOUR));
    // A longer retry-after still wins: retrying before it is refused again.
    assert_eq!(limits::codex_retry_after_ms(Some(3 * HOUR), body, &HeaderMap::new(), NOW), Some(3 * HOUR));
    // `resets_at` in epoch seconds.
    let at = json!({"error":{"code":"usage_limit_reached","resets_at": (NOW + HOUR) / 1000}}).to_string();
    assert_eq!(limits::codex_retry_after_ms(Some(1000), &at, &HeaderMap::new(), NOW), Some(HOUR));
    // No reset in the body: the latest reset of a window the headers show used up.
    let h = headers(&[
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-at", &((NOW + 4 * HOUR) / 1000).to_string()),
        ("x-codex-secondary-used-percent", "60"),
        ("x-codex-secondary-reset-at", &((NOW + 90 * HOUR) / 1000).to_string()),
    ]);
    let bare = r#"{"error":{"type":"usage_limit_reached","message":"limit"}}"#;
    assert_eq!(limits::codex_retry_after_ms(None, bare, &h, NOW), Some(4 * HOUR));
    assert_eq!(limits::codex_retry_after_ms(Some(30_000), bare, &HeaderMap::new(), NOW), Some(30_000), "nothing better known");
    // Any other 429 keeps what it had, even with a full window in the headers.
    let plain = r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#;
    assert_eq!(limits::codex_retry_after_ms(Some(2_000), plain, &h, NOW), Some(2_000));
    assert_eq!(limits::codex_retry_after_ms(Some(2_000), "<html>busy</html>", &h, NOW), Some(2_000));
    // A reset that already passed, or one weeks away, adds nothing.
    let past = json!({"error":{"code":"usage_limit_reached","resets_at": (NOW - HOUR) / 1000}}).to_string();
    assert_eq!(limits::codex_retry_after_ms(Some(1000), &past, &HeaderMap::new(), NOW), Some(1000));
    let far = json!({"error":{"code":"usage_limit_reached","resets_in_seconds": 60 * 24 * 3600}}).to_string();
    assert_eq!(limits::codex_retry_after_ms(Some(1000), &far, &HeaderMap::new(), NOW), Some(1000));
}

// ─────────────────────────────── OpenRouter ───────────────────────────────────

fn metered(input: u64, output: u64, cached: u64, micro: u64) -> UsageMeter {
    UsageMeter::Metered {
        input_tokens: input,
        output_tokens: output,
        cached_tokens: cached,
        spent_micro_usd: Some(micro),
        cost_source: CostSource::Provider,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    }
}

#[test]
fn openrouter_cost_is_micro_dollars_with_the_tokens() {
    let u = json!({"prompt_tokens":194,"completion_tokens":2,"total_tokens":196,"prompt_tokens_details":{"cached_tokens":64},"cost":0.0123456,"is_byok":false,"cost_details":{"upstream_inference_cost":0.0123}});
    assert_eq!(limits::openrouter_cost(&u), Some(metered(194, 2, 64, 12_346)), "upstream cost is already in `cost` without BYOK");
    // With the person's own provider key, `cost` is OpenRouter's fee and the provider charged the rest.
    let byok = json!({"prompt_tokens":10,"completion_tokens":5,"cost":0.95,"is_byok":true,"cost_details":{"upstream_inference_cost":19}});
    assert_eq!(limits::openrouter_cost(&byok), Some(metered(10, 5, 0, 19_950_000)));
    // A free model costs nothing, and that is still a provider figure.
    assert_eq!(limits::openrouter_cost(&json!({"cost":0})), Some(metered(0, 0, 0, 0)));
    assert_eq!(limits::openrouter_cost(&json!({"cost":"0.5"})), Some(metered(0, 0, 0, 500_000)));
    for junk in [json!({"prompt_tokens":3}), json!({"cost":null}), json!({"cost":-0.2}), json!({"cost":"x"}), json!(null), json!(7)] {
        assert_eq!(limits::openrouter_cost(&junk), None, "{junk}");
    }
}

#[test]
fn openrouter_rate_limit_headers_and_the_wait_they_give() {
    let h = headers(&[("X-RateLimit-Limit", "20"), ("X-RateLimit-Remaining", "0"), ("X-RateLimit-Reset", &(NOW + 90_000).to_string())]);
    let rl = limits::openrouter_rate_limit(&h, NOW);
    assert_eq!(rl, OpenRouterRateLimit { limit: Some(20), remaining: Some(0), reset_at_ms: Some(NOW + 90_000) });
    assert_eq!(rl.retry_after_ms(Some(2_000), NOW), Some(90_000), "the reset is later than Retry-After");
    assert_eq!(rl.retry_after_ms(None, NOW), Some(90_000));
    assert_eq!(rl.retry_after_ms(Some(120_000), NOW), Some(120_000), "Retry-After is later than the reset");
    // A reset in seconds is read as well; one that passed or is weeks away gives no wait.
    assert_eq!(limits::openrouter_rate_limit(&headers(&[("x-ratelimit-reset", &((NOW + 60_000) / 1000).to_string())]), NOW).reset_at_ms, Some(NOW + 60_000));
    let past = limits::openrouter_rate_limit(&headers(&[("x-ratelimit-reset", &(NOW - 1).to_string())]), NOW);
    assert_eq!(past.retry_after_ms(Some(3_000), NOW), Some(3_000));
    let far = limits::openrouter_rate_limit(&headers(&[("x-ratelimit-reset", "4102444800000")]), NOW);
    assert_eq!(far.retry_after_ms(None, NOW), None);
    assert_eq!(limits::openrouter_rate_limit(&headers(&[("x-ratelimit-limit", "-3"), ("x-ratelimit-reset", "soon")]), NOW), OpenRouterRateLimit::default());
}

#[test]
fn the_key_endpoint_gives_credit_left_and_the_limit() {
    let left = json!({"data":{"label":"sk-or-v1-abc...xyz","usage":5.9,"limit":10,"limit_remaining":4.1,"is_free_tier":false}});
    assert_eq!(
        limits::openrouter_key(&left),
        Some(UsageMeter::Metered {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            spent_micro_usd: Some(5_900_000),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: Some(4_100_000),
            credit_limit_micro_usd: Some(10_000_000),
        })
    );
    let unlimited = limits::openrouter_key(&json!({"data":{"usage":0.5,"limit":null,"limit_remaining":null}})).unwrap();
    assert!(matches!(unlimited, UsageMeter::Metered { spent_micro_usd: Some(500_000), credits_left_micro_usd: None, credit_limit_micro_usd: None, .. }));
    let overdrawn = limits::openrouter_key(&json!({"data":{"limit_remaining":-3.0}})).unwrap();
    assert!(matches!(overdrawn, UsageMeter::Metered { credits_left_micro_usd: Some(0), spent_micro_usd: None, cost_source: CostSource::None, .. }));
    for junk in [json!({}), json!({"data":"x"}), json!({"data":{"usage":"lots"}}), json!([1])] {
        assert_eq!(limits::openrouter_key(&junk), None, "{junk}");
    }
}

// ───────────────────────────── fake local server ──────────────────────────────

/// (status, extra response headers, content type, body)
type Reply = (u16, Vec<(String, String)>, &'static str, String);
type Handler = Arc<dyn Fn(&str) -> Reply + Send + Sync>;

/// Answers every request on 127.0.0.1 with `handler(path)`; returns the base URL and the paths asked for.
async fn serve(handler: Handler) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let (seen, handler) = (s2.clone(), handler.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let end = loop {
                    let Ok(n) = sock.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let len: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < end + len {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                seen.lock().unwrap().push(path.clone());
                let (status, extra, ctype, body) = handler(&path);
                let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (url, seen)
}

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: "sys".into(),
        turns: vec![Turn::user("hi")],
        tools: vec![],
        reasoning_effort: None,
        max_output_tokens: None,
        session_key: None,
        extras: Default::default(),
    }
}

fn pairs(p: &[(&str, String)]) -> Vec<(String, String)> { p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() }

async fn collect(s: futures::stream::BoxStream<'static, LlmResult<ChatEvent>>) -> Vec<ChatEvent> { s.map(|e| e.expect("event")).collect().await }

fn chatgpt(url: &str) -> OpenAiChat {
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::openai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    auth.store_tokens(&ProviderId::OpenAi, TokenSet { access_token: "t".into(), ..Default::default() }).unwrap();
    OpenAiChat::new(auth).with_base_url(format!("{url}/codex"))
}

const RESPONSES_OK: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"Hi!\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n";

#[tokio::test]
async fn chatgpt_puts_one_meter_from_the_headers_before_the_answer() {
    let reset = (mlc_protocol::now_ms() + 2 * HOUR) / 1000;
    let (url, _) = serve(Arc::new(move |path: &str| match path {
        "/codex/responses" => (
            200,
            pairs(&[
                ("x-codex-primary-used-percent", "42".into()),
                ("x-codex-primary-window-minutes", "300".into()),
                ("x-codex-primary-reset-at", reset.to_string()),
                ("x-codex-secondary-used-percent", "7".into()),
                ("x-codex-secondary-window-minutes", "10080".into()),
            ]),
            "text/event-stream",
            RESPONSES_OK.to_string(),
        ),
        _ => (404, vec![], "text/plain", String::new()),
    }))
    .await;
    let evs = collect(chatgpt(&url).stream(req("gpt-5.5")).await.unwrap()).await;
    assert_eq!(evs.len(), 4, "{evs:?}");
    let ChatEvent::Meter(UsageMeter::Windows { windows }) = &evs[0] else { panic!("{evs:?}") };
    assert_eq!(windows.iter().map(|w| (w.label.as_str(), w.used_pct)).collect::<Vec<_>>(), [("5-hour", Some(42.0)), ("weekly", Some(7.0))]);
    assert_eq!(windows[0].resets_at_ms, Some(reset * 1000));
    assert_eq!(evs[1..], [ChatEvent::TextDelta { text: "Hi!".into() }, ChatEvent::Usage(Usage { input_tokens: 3, output_tokens: 1, cached_tokens: 0 }), ChatEvent::Done { stop: StopReason::EndTurn }]);
}

#[tokio::test]
async fn chatgpt_without_limit_headers_streams_as_before() {
    let (url, _) = serve(Arc::new(|_: &str| (200, vec![], "text/event-stream", RESPONSES_OK.to_string()))).await;
    let evs = collect(chatgpt(&url).stream(req("gpt-5.5")).await.unwrap()).await;
    assert_eq!(evs.first(), Some(&ChatEvent::TextDelta { text: "Hi!".into() }));
    assert!(!evs.iter().any(|e| matches!(e, ChatEvent::Meter(_))));
}

#[tokio::test]
async fn chatgpt_usage_limit_waits_for_the_window_and_other_429s_keep_retry_after() {
    let (url, _) = serve(Arc::new(|path: &str| match path {
        "/limit/codex/responses" => (
            429,
            pairs(&[("retry-after", "5".into())]),
            "application/json",
            r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200}}"#.to_string(),
        ),
        _ => (429, pairs(&[("retry-after", "5".into())]), "application/json", r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests"}}"#.to_string()),
    }))
    .await;
    match chatgpt(&format!("{url}/limit")).stream(req("gpt-5.5")).await.err() {
        Some(LlmError::RateLimited { retry_after_ms, message }) => {
            assert_eq!(retry_after_ms, Some(2 * HOUR), "the reset, not the 5 s retry-after");
            assert_eq!(message, "The usage limit has been reached");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(chatgpt(&format!("{url}/busy")).stream(req("gpt-5.5")).await.err(), Some(LlmError::RateLimited { retry_after_ms: Some(5_000), .. })));
}

fn openrouter(url: &str) -> OpenRouterChat {
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::api_key_only(ProviderId::OpenRouter, None)], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    // Only the key given here, never one from the environment of the machine running the tests.
    auth.set_process_env_keys(false);
    auth.set_api_key(&ProviderId::OpenRouter, "sk-or-test").unwrap();
    OpenRouterChat::with_base(auth, Some(format!("{url}/api/v1")))
}

#[tokio::test]
async fn openrouter_books_the_cost_of_the_request_before_usage_and_done() {
    let stream = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3,\"cost\":0.0021}}\n\n\
data: [DONE]\n\n";
    let (url, seen) = serve(Arc::new(move |_: &str| (200, vec![], "text/event-stream", stream.to_string()))).await;
    let evs = collect(openrouter(&url).stream(req("z-ai/glm-5")).await.unwrap()).await;
    assert_eq!(
        evs,
        vec![
            ChatEvent::TextDelta { text: "Hi".into() },
            ChatEvent::Meter(metered(12, 3, 0, 2_100)),
            ChatEvent::Usage(Usage { input_tokens: 12, output_tokens: 3, cached_tokens: 0 }),
            ChatEvent::Done { stop: StopReason::EndTurn },
        ]
    );
    assert_eq!(seen.lock().unwrap().as_slice(), ["/api/v1/chat/completions"]);
}

#[tokio::test]
async fn openrouter_429_waits_for_the_rate_limit_reset_when_it_is_later() {
    let daily = mlc_protocol::now_ms() + 5 * HOUR;
    let soon = mlc_protocol::now_ms() + 1_000;
    let (url, _) = serve(Arc::new(move |path: &str| {
        let reset = if path.starts_with("/daily") { daily } else { soon };
        (
            429,
            pairs(&[("Retry-After", "2".into()), ("X-RateLimit-Limit", "50".into()), ("X-RateLimit-Remaining", "0".into()), ("X-RateLimit-Reset", reset.to_string())]),
            "application/json",
            r#"{"error":{"code":429,"message":"Rate limit exceeded: free-models-per-day"}}"#.to_string(),
        )
    }))
    .await;
    match openrouter(&format!("{url}/daily")).stream(req("a/b:free")).await.err() {
        Some(LlmError::RateLimited { retry_after_ms: Some(ms), message }) => {
            assert!((5 * HOUR - 5_000..=5 * HOUR).contains(&ms), "{ms}");
            assert!(message.contains("free-models-per-day"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    match openrouter(&format!("{url}/minute")).stream(req("a/b:free")).await.err() {
        Some(LlmError::RateLimited { retry_after_ms, .. }) => assert_eq!(retry_after_ms, Some(2_000), "Retry-After is later than the reset"),
        other => panic!("{other:?}"),
    }
}
