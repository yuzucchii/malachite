//! Mapping of HTTP / API / auth errors to [`LlmError`].

use mlc_auth::AuthError;
use mlc_llm::LlmError;

pub fn from_auth(e: AuthError) -> LlmError {
    match e {
        AuthError::NotSignedIn(_) | AuthError::Unauthorized(_) | AuthError::NoOAuth { .. } | AuthError::NotConfigured(_) => {
            LlmError::Unauthorized(e.to_string())
        }
        AuthError::Transport(m) => LlmError::Transport(m),
        other => LlmError::Other(other.to_string()),
    }
}

fn is_context_error(code: Option<&str>, message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    matches!(code, Some("context_length_exceeded" | "string_above_max_length"))
        || m.contains("context_length_exceeded")
        || m.contains("context window")
        || m.contains("context length")
        || m.contains("maximum context")
        || m.contains("prompt is too long")
        || m.contains("too many tokens")
}

/// Parses "try again in 11.054s" / "in 250ms" style hints.
pub fn retry_hint_ms(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let idx = lower.find("try again in ")? + "try again in ".len();
    let rest = &lower[idx..];
    let num_end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
    let n: f64 = rest[..num_end].parse().ok()?;
    let unit = rest[num_end..].trim_start();
    let ms = if unit.starts_with("ms") {
        n
    } else if unit.starts_with('s') {
        n * 1000.0
    } else if unit.starts_with('m') {
        n * 60_000.0
    } else {
        return None;
    };
    Some(ms.ceil() as u64)
}

/// The HTTP status that `code` of an API error object stands for: the number itself (OpenRouter and other gateways), or
/// the names for a failure of the provider's own (the connection to it dropped, it broke down, it is overloaded).
fn status_of(code: &str) -> Option<u16> {
    match code {
        "server_error" | "internal_error" | "internal_server_error" | "api_error" => Some(500),
        "service_unavailable" | "service_unavailable_error" => Some(503),
        "timeout" | "timeout_error" => Some(504),
        "overloaded_error" => Some(529),
        n => n.parse().ok().filter(|s| (400..600).contains(s)),
    }
}

/// Maps an API error object (`{code|type, message}`) to an [`LlmError`]. One that stands for an HTTP status is what an
/// answer with that status would be: a provider that breaks off inside a stream did not refuse the request.
pub fn from_api_error(code: Option<&str>, message: &str, retry_after_ms: Option<u64>) -> LlmError {
    if is_context_error(code, message) {
        return LlmError::ContextOverflow(message.to_string());
    }
    if let Some(status) = code.and_then(status_of) {
        let body = if message.is_empty() { code.unwrap_or_default() } else { message }.to_string();
        return match status {
            401 => LlmError::Unauthorized(body),
            413 => LlmError::ContextOverflow(body),
            429 => LlmError::RateLimited { retry_after_ms: retry_after_ms.or_else(|| retry_hint_ms(message)), message: body },
            _ => LlmError::Http { status, body },
        };
    }
    match code {
        Some("rate_limit_exceeded" | "slow_down" | "usage_limit_reached" | "insufficient_quota" | "server_is_overloaded" | "too_many_requests") => {
            LlmError::RateLimited {
                message: if message.is_empty() { code.unwrap_or_default().to_string() } else { message.to_string() },
                retry_after_ms: retry_after_ms.or_else(|| retry_hint_ms(message)),
            }
        }
        Some("invalid_api_key" | "unauthorized" | "token_expired" | "invalid_token") => LlmError::Unauthorized(message.to_string()),
        Some(c) if message.is_empty() => LlmError::Other(c.to_string()),
        Some(c) => LlmError::Other(format!("{c}: {message}")),
        None if message.is_empty() => LlmError::Other("unknown API error".into()),
        None => LlmError::Other(message.to_string()),
    }
}

/// Extracts `(code, message, resets_in_ms)` from an error JSON body:
/// `{"error":{"code"|"type", "message", "resets_in_seconds"}}`, `{"detail": …}`, or `{"code","message"}`. A code may be
/// a number.
pub fn parse_error_body(body: &str) -> (Option<String>, String, Option<u64>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return (None, body.trim().chars().take(2000).collect(), None);
    };
    let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
    let code = err
        .get("code")
        .and_then(|c| c.as_str().map(str::to_string).or_else(|| c.as_u64().map(|n| n.to_string())))
        .or_else(|| err.get("type").and_then(|c| c.as_str()).map(str::to_string))
        .or_else(|| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
    let message = err
        .get("message")
        .and_then(|m| m.as_str())
        .or_else(|| v.get("detail").and_then(|d| d.as_str()))
        .or_else(|| v.get("detail").and_then(|d| d.get("message")).and_then(|m| m.as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| body.chars().take(2000).collect());
    let resets = err.get("resets_in_seconds").and_then(|s| s.as_f64()).map(|s| (s * 1000.0) as u64);
    (code, message, resets)
}

/// Maps a non-success HTTP response.
pub fn from_http(status: u16, retry_after_header: Option<&str>, body: &str) -> LlmError {
    let (code, message, resets) = parse_error_body(body);
    let header_ms = retry_after_header.and_then(|h| h.trim().parse::<f64>().ok()).map(|s| (s * 1000.0) as u64);
    match status {
        401 => LlmError::Unauthorized(message),
        429 => LlmError::RateLimited {
            message,
            retry_after_ms: header_ms.or(resets).or_else(|| retry_hint_ms(body)),
        },
        400 | 413 | 422 if is_context_error(code.as_deref(), &message) || status == 413 => LlmError::ContextOverflow(message),
        // The provider's words, not the JSON around them: people read this.
        _ => LlmError::Http { status, body: message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_mapping() {
        assert!(matches!(from_http(401, None, "{}"), LlmError::Unauthorized(_)));
        match from_http(429, Some("7"), r#"{"error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":100}}"#) {
            LlmError::RateLimited { message, retry_after_ms } => {
                assert_eq!(message, "limit");
                assert_eq!(retry_after_ms, Some(7000));
            }
            e => panic!("{e:?}"),
        }
        match from_http(429, None, r#"{"error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":100}}"#) {
            LlmError::RateLimited { retry_after_ms, .. } => assert_eq!(retry_after_ms, Some(100_000)),
            e => panic!("{e:?}"),
        }
        assert!(matches!(
            from_http(400, None, r#"{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window"}}"#),
            LlmError::ContextOverflow(_)
        ));
        assert!(matches!(from_http(400, None, r#"{"detail":"Unsupported parameter"}"#), LlmError::Http { status: 400, .. }));
        assert_eq!(from_http(500, None, "oops").to_string(), "http 500: oops");
        assert_eq!(from_http(500, None, r#"{"error":{"message":"The server had an error","type":"server_error"}}"#).to_string(), "http 500: The server had an error");
    }

    /// Inside a stream the status is only in the error object. A drop upstream is no refusal of the request
    /// (`mlc-agent` pauses on these and keeps the files).
    #[test]
    fn an_error_object_that_stands_for_a_status_is_that_status() {
        for (code, status) in [("server_error", 500), ("internal_server_error", 500), ("api_error", 500), ("overloaded_error", 529), ("timeout_error", 504), ("502", 502), ("404", 404)] {
            let e = from_api_error(Some(code), "Provider disconnected", None);
            assert!(matches!(&e, LlmError::Http { status: s, body } if *s == status && body == "Provider disconnected"), "{code}: {e:?}");
        }
        assert!(matches!(from_api_error(Some("server_error"), "", None), LlmError::Http { status: 500, body } if body == "server_error"));
        assert!(matches!(from_api_error(Some("429"), "slow down, try again in 2s", None), LlmError::RateLimited { retry_after_ms: Some(2000), .. }));
        assert!(matches!(from_api_error(Some("401"), "bad key", None), LlmError::Unauthorized(_)));
        // A refusal, and what is no status, stay what they were.
        assert!(matches!(from_api_error(Some("content_policy_violation"), "no", None), LlmError::Other(m) if m == "content_policy_violation: no"));
        assert!(matches!(from_api_error(Some("7"), "odd", None), LlmError::Other(_)));
        assert_eq!(parse_error_body(r#"{"error":{"code":502,"type":"upstream","message":"gone"}}"#).0.as_deref(), Some("502"));
    }

    #[test]
    fn retry_hints() {
        assert_eq!(retry_hint_ms("Please try again in 11.054s. Visit"), Some(11054));
        assert_eq!(retry_hint_ms("try again in 250ms"), Some(250));
        assert_eq!(retry_hint_ms("nothing"), None);
        match from_api_error(Some("rate_limit_exceeded"), "Rate limit reached. Please try again in 2s.", None) {
            LlmError::RateLimited { retry_after_ms, .. } => assert_eq!(retry_after_ms, Some(2000)),
            e => panic!("{e:?}"),
        }
    }
}
