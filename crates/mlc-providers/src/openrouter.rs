//! OpenRouter as a [`ChatBackend`] (docs/specs/providers.md §3.2). **Owner: package P1 (`openrouter-backend`).**
//!
//! `POST https://openrouter.ai/api/v1/chat/completions`, streaming, key from the auth manager
//! (`ProviderId::OpenRouter`; slot pinned by `ChatRequest::extras.key`). Reasoning goes in OpenRouter's unified
//! `reasoning` object (effort / enabled) after [`mlc_protocol::ReasoningCaps::resolve`]; provider routing
//! from `extras.route`; fast mode as `provider.sort = "throughput"`; prompt caching markers when `extras.cache`.
//!
//! Wire facts (openrouter.ai/docs, reasoning tokens and prompt caching guides): `reasoning.effort` takes
//! `max | xhigh | high | medium | low | minimal | none`; the model's own list says which of them it accepts, and
//! [`mlc_protocol::ReasoningCaps::resolve`] has already mapped the request onto that list. Streaming deltas carry
//! the thinking in `delta.reasoning` and, as typed parts, in `delta.reasoning_details`. A mid-stream failure arrives
//! as a top-level `error` object inside a `200` stream. Cache markers go on a text block of the system message.
//! Input images, PDFs and audio are the Chat Completions parts of [`crate::compat`]; a request with a PDF names the
//! `file-parser` plugin's `native` engine, so OpenRouter never falls back to its paid OCR.
//! The request's `usage.cost` becomes a `ChatEvent::Meter` in micro-dollars ([`crate::limits`]); a 429 waits for
//! `X-RateLimit-Reset` when that is later than `Retry-After`.

use crate::compat::{ChatCompletionsMapper, build_request_body};
use crate::errors;
use crate::limits;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::media::wants_modality;
use mlc_protocol::usage::UsageMeter;
use mlc_protocol::{FastKind, ModelCaps, ModelInfo, ProviderId, Speed};
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_BASE: &str = "https://openrouter.ai/api/v1";
/// Longest error body we keep.
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_CHARS: usize = 2000;
const OUT_OF_CREDITS: &str = "OpenRouter: out of credits (openrouter.ai/settings/credits)";
const REJECTED_KEY: &str = "OpenRouter rejected the API key";

/// What a 403 means here: not a bad key (401) and not credits (402). The model's provider refused the request: either
/// its content, or the ACCOUNT (a trivial request to the same provider is refused too).
/// OpenRouter restricted the whole account from closed-weight models: no prompt or setting changes that.
const CLOSED_WEIGHT_RESTRICTED: &str = "OpenRouter has restricted this account from closed-weight models (Anthropic, Google, OpenAI); open-weight models (DeepSeek, Qwen, Kimi, GLM, …) still work. Pick one of those or another provider; only OpenRouter support can lift it.";

fn content_refusal(detail: &str) -> String {
    let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    format!(
        "Refused by the provider (403): {detail}. The key works. If a trivial request (\"say ok\") to a model of the same provider is refused too, the account or key is blocked at that provider, not this prompt: check openrouter.ai/settings/privacy (data policy / zero-data-retention) and the key's settings, or ask OpenRouter support. Otherwise the content was flagged: reword the prompt, change the reference image, or pick another model."
    )
}

#[derive(Clone)]
pub struct OpenRouterChat {
    auth: AuthManager,
    http: reqwest::Client,
    base_url: String,
    idle_timeout: Duration,
}

impl OpenRouterChat {
    pub fn new(auth: AuthManager) -> Self { Self::with_base(auth, None) }

    /// `base_url` is the API root that contains `/chat/completions` (the provider's `base_url` setting); `None`
    /// or an empty string is OpenRouter itself.
    pub fn with_base(auth: AuthManager, base_url: Option<String>) -> Self {
        let base = base_url.map(|b| b.trim().trim_end_matches('/').to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| DEFAULT_BASE.to_string());
        Self { auth, http: crate::http_client(), base_url: base, idle_timeout: STREAM_IDLE_TIMEOUT }
    }

    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    pub fn base_url(&self) -> &str { &self.base_url }
}

/// The key is a bearer token: it only goes over TLS, or to a machine-local test or proxy endpoint.
fn base_is_safe(base: &str) -> bool {
    let Some((scheme, rest)) = base.split_once("://") else { return false };
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // `http://127.0.0.1@evil.example/` has the user part first: the host is what follows the last `@`.
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host_port.split(':').next().unwrap_or(""),
    };
    authority == host_port && matches!(host.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// Capabilities of an OpenRouter model id from the catalog (`None`: unknown model). Variant suffixes
/// (`:free`, `:nitro`, `:thinking`) fall back to the base model's row.
fn lookup_caps(model: &str) -> Option<ModelCaps> {
    let c = crate::catalog::current();
    let row = c.get(model).or_else(|| model.split_once(':').and_then(|(base, _)| c.get(base)))?;
    Some(row.caps())
}

/// The `reasoning` object to send, or `None` for "leave it to the model".
fn reasoning_field(caps: &ModelCaps, requested: Option<&str>) -> Option<Value> {
    let r = &caps.reasoning;
    if !r.supported {
        return None;
    }
    let requested = requested.map(str::trim).filter(|s| !s.is_empty())?;
    let res = r.resolve(Some(requested));
    if !res.enabled {
        // Only an explicit "none" on a model that can be switched off gets here; nothing to say when it is off
        // anyway.
        return r.default_enabled.then(|| json!({"enabled": false}));
    }
    match res.effort {
        Some(level) => Some(json!({"effort": level})),
        // On at the model's own effort: only a model that is off by default needs telling.
        None => (!r.default_enabled && !r.mandatory).then(|| json!({"enabled": true})),
    }
}

fn provider_field(req: &ChatRequest, caps: Option<&ModelCaps>) -> Option<Value> {
    let mut p = serde_json::Map::new();
    // Every OpenRouter model can be sorted by throughput; only a catalog row that says its faster tier is
    // something else (the claude CLI's fast mode, a service tier) opts out.
    let throughput_ok = caps.and_then(|c| c.fast.as_ref()).is_none_or(|f| f.kind == FastKind::Throughput);
    if req.extras.speed == Speed::Fast && throughput_ok {
        p.insert("sort".into(), json!("throughput"));
    }
    if let Some(route) = &req.extras.route
        && (!route.only.is_empty() || !route.order.is_empty())
    {
        if !route.only.is_empty() {
            p.insert("only".into(), json!(route.only));
        }
        if !route.order.is_empty() {
            p.insert("order".into(), json!(route.order));
        }
        p.insert("allow_fallbacks".into(), json!(route.allow_fallbacks));
    }
    (!p.is_empty()).then_some(Value::Object(p))
}

/// Anthropic and Google models need an explicit breakpoint; every other vendor caches by prefix on its own.
fn needs_cache_marker(model: &str) -> bool {
    let vendor = model.split('/').next().unwrap_or("");
    matches!(vendor, "anthropic" | "google")
}

/// The `modalities` to request: `["text", "image"?, "audio"?]`, or `None` when the model does not list `text` plus at
/// least one of them as outputs (an image-only model is served on a different endpoint and is not offered to agents;
/// a text-only model rejects the field).
fn output_modalities(caps: &ModelCaps) -> Option<Vec<&'static str>> {
    let out = &caps.output_modalities;
    if !wants_modality(out, "text") {
        return None;
    }
    let mut m = vec!["text"];
    for kind in ["image", "audio"] {
        if wants_modality(out, kind) {
            m.push(kind);
        }
    }
    (m.len() > 1).then_some(m)
}

/// Whether a message of the body carries a `file` part (a PDF; see [`crate::compat::chat_wire`]).
fn has_file_part(body: &Value) -> bool {
    let has = |m: &Value| m.get("content").and_then(Value::as_array).is_some_and(|parts| parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("file")));
    body.get("messages").and_then(Value::as_array).is_some_and(|ms| ms.iter().any(has))
}

/// The request body for `req` with the capabilities of the model from the catalog.
pub fn build_body(req: &ChatRequest) -> Value { build_body_with(req, lookup_caps(&req.model).as_ref()) }

/// As [`build_body`], with the model's capabilities given (`None`: unknown model).
pub fn build_body_with(req: &ChatRequest, caps: Option<&ModelCaps>) -> Value {
    let mut body = build_request_body(req, false);
    // A model that lists image or audio among its outputs must be asked for them; one that does not would answer
    // 404 to the field, so it is never sent otherwise. Such models also get no reasoning field.
    let modalities = caps.and_then(output_modalities);
    if let Some(m) = &modalities {
        body["modalities"] = json!(m);
        if m.contains(&"audio") {
            // Streamed audio comes as raw 16-bit PCM chunks (a WAV container is built on the receiving side).
            body["audio"] = json!({"voice": "alloy", "format": "pcm16"});
        }
    }
    if modalities.is_none()
        && let Some(caps) = caps
        && let Some(r) = reasoning_field(caps, req.reasoning_effort.as_deref())
    {
        body["reasoning"] = r;
    }
    if let Some(p) = provider_field(req, caps) {
        body["provider"] = p;
    }
    body["usage"] = json!({"include": true});
    if has_file_part(&body) {
        // Without an engine OpenRouter parses a PDF with its paid OCR (billed even with the user's own provider key)
        // whenever it judges the model unable to read files; `native` hands the file to the model as input tokens.
        body["plugins"] = json!([{"id": "file-parser", "pdf": {"engine": "native"}}]);
    }
    if req.extras.cache
        && needs_cache_marker(&req.model)
        && !req.system.is_empty()
        && let Some(first) = body.pointer_mut("/messages/0")
        && first.get("role").and_then(Value::as_str) == Some("system")
    {
        let text = first.get("content").cloned().unwrap_or(Value::Null);
        first["content"] = json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]);
    }
    body
}

fn clip(s: &str) -> String { s.chars().take(MAX_MESSAGE_CHARS).collect() }

/// A non-success HTTP answer.
fn http_error(status: u16, retry_after: Option<&str>, body: &str) -> LlmError {
    match status {
        401 => LlmError::Unauthorized(REJECTED_KEY.into()),
        402 => LlmError::Http { status: 402, body: OUT_OF_CREDITS.into() },
        403 => {
            let v = serde_json::from_str::<Value>(body).ok();
            let err = v.as_ref().and_then(|v| v.get("error"));
            let message = err.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("the request was refused");
            let who = err.and_then(upstream_detail).unwrap_or_default();
            if message.contains("restricted from using closed-weight models") {
                return LlmError::Http { status: 403, body: CLOSED_WEIGHT_RESTRICTED.into() };
            }
            LlmError::Http { status: 403, body: content_refusal(&format!("{message}{who}")) }
        }
        404 if body.contains("data policy") || body.contains("guardrail") => LlmError::Http { status: 404, body: privacy_refusal(body) },
        _ => {
            let mut e = errors::from_http(status, retry_after, body);
            let detail = serde_json::from_str::<Value>(body).ok().and_then(|v| v.get("error").and_then(upstream_detail));
            if let (Some(d), LlmError::RateLimited { message, .. }) = (detail, &mut e) {
                message.push_str(&d);
            }
            e
        }
    }
}

/// OpenRouter found no endpoint the account's privacy settings allow (Zero Data Retention, data training, or a
/// provider block): the key and the model are fine, one account setting is not.
fn privacy_refusal(body: &str) -> String {
    let why = if body.contains("ZDR") {
        "it only allows Zero Data Retention endpoints and this model has none"
    } else if body.contains("training") || body.contains("data policy") {
        "its data policy excludes every provider of this model"
    } else {
        "its guardrails exclude every provider of this model"
    };
    format!("OpenRouter: your account's privacy settings block this model ({why}). Change it at openrouter.ai/settings/privacy; the key and the model are fine.")
}

/// What the provider behind OpenRouter said (`error.metadata`: its name and the raw text), so "Provider returned error"
/// tells the user who refused and why. Short, and never anything that looks like a key.
fn upstream_detail(err: &Value) -> Option<String> {
    let meta = err.get("metadata")?;
    let who = meta.get("provider_name").and_then(Value::as_str).unwrap_or("the provider");
    let raw = match meta.get("raw")? {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let raw: String = raw.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    if raw.is_empty() || raw.contains("sk-") {
        return None;
    }
    Some(format!(" ({who}: {raw})"))
}

/// An `error` object inside a stream. OpenRouter's `code` is a number (the HTTP status the failure maps to) or a
/// string.
fn stream_error(err: &Value) -> LlmError {
    let mut message = err.get("message").and_then(Value::as_str).map(clip).unwrap_or_default();
    if let Some(d) = upstream_detail(err) {
        message.push_str(&d);
    }
    let numeric = err.get("code").and_then(Value::as_u64);
    let text_code = err.get("code").and_then(Value::as_str);
    match numeric {
        Some(401) => LlmError::Unauthorized(REJECTED_KEY.into()),
        Some(402) => LlmError::Http { status: 402, body: OUT_OF_CREDITS.into() },
        Some(403) => LlmError::Http { status: 403, body: content_refusal(&message) },
        Some(429) => LlmError::RateLimited { retry_after_ms: errors::retry_hint_ms(&message), message },
        Some(n) => {
            // errors::from_http knows the context-overflow wording; a plain failure keeps the provider's message.
            let body = json!({"error": {"message": message}}).to_string();
            match u16::try_from(n).map(|s| errors::from_http(s, None, &body)) {
                Ok(LlmError::Http { .. }) | Err(_) if message.is_empty() => LlmError::Other(format!("OpenRouter error {n}")),
                Ok(LlmError::Http { .. }) | Err(_) => LlmError::Other(message),
                Ok(other) => other,
            }
        }
        None => errors::from_api_error(text_code, &message, None),
    }
}

/// Typed reasoning parts of a delta as plain text (`reasoning.text` and `reasoning.summary`; encrypted parts are
/// opaque and skipped).
fn reasoning_from_details(details: &[Value]) -> String {
    let mut out = String::new();
    for d in details {
        let text = match d.get("type").and_then(Value::as_str) {
            Some("reasoning.text") => d.get("text").and_then(Value::as_str),
            Some("reasoning.summary") => d.get("summary").and_then(Value::as_str),
            _ => None,
        };
        if let Some(t) = text {
            out.push_str(t);
        }
    }
    out
}

/// OpenRouter's stream: chat/completions chunks plus mid-stream `error` objects and `reasoning_details`.
struct OpenRouterMapper {
    inner: ChatCompletionsMapper,
    done: bool,
    /// What the request cost (`usage.cost` of the last chunk; docs/specs/usage.md §2). It goes out once, just before
    /// the stream's `Usage`, `Done` or error, so a gateway that repeats `usage` on every chunk is not counted twice.
    cost: Option<UsageMeter>,
}

impl OpenRouterMapper {
    fn new() -> Self { Self { inner: ChatCompletionsMapper::new(), done: false, cost: None } }

    /// Runs `ev` through the Chat Completions mapper.
    fn forward(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        let mut evs = Vec::new();
        self.inner.on_event(ev, &mut evs);
        self.emit(evs, out);
    }

    /// `evs` with the cost in front of the first `Usage`, `Done` or error among them.
    fn emit(&mut self, mut evs: Vec<LlmResult<ChatEvent>>, out: &mut Vec<LlmResult<ChatEvent>>) {
        if let Some(i) = evs.iter().position(|e| matches!(e, Ok(ChatEvent::Usage(_) | ChatEvent::Done { .. }) | Err(_)))
            && let Some(m) = self.cost.take()
        {
            evs.insert(i, Ok(ChatEvent::Meter(m)));
        }
        out.extend(evs);
    }
}

impl EventMapper for OpenRouterMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.done {
            return;
        }
        let data = ev.data.trim();
        if data == "[DONE]" {
            self.forward(ev, out);
            return;
        }
        // Comment lines (`: OPENROUTER PROCESSING`) never get here, the parser drops them; anything that is not a
        // JSON object is not ours to interpret.
        if !data.starts_with('{') {
            return;
        }
        let Ok(mut v) = serde_json::from_str::<Value>(data) else { return };
        if let Some(cost) = v.get("usage").and_then(limits::openrouter_cost) {
            self.cost = Some(cost);
        }
        if let Some(err) = v.get("error").filter(|e| e.is_object()) {
            // A request that was charged before it failed is still booked.
            self.emit(vec![Err(stream_error(err))], out);
            self.done = true;
            return;
        }
        // The same thinking arrives as `reasoning` and as `reasoning_details`; take the details only when the plain
        // string is missing so it is not shown twice.
        let mut changed = false;
        if let Some(choices) = v.get_mut("choices").and_then(Value::as_array_mut) {
            for ch in choices {
                let Some(delta) = ch.get_mut("delta").and_then(Value::as_object_mut) else { continue };
                let has_plain = ["reasoning", "reasoning_content"].iter().any(|k| delta.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
                if has_plain {
                    continue;
                }
                let text = delta.get("reasoning_details").and_then(Value::as_array).map(|d| reasoning_from_details(d)).unwrap_or_default();
                if !text.is_empty() {
                    delta.insert("reasoning".into(), Value::String(text));
                    changed = true;
                }
            }
        }
        if changed {
            self.forward(&SseEvent { event: ev.event.clone(), data: v.to_string() }, out);
        } else {
            self.forward(ev, out);
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if !self.done {
            let mut evs = Vec::new();
            self.inner.on_eof(&mut evs);
            self.emit(evs, out);
        }
    }
}

/// The error body, at most [`MAX_ERROR_BYTES`] of it.
async fn read_capped(mut resp: reqwest::Response) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < MAX_ERROR_BYTES {
        match resp.chunk().await {
            Ok(Some(c)) => buf.extend_from_slice(&c[..c.len().min(MAX_ERROR_BYTES - buf.len())]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[async_trait::async_trait]
impl ChatBackend for OpenRouterChat {
    fn provider(&self) -> ProviderId { ProviderId::OpenRouter }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(crate::catalog::openrouter_models()) }

    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        if !base_is_safe(&self.base_url) {
            return Err(LlmError::Other("OpenRouter base URL must use https (http is only allowed for localhost)".into()));
        }
        let body = build_body(&req);
        let cred = self.auth.credential_slot(&ProviderId::OpenRouter, req.extras.key.as_deref()).await.map_err(errors::from_auth)?;
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&cred.token)
            .header("Accept", "text/event-stream")
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Transport(e.without_url().to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let now = mlc_protocol::now_ms();
            let rate = limits::openrouter_rate_limit(resp.headers(), now);
            // A gateway or proxy can echo the key it rejected; the error ends up in the room and its history.
            let text = crate::hosted::scrub(&read_capped(resp).await, &cred.token);
            let mut err = http_error(status.as_u16(), retry.as_deref(), &text);
            // A 429 waits for `X-RateLimit-Reset` when that is later than what `Retry-After` said (a daily limit).
            if let LlmError::RateLimited { retry_after_ms, .. } = &mut err {
                *retry_after_ms = rate.retry_after_ms(*retry_after_ms, now);
            }
            return Err(err);
        }
        Ok(event_stream(resp.bytes_stream(), OpenRouterMapper::new(), self.idle_timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::sse::map_all;
    use futures::StreamExt;
    use mlc_auth::{MemoryTokenStore, ProviderAuthConfig};
    use mlc_llm::{ChatExtras, StopReason, Turn, Usage};
    use mlc_protocol::{FastCaps, ReasoningCaps, RoutePin};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn efforts(levels: &[&str], mandatory: bool) -> ModelCaps {
        let e: Vec<String> = levels.iter().map(|s| s.to_string()).collect();
        ModelCaps { reasoning: ReasoningCaps::from_levels(true, mandatory, None, &e, Some("high"), false), ..Default::default() }
    }

    fn request(model: &str, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: "be brief".into(),
            turns: vec![Turn::user("hi")],
            tools: vec![],
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens: None,
            session_key: None,
            extras: ChatExtras::default(),
        }
    }

    #[test]
    fn a_missing_level_is_clamped_to_one_the_model_has() {
        // Three levels, like a GLM model: xhigh is not offered, high and max are equally near, the cheaper wins.
        let caps = efforts(&["max", "high", "low"], true);
        let body = build_body_with(&request("z-ai/glm-5", Some("xhigh")), Some(&caps));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        let body = build_body_with(&request("z-ai/glm-5", Some("max")), Some(&caps));
        assert_eq!(body["reasoning"], json!({"effort": "max"}), "max is sent as is");
        // Mandatory model: "none" cannot switch it off, so the model default applies and an effort is still sent
        // only when one was chosen; here the default has no level of its own.
        let body = build_body_with(&request("z-ai/glm-5", Some("none")), Some(&caps));
        assert!(body.get("reasoning").is_none());
        // No request: the model's default.
        assert!(build_body_with(&request("z-ai/glm-5", None), Some(&caps)).get("reasoning").is_none());
    }

    #[test]
    fn a_toggle_model_can_be_switched_off_and_on() {
        // Hybrid model: thinking on by default, only a switch.
        let on_by_default = ModelCaps { reasoning: ReasoningCaps::from_levels(true, false, Some(true), &[], None, false), ..Default::default() };
        assert_eq!(build_body_with(&request("m/x", Some("none")), Some(&on_by_default))["reasoning"], json!({"enabled": false}));
        assert!(build_body_with(&request("m/x", Some("on")), Some(&on_by_default)).get("reasoning").is_none(), "already on");
        // Off by default: asking for it has to say so.
        let off_by_default = ModelCaps { reasoning: ReasoningCaps::from_levels(true, false, Some(false), &[], None, false), ..Default::default() };
        assert_eq!(build_body_with(&request("m/x", Some("high")), Some(&off_by_default))["reasoning"], json!({"enabled": true}));
        assert!(build_body_with(&request("m/x", Some("none")), Some(&off_by_default)).get("reasoning").is_none(), "already off");
    }

    #[test]
    fn a_model_that_cannot_reason_gets_no_reasoning_field() {
        let caps = ModelCaps::default();
        assert!(build_body_with(&request("meta-llama/x", Some("high")), Some(&caps)).get("reasoning").is_none());
        assert!(build_body_with(&request("unknown/model", Some("high")), None).get("reasoning").is_none());
    }

    #[test]
    fn the_catalog_decides_for_real_models() {
        // A snapshot row with levels must produce a level it accepts; one without reasoning must produce none.
        let c = Catalog::embedded();
        let with = c.models.iter().find(|m| m.caps().reasoning.efforts.len() >= 3 && !m.id.contains(':')).expect("a model with levels");
        let body = build_body(&request(&with.id, Some("high")));
        let level = body["reasoning"]["effort"].as_str().unwrap_or_default().to_string();
        assert!(with.caps().reasoning.efforts.contains(&level), "{level} for {}", with.id);
        let without = c.models.iter().find(|m| !m.caps().reasoning.supported && !m.id.contains(':')).expect("a model without reasoning");
        assert!(build_body(&request(&without.id, Some("high"))).get("reasoning").is_none());
        // A variant id uses the base model's row.
        let variant = build_body(&request(&format!("{}:nitro", with.id), Some("high")));
        assert_eq!(variant["reasoning"]["effort"], body["reasoning"]["effort"]);
    }

    #[test]
    fn fast_mode_sorts_by_throughput_and_combines_with_a_route_pin() {
        let mut req = request("a/b", None);
        assert!(build_body_with(&req, None).get("provider").is_none());
        req.extras.speed = Speed::Fast;
        assert_eq!(build_body_with(&req, None)["provider"], json!({"sort": "throughput"}));
        req.extras.route = Some(RoutePin { only: vec!["fireworks".into()], order: vec!["fireworks".into(), "together".into()], allow_fallbacks: false });
        assert_eq!(
            build_body_with(&req, None)["provider"],
            json!({"sort": "throughput", "only": ["fireworks"], "order": ["fireworks", "together"], "allow_fallbacks": false})
        );
        // A route alone, with an empty list left out.
        req.extras.speed = Speed::Standard;
        req.extras.route = Some(RoutePin { only: vec![], order: vec!["together".into()], allow_fallbacks: true });
        assert_eq!(build_body_with(&req, None)["provider"], json!({"order": ["together"], "allow_fallbacks": true}));
        // An empty pin says nothing.
        req.extras.route = Some(RoutePin::default());
        assert!(build_body_with(&req, None).get("provider").is_none());
        // A model whose faster tier is another mechanism is not sorted.
        req.extras.speed = Speed::Fast;
        let caps = ModelCaps { fast: Some(FastCaps { kind: FastKind::ServiceTier, note: None }), ..Default::default() };
        assert!(build_body_with(&req, Some(&caps)).get("provider").is_none());
    }

    #[test]
    fn usage_is_always_requested_and_the_stream_flag_stays() {
        let body = build_body_with(&request("a/b", None), None);
        assert_eq!(body["usage"], json!({"include": true}));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["messages"][0], json!({"role": "system", "content": "be brief"}), "no marker without extras.cache");
    }

    #[test]
    fn the_cache_marker_is_for_anthropic_and_google_only() {
        for (model, marked) in [("anthropic/claude-sonnet-4.5", true), ("google/gemini-3-pro", true), ("openai/gpt-5", false), ("z-ai/glm-5", false), ("anthropicx/m", false)] {
            let mut req = request(model, None);
            req.extras.cache = true;
            let body = build_body_with(&req, None);
            let sys = &body["messages"][0];
            assert_eq!(sys["role"], "system");
            if marked {
                assert_eq!(sys["content"], json!([{"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}}]), "{model}");
            } else {
                assert_eq!(sys["content"], json!("be brief"), "{model}");
            }
            assert_eq!(body["messages"][1]["content"], "hi", "the user turn is untouched");
        }
        let mut no_system = request("anthropic/claude-sonnet-4.5", None);
        no_system.system.clear();
        no_system.extras.cache = true;
        assert_eq!(build_body_with(&no_system, None)["messages"][0]["role"], "user", "nothing to mark and nothing broken");
    }

    // ───────────── media input (docs/specs/capabilities.md §5) ─────────────

    fn png_in() -> mlc_llm::MediaInput { mlc_llm::MediaInput::new("image/png", "shot.png", vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0, 0, 0, 1]) }

    fn pdf_in(len: usize) -> mlc_llm::MediaInput {
        let mut b = b"%PDF-1.7\n".to_vec();
        b.resize(len.max(b.len()), b' ');
        mlc_llm::MediaInput::new("application/pdf", "spec.pdf", b)
    }

    fn with_media(media: Vec<mlc_llm::MediaInput>) -> ChatRequest { ChatRequest { turns: vec![Turn::user_with_media("look", media)], ..request("anthropic/claude-sonnet-4.5", None) } }

    const NATIVE_PDF: &str = r#"[{"id":"file-parser","pdf":{"engine":"native"}}]"#;

    #[test]
    fn a_pdf_names_the_native_file_parser_and_nothing_else_does() {
        let plugins = |r: &ChatRequest| build_body_with(r, None).get("plugins").cloned();
        let native: Value = serde_json::from_str(NATIVE_PDF).unwrap();
        assert_eq!(plugins(&with_media(vec![pdf_in(64)])), Some(native.clone()));
        assert_eq!(plugins(&with_media(vec![png_in(), pdf_in(64)])), Some(native), "with an image beside it too");
        assert_eq!(plugins(&with_media(vec![png_in()])), None, "an image alone needs no parser");
        assert_eq!(plugins(&request("a/b", None)), None, "text only");
        // A PDF that became a note (over the request limit) is not a file part: no plugin either.
        let over = with_media(vec![pdf_in(mlc_protocol::media::MAX_INPUT_MEDIA_BYTES_PER_REQUEST + 1)]);
        let body = build_body_with(&over, None);
        assert!(body.get("plugins").is_none());
        assert!(body["messages"][1]["content"].as_str().is_some_and(|t| t.contains("spec.pdf not sent")), "{}", body["messages"][1]);
        // The rest of the body is what it was: the file part, the cache marker on the system message only.
        let mut r = with_media(vec![pdf_in(64)]);
        r.extras.cache = true;
        let body = build_body_with(&r, None);
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["messages"][1]["content"][1]["type"], "file");
        assert_eq!(body["messages"][1]["content"][1]["file"]["filename"], "spec.pdf");
    }

    #[test]
    fn a_text_only_body_is_the_compat_body_plus_what_it_always_had() {
        let mut r = request("z-ai/glm-5", Some("high"));
        r.extras.speed = Speed::Fast;
        let body = build_body_with(&r, Some(&efforts(&["high", "low"], false)));
        let mut want = build_request_body(&r, false);
        want["reasoning"] = json!({"effort": "high"});
        want["provider"] = json!({"sort": "throughput"});
        want["usage"] = json!({"include": true});
        assert_eq!(serde_json::to_string(&body).unwrap(), serde_json::to_string(&want).unwrap());
    }

    #[test]
    fn plaintext_http_is_only_for_this_machine() {
        assert!(base_is_safe("https://openrouter.ai/api/v1"));
        assert!(base_is_safe("http://127.0.0.1:8080/v1"));
        assert!(base_is_safe("http://localhost/v1"));
        assert!(base_is_safe("http://[::1]:9/v1"));
        assert!(!base_is_safe("http://openrouter.ai/api/v1"));
        assert!(!base_is_safe("http://127.0.0.1@evil.example/v1"));
        assert!(!base_is_safe("http://evil.example@127.0.0.1/v1"), "userinfo is never expected on a local base");
        assert!(!base_is_safe("ftp://localhost"));
        assert!(!base_is_safe("openrouter.ai"));
    }

    fn run(sse: &str) -> Vec<LlmResult<ChatEvent>> { map_all(OpenRouterMapper::new(), sse.as_bytes()) }

    // ───────────── media output (docs/specs/skills.md section 11.3) ─────────────

    fn media_caps(out: &[&str]) -> ModelCaps {
        ModelCaps { output_modalities: out.iter().map(|s| s.to_string()).collect(), reasoning: ReasoningCaps::from_levels(true, false, None, &["high".to_string(), "low".to_string()], Some("high"), false), ..Default::default() }
    }

    #[test]
    fn modalities_are_asked_only_of_models_that_list_them() {
        let r = request("google/gemini-x-image", Some("high"));
        // Text only, nothing known, and image-only (not served on chat): the field is not sent.
        for caps in [Some(media_caps(&["text"])), Some(media_caps(&[])), None, Some(media_caps(&["image"]))] {
            let body = build_body_with(&r, caps.as_ref());
            assert!(body.get("modalities").is_none() && body.get("audio").is_none(), "{caps:?}");
        }
        let body = build_body_with(&r, Some(&media_caps(&["image", "text"])));
        assert_eq!(body["modalities"], json!(["text", "image"]));
        assert!(body.get("audio").is_none());
        assert!(body.get("reasoning").is_none(), "no reasoning field for a model that produces media");
        assert_eq!(body["stream"], true);
        let body = build_body_with(&r, Some(&media_caps(&["text", "audio"])));
        assert_eq!(body["modalities"], json!(["text", "audio"]));
        assert_eq!(body["audio"], json!({"voice": "alloy", "format": "pcm16"}));
        let body = build_body_with(&r, Some(&media_caps(&["TEXT", "Image", "audio"])));
        assert_eq!(body["modalities"], json!(["text", "image", "audio"]));
        // A text-only reasoning model still gets its reasoning field.
        let body = build_body_with(&r, Some(&media_caps(&["text"])));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn the_catalog_rows_drive_modalities_for_real_models() {
        let c = crate::catalog::Catalog::embedded();
        let img = c.models.iter().find(|m| m.output.iter().any(|o| o == "image") && m.output.iter().any(|o| o == "text")).expect("a text+image model in the snapshot");
        let body = build_body_with(&request(&img.id, None), Some(&img.caps()));
        assert_eq!(body["modalities"], json!(["text", "image"]), "{}", img.id);
        let plain = c.models.iter().find(|m| m.output == ["text"]).expect("a text model");
        assert!(build_body_with(&request(&plain.id, None), Some(&plain.caps())).get("modalities").is_none());
    }

    fn b64(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(b)
    }

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 1, 2, 3];

    fn sse_json(v: Value) -> String { format!("data: {v}\n\n") }

    fn kinds(evs: &[LlmResult<ChatEvent>]) -> Vec<String> {
        evs.iter()
            .map(|e| match e {
                Ok(ChatEvent::Media { mime, .. }) => format!("media:{mime}"),
                Ok(ChatEvent::TextDelta { text }) => format!("text:{}", text.trim()),
                Ok(ChatEvent::Usage(_)) => "usage".into(),
                Ok(ChatEvent::Done { .. }) => "done".into(),
                Ok(other) => format!("{other:?}"),
                Err(e) => format!("err:{e}"),
            })
            .collect()
    }

    #[test]
    fn an_image_in_delta_images_arrives_before_usage_and_done() {
        let url = format!("data:image/png;base64,{}", b64(PNG));
        let sse = [
            sse_json(json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Here you go."}}]})),
            sse_json(json!({"choices":[{"index":0,"delta":{"images":[{"type":"image_url","image_url":{"url": url}}]},"finish_reason":"stop"}]})),
            sse_json(json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":1290}})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let evs = run(&sse);
        assert_eq!(kinds(&evs), ["text:Here you go.", "media:image/png", "usage", "done"]);
        let Some(Ok(ChatEvent::Media { name, data, .. })) = evs.get(1) else { panic!() };
        assert_eq!((name.as_deref(), data.as_slice()), (Some("image-1.png"), PNG));
        assert_eq!(evs.last().unwrap().as_ref().unwrap(), &ChatEvent::Done { stop: StopReason::EndTurn });
    }

    #[test]
    fn an_image_in_the_final_message_object_and_only_there() {
        let url = format!("data:image/png;base64,{}", b64(PNG));
        let sse = [
            sse_json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"done","images":[{"image_url":{"url": url}}]},"finish_reason":"stop"}]})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        assert_eq!(kinds(&run(&sse)), ["text:done", "media:image/png", "done"], "a message-only gateway still gets its text and image");
    }

    #[test]
    fn delta_and_final_message_copies_of_one_image_are_one_attachment() {
        let url = format!("data:image/png;base64,{}", b64(PNG));
        let sse = [
            sse_json(json!({"choices":[{"index":0,"delta":{"content":"hi","images":[{"image_url": url}]}}]})),
            sse_json(json!({"choices":[{"index":0,"message":{"content":"hi","images":[{"image_url":{"url": url}}]},"finish_reason":"stop"}]})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        assert_eq!(kinds(&run(&sse)), ["text:hi", "media:image/png", "done"], "string image_url, then the message: text once, image once");
    }

    #[test]
    fn bad_base64_and_oversize_images_are_notes_and_the_turn_still_ends() {
        let huge = format!("data:image/png;base64,{}", "A".repeat(30 * 1024 * 1024));
        let sse = [
            sse_json(json!({"choices":[{"index":0,"delta":{"images":[{"image_url":{"url":"data:image/png;base64,%%%%"}}]}}]})),
            sse_json(json!({"choices":[{"index":0,"delta":{"images":[{"image_url":{"url": huge}}]},"finish_reason":"stop"}]})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let k = kinds(&run(&sse));
        assert_eq!(k.len(), 3, "{k:?}");
        assert!(k[0].contains("not valid base64") && k[1].contains("larger than 20 MiB") && k[2] == "done", "{k:?}");
    }

    #[test]
    fn nine_images_keep_eight() {
        let items: Vec<Value> = (0..9u8)
            .map(|i| {
                let mut p = PNG.to_vec();
                p.push(i);
                json!({"image_url":{"url": format!("data:image/png;base64,{}", b64(&p))}})
            })
            .collect();
        let sse = [sse_json(json!({"choices":[{"index":0,"delta":{"images": items},"finish_reason":"stop"}]})), "data: [DONE]\n\n".to_string()].concat();
        let k = kinds(&run(&sse));
        assert_eq!(k.iter().filter(|s| *s == "media:image/png").count(), 8);
        assert!(k.iter().any(|s| s.contains("1 more media item dropped")), "{k:?}");
        assert_eq!(k.last().unwrap(), "done");
    }

    #[test]
    fn a_truncated_stream_is_an_error_and_never_half_an_image() {
        let url = format!("data:image/png;base64,{}", b64(PNG));
        let full = sse_json(json!({"choices":[{"index":0,"delta":{"images":[{"image_url":{"url": url}}]}}]}));
        // Cut in the middle of the JSON of the only event: no media, an error.
        let cut = &full[..full.len() / 2];
        let k = kinds(&run(cut));
        assert_eq!(k.len(), 1, "{k:?}");
        assert!(k[0].starts_with("err:"), "{k:?}");
        // A complete image event and then the stream stops before the finish: the image stands, the stream is an error.
        let k = kinds(&run(&full));
        assert_eq!(k[0], "media:image/png");
        assert!(k[1].starts_with("err:"), "{k:?}");
    }

    #[test]
    fn a_line_longer_than_the_limit_ends_the_stream_with_an_error() {
        let mut huge = String::from("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"");
        huge.push_str(&"x".repeat(crate::sse::MAX_SSE_BYTES + 10));
        let k = kinds(&run(&huge));
        assert_eq!(k.len(), 1);
        assert!(k[0].starts_with("err:") && k[0].contains("larger than 32 MiB"), "{k:?}");
    }

    #[test]
    fn a_multi_megabyte_image_line_passes_the_parser() {
        let mut png = PNG.to_vec();
        png.resize(12 * 1024 * 1024, 7);
        let url = format!("data:image/png;base64,{}", b64(&png));
        let sse = [sse_json(json!({"choices":[{"index":0,"delta":{"images":[{"image_url":{"url": url}}]},"finish_reason":"stop"}]})), "data: [DONE]\n\n".to_string()].concat();
        let evs = run(&sse);
        assert_eq!(kinds(&evs), ["media:image/png", "done"]);
        let Some(Ok(ChatEvent::Media { data, .. })) = evs.first() else { panic!() };
        assert_eq!(data.len(), png.len());
    }

    #[test]
    fn audio_chunks_and_transcript_become_text_and_one_wav_before_usage() {
        let pcm: Vec<u8> = (0..600u32).flat_map(|i| (i as i16).to_le_bytes()).collect();
        let enc = b64(&pcm);
        let (a, b) = enc.split_at(40);
        let sse = [
            sse_json(json!({"choices":[{"index":0,"delta":{"audio":{"id":"a1","data": a,"transcript":"Good "}}}]})),
            sse_json(json!({"choices":[{"index":0,"delta":{"audio":{"data": b,"transcript":"day."}}}]})),
            sse_json(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})),
            sse_json(json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":50}})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let evs = run(&sse);
        assert_eq!(kinds(&evs), ["text:Good", "text:day.", "media:audio/wav", "usage", "done"]);
        let Some(Ok(ChatEvent::Media { data, name, .. })) = evs.get(2) else { panic!() };
        assert_eq!(name.as_deref(), Some("audio.wav"));
        assert_eq!(&data[44..], &pcm[..]);
    }

    #[test]
    fn corrupt_audio_never_becomes_a_clip() {
        let sse = [
            sse_json(json!({"choices":[{"index":0,"delta":{"audio":{"data":"@@@@@@@@","transcript":"hm"}},"finish_reason":"stop"}]})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let k = kinds(&run(&sse));
        assert_eq!(k[0], "text:hm");
        assert!(k[1].contains("audio skipped") && k[2] == "done", "{k:?}");
    }

    #[test]
    fn media_shapes_on_hostile_input_never_panic() {
        for images in [json!(null), json!(7), json!([null, [], {}, {"image_url":null}, {"image_url":{"url":5}}, ""]), json!("data:"), json!("data:image/png;base64"), json!({"b64_json": 5})] {
            for audio in [json!(null), json!("x"), json!({"data": 5}), json!({"data": ""}), json!({"data": "=", "transcript": 3}), json!({"data":"AAAA=AAA"})] {
                let sse = [
                    sse_json(json!({"choices":[{"index":0,"delta":{"images": images, "audio": audio},"message":{"images": images, "audio": audio},"finish_reason":"stop"}]})),
                    "data: [DONE]\n\n".to_string(),
                ]
                .concat();
                let evs = run(&sse);
                assert!(matches!(evs.last(), Some(Ok(ChatEvent::Done { .. }))), "{images} {audio}: {evs:?}");
            }
        }
    }

    #[test]
    fn stream_maps_text_reasoning_tools_usage_and_ignores_comments() {
        let sse = ": OPENROUTER PROCESSING\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"reasoning\":\"think \",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think \"}]}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\"sum \"},{\"type\":\"reasoning.encrypted\",\"data\":\"zzz\"},{\"type\":\"reasoning.text\",\"text\":\"more\"}]}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"p\"}}]}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":6}}}\n\n\
data: [DONE]\n\n";
        let evs: Vec<ChatEvent> = run(sse).into_iter().map(|e| e.expect("no error")).collect();
        assert_eq!(
            evs,
            vec![
                ChatEvent::ReasoningDelta { text: "think ".into() },
                ChatEvent::ReasoningDelta { text: "sum more".into() },
                ChatEvent::TextDelta { text: "Hel".into() },
                ChatEvent::TextDelta { text: "lo".into() },
                ChatEvent::ToolCall { call_id: "c1".into(), name: "read".into(), arguments: "{\"p\":1}".into() },
                ChatEvent::Usage(Usage { input_tokens: 10, output_tokens: 4, cached_tokens: 6 }),
                ChatEvent::Done { stop: StopReason::ToolUse },
            ]
        );
    }

    #[test]
    fn mid_stream_errors_become_llm_errors() {
        let out = run("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"error\":{\"code\":\"server_error\",\"message\":\"Provider disconnected\"},\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n");
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[1], Err(LlmError::Other(m)) if m.contains("Provider disconnected")), "{:?}", out[1]);
        assert!(matches!(run("data: {\"error\":{\"code\":429,\"message\":\"Rate limit exceeded. Please try again in 3s.\"}}\n\n")[0], Err(LlmError::RateLimited { retry_after_ms: Some(3000), .. })));
        assert!(matches!(run("data: {\"error\":{\"code\":402,\"message\":\"x\"}}\n\n")[0], Err(LlmError::Http { status: 402, .. })));
        assert!(matches!(run("data: {\"error\":{\"code\":401,\"message\":\"x\"}}\n\n")[0], Err(LlmError::Unauthorized(_))));
        assert!(matches!(run("data: {\"error\":{\"code\":400,\"message\":\"This endpoint's maximum context length is 8192 tokens\"}}\n\n")[0], Err(LlmError::ContextOverflow(_))));
        assert!(matches!(&run("data: {\"error\":{\"code\":502,\"message\":\"upstream\"}}\n\n")[0], Err(LlmError::Other(m)) if m == "upstream"));
        // A stream that stops without a finish reason is an error, not a silent success.
        assert!(matches!(run("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n").last(), Some(Err(LlmError::Protocol(_)))));
    }

    #[test]
    fn hostile_stream_data_never_panics() {
        for bad in [
            "data: {\n\n",
            "data: []\n\n",
            "data: {\"choices\":5}\n\n",
            "data: {\"choices\":[null,{\"delta\":7}]}\n\n",
            "data: {\"error\":\"x\"}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_details\":[1,null,{\"type\":5}]}}]}\n\n",
            "data: {\"error\":{\"code\":99999999999999,\"message\":5}}\n\n",
            "data: {\"error\":{\"code\":-4}}\n\n",
        ] {
            let _ = run(bad);
        }
    }

    // ---- local fake server ----

    #[derive(Clone, Debug)]
    struct Seen {
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    /// (status, extra header lines, content type, body)
    type Handler = Arc<dyn Fn(&Seen) -> (u16, &'static str, &'static str, String) + Send + Sync>;

    async fn read_request(sock: &mut TcpStream) -> Option<Seen> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let end = loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_string();
        let mut lines = head.lines();
        let path = lines.next()?.split_whitespace().nth(1)?.to_string();
        let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        while buf.len() < end + len {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(Seen { path, headers, body: String::from_utf8_lossy(&buf[end..]).to_string() })
    }

    async fn serve(handler: Handler) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/api/v1", l.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { return };
                let (seen, handler) = (s2.clone(), handler.clone());
                tokio::spawn(async move {
                    let Some(req) = read_request(&mut sock).await else { return };
                    seen.lock().expect("lock").push(req.clone());
                    let (status, extra, ctype, body) = handler(&req);
                    let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, seen)
    }

    fn manager(key: Option<&str>) -> AuthManager {
        let auth = AuthManager::with_options(vec![ProviderAuthConfig::api_key_only(ProviderId::OpenRouter, None)], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
        // Only the key given here: an OpenRouter key in the environment of the machine running the tests is not one.
        auth.set_process_env_keys(false);
        if let Some(k) = key {
            auth.set_api_key(&ProviderId::OpenRouter, k).expect("store key");
        }
        auth
    }

    fn backend(url: &str, key: Option<&str>) -> OpenRouterChat { OpenRouterChat::with_base(manager(key), Some(format!("{url}/"))) }

    const OK_STREAM: &str = ": OPENROUTER PROCESSING\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"hm\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"ls\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n\
data: [DONE]\n\n";

    #[tokio::test]
    async fn streams_over_http_with_golden_headers_and_body() {
        let (url, seen) = serve(Arc::new(|r: &Seen| match r.path.as_str() {
            "/api/v1/chat/completions" => (200, "", "text/event-stream", OK_STREAM.to_string()),
            _ => (404, "", "text/plain", String::new()),
        }))
        .await;
        let chat = backend(&url, Some("sk-or-test-key"));
        assert_eq!(chat.base_url(), url, "a trailing slash is dropped");
        let mut req = request("z-ai/glm-5", Some("low"));
        req.extras.speed = Speed::Fast;
        let evs: Vec<ChatEvent> = chat.stream(req).await.expect("stream").map(|e| e.expect("event")).collect().await;
        assert_eq!(
            evs,
            vec![
                ChatEvent::ReasoningDelta { text: "hm".into() },
                ChatEvent::TextDelta { text: "Hi".into() },
                ChatEvent::ToolCall { call_id: "t1".into(), name: "ls".into(), arguments: "{}".into() },
                ChatEvent::Usage(Usage { input_tokens: 5, output_tokens: 2, cached_tokens: 0 }),
                ChatEvent::Done { stop: StopReason::ToolUse },
            ]
        );
        let seen = seen.lock().expect("lock");
        let r = &seen[0];
        assert_eq!(r.headers["authorization"], "Bearer sk-or-test-key");
        assert_eq!(r.headers["accept"], "text/event-stream");
        assert!(r.headers["user-agent"].starts_with("malachite/"));
        assert!(!r.headers.contains_key("http-referer") && !r.headers.contains_key("x-title"));
        let body: Value = serde_json::from_str(&r.body).expect("json body");
        assert_eq!(body["model"], "z-ai/glm-5");
        assert_eq!(body["provider"], json!({"sort": "throughput"}));
        assert_eq!(body["usage"], json!({"include": true}));
        assert_eq!(body["stream"], json!(true));
    }

    #[tokio::test]
    async fn a_pdf_and_an_image_go_over_the_wire_as_parts_with_the_native_parser() {
        let (url, seen) = serve(Arc::new(|_: &Seen| (200, "", "text/event-stream", OK_STREAM.to_string()))).await;
        let chat = backend(&url, Some("sk-or-test-key"));
        let r = with_media(vec![png_in(), pdf_in(2048)]);
        let evs: Vec<ChatEvent> = chat.stream(r).await.expect("stream").map(|e| e.expect("event")).collect().await;
        assert!(matches!(evs.last(), Some(ChatEvent::Done { .. })));
        let seen = seen.lock().expect("lock");
        let body: Value = serde_json::from_str(&seen[0].body).expect("json body");
        assert_eq!(body["plugins"], serde_json::from_str::<Value>(NATIVE_PDF).unwrap());
        let parts = body["messages"][1]["content"].as_array().expect("parts");
        let kinds: Vec<&str> = parts.iter().map(|p| p["type"].as_str().unwrap_or("")).collect();
        assert_eq!(kinds, ["text", "image_url", "file"]);
        assert!(parts[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert!(parts[2]["file"]["file_data"].as_str().unwrap().starts_with("data:application/pdf;base64,JVBERi0xLjcK"));
    }

    #[tokio::test]
    async fn http_errors_map_to_the_documented_errors() {
        let (url, _) = serve(Arc::new(|r: &Seen| {
            let model = serde_json::from_str::<Value>(&r.body).ok().and_then(|b| b["model"].as_str().map(str::to_string)).unwrap_or_default();
            match model.as_str() {
                "e/401" => (401, "", "application/json", r#"{"error":{"code":401,"message":"No auth credentials found"}}"#.to_string()),
                "e/402" => (402, "", "application/json", r#"{"error":{"code":402,"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits"}}"#.to_string()),
                "e/403" => (403, "", "application/json", r#"{"error":{"code":403,"message":"The request is prohibited due to a violation of provider Terms Of Service","metadata":{"provider_name":"Google AI Studio","raw":"PROHIBITED_CONTENT"}}}"#.to_string()),
                "e/429" => (429, "Retry-After: 7\r\n", "application/json", r#"{"error":{"code":429,"message":"Rate limit exceeded"}}"#.to_string()),
                "e/closed" => (403, "", "application/json", r#"{"error":{"code":403,"message":"Your account has been restricted from using closed-weight models (Anthropic, Google, and OpenAI) to comply with provider access policies. If you believe this is a mistake, please contact support with your proof of identity and provide details on your intended use."}}"#.to_string()),
                "e/zdr" => (404, "", "application/json", r#"{"error":{"message":"0 endpoints out of 1 requested are available matching your guardrail restrictions and data policy. We removed them for the following reasons (an endpoint may have matched multiple reasons):\nZDR violation (account settings): 1 endpoint excluded; configurable at https://openrouter.ai/settings/privacy","code":404}}"#.to_string()),
                "e/400" => (400, "", "application/json", r#"{"error":{"code":400,"message":"This endpoint's maximum context length is 8192 tokens. However, you requested about 9000 tokens"}}"#.to_string()),
                _ => (502, "", "text/plain", "bad gateway".to_string()),
            }
        }))
        .await;
        let chat = backend(&url, Some("k"));
        let err = |m: &'static str| {
            let chat = chat.clone();
            async move { chat.stream(request(m, None)).await.err().expect("an error") }
        };
        assert!(matches!(err("e/401").await, LlmError::Unauthorized(m) if m == "OpenRouter rejected the API key"));
        assert!(matches!(err("e/402").await, LlmError::Http { status: 402, body } if body == "OpenRouter: out of credits (openrouter.ai/settings/credits)"));
        assert!(matches!(err("e/403").await, LlmError::Http { status: 403, body } if body.contains("Refused by the provider") && body.contains("Google AI Studio") && body.contains("The key works")));
        assert!(matches!(err("e/429").await, LlmError::RateLimited { retry_after_ms: Some(7000), .. }));
        assert!(matches!(err("e/400").await, LlmError::ContextOverflow(_)));
        assert!(matches!(err("e/closed").await, LlmError::Http { status: 403, body } if body.contains("open-weight models") && !body.contains("reword")));
        assert!(matches!(err("e/zdr").await, LlmError::Http { status: 404, body } if body.contains("Zero Data Retention") && body.contains("openrouter.ai/settings/privacy")));
        assert!(matches!(err("e/other").await, LlmError::Http { status: 502, .. }));
    }

    #[tokio::test]
    async fn an_error_body_that_echoes_the_key_never_carries_it_on() {
        const KEY: &str = "sk-or-v1-echoed-secret-0123456789";
        let (url, _) = serve(Arc::new(|r: &Seen| {
            let echoed = r.headers.get("authorization").cloned().unwrap_or_default();
            (400, "", "application/json", json!({"error": {"code": 400, "message": format!("Invalid key: {echoed}")}}).to_string())
        }))
        .await;
        let err = backend(&url, Some(KEY)).stream(request("a/b", None)).await.err().expect("an error");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(KEY), "{text}");
        assert!(text.contains("Invalid key: Bearer ***"), "{text}");
    }

    #[tokio::test]
    async fn no_key_is_unauthorized_and_a_remote_http_base_never_gets_the_key() {
        let (url, seen) = serve(Arc::new(|_: &Seen| (200, "", "text/event-stream", OK_STREAM.to_string()))).await;
        let no_key = backend(&url, None);
        assert!(matches!(no_key.stream(request("a/b", None)).await.err(), Some(LlmError::Unauthorized(_))));
        assert!(seen.lock().expect("lock").is_empty(), "no request without a key");

        let remote = OpenRouterChat::with_base(manager(Some("secret")), Some("http://openrouter.example/api/v1".into()));
        assert!(matches!(remote.stream(request("a/b", None)).await.err(), Some(LlmError::Other(m)) if m.contains("https")));
    }

    #[tokio::test]
    async fn models_come_from_the_catalog() {
        let chat = backend("http://127.0.0.1:1", None);
        let models = chat.models().await.expect("models");
        assert!(models.len() > 300 && models.iter().all(|m| m.provider == ProviderId::OpenRouter));
        assert_eq!(chat.provider(), ProviderId::OpenRouter);
    }
}

#[cfg(test)]
mod upstream_tests {
    use super::*;

    #[test]
    fn a_refusal_names_the_provider_behind_openrouter() {
        let err = json!({"code": 429, "message": "Provider returned error", "metadata": {"provider_name": "Z.AI", "raw": "glm-5.3:free is temporarily rate-limited upstream"}});
        match stream_error(&err) {
            LlmError::RateLimited { message, .. } => assert!(message.contains("Z.AI: glm-5.3:free is temporarily rate-limited"), "{message}"),
            other => panic!("{other:?}"),
        }
        assert!(upstream_detail(&json!({"metadata": {"raw": "Invalid key sk-or-abc"}})).is_none());
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;
    use crate::sse::map_all;
    use mlc_llm::{StopReason, Usage};
    use mlc_protocol::usage::CostSource;

    fn run(sse: &str) -> Vec<LlmResult<ChatEvent>> { map_all(OpenRouterMapper::new(), sse.as_bytes()) }

    fn metered(input: u64, output: u64, cached: u64, micro: u64) -> ChatEvent {
        ChatEvent::Meter(UsageMeter::Metered {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            spent_micro_usd: Some(micro),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: None,
            credit_limit_micro_usd: None,
        })
    }

    #[test]
    fn the_cost_of_the_last_chunk_goes_out_once_before_usage_and_done() {
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":100},\"cost\":0.0004215,\"is_byok\":false}}\n\n\
data: [DONE]\n\n";
        let evs: Vec<ChatEvent> = run(sse).into_iter().map(|e| e.expect("no error")).collect();
        assert_eq!(
            evs,
            vec![
                ChatEvent::TextDelta { text: "Hi".into() },
                metered(120, 8, 100, 422),
                ChatEvent::Usage(Usage { input_tokens: 120, output_tokens: 8, cached_tokens: 100 }),
                ChatEvent::Done { stop: StopReason::EndTurn },
            ]
        );
    }

    #[test]
    fn usage_repeated_on_every_chunk_is_booked_once_with_the_last_figure() {
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"cost\":0.001}}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"cost\":0.002}}\n\n\
data: [DONE]\n\n";
        let evs: Vec<ChatEvent> = run(sse).into_iter().map(|e| e.expect("no error")).collect();
        let meters: Vec<&ChatEvent> = evs.iter().filter(|e| matches!(e, ChatEvent::Meter(_))).collect();
        assert_eq!(meters, [&metered(5, 2, 0, 2000)]);
        assert!(matches!(evs.last(), Some(ChatEvent::Done { .. })));
    }

    #[test]
    fn a_charged_request_that_then_fails_is_still_booked_before_the_error() {
        let sse = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":0,\"cost\":0.25}}\n\n\
data: {\"error\":{\"code\":502,\"message\":\"upstream\"}}\n\n";
        let evs = run(sse);
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert_eq!(evs[0].as_ref().expect("meter"), &metered(3, 0, 0, 250_000));
        assert!(matches!(&evs[1], Err(LlmError::Other(m)) if m == "upstream"));
        // A stream cut after the cost but before a finish: the cost, then the protocol error.
        let evs = run("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":{\"cost\":0.5}}\n\n");
        assert!(matches!(evs[1], Ok(ChatEvent::Meter(_))) && matches!(evs[2], Err(LlmError::Protocol(_))), "{evs:?}");
        // Finished at EOF without [DONE]: the cost before Usage and Done.
        let evs = run("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"cost\":0.000001}}\n\n");
        let kinds: Vec<&str> = evs
            .iter()
            .map(|e| match e {
                Ok(ChatEvent::TextDelta { .. }) => "text",
                Ok(ChatEvent::Meter(_)) => "meter",
                Ok(ChatEvent::Usage(_)) => "usage",
                Ok(ChatEvent::Done { .. }) => "done",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["text", "meter", "usage", "done"]);
    }

    #[test]
    fn no_cost_no_meter_and_junk_costs_are_skipped() {
        for usage in ["{\"prompt_tokens\":5,\"completion_tokens\":2}", "{\"cost\":null}", "{\"cost\":\"lots\"}", "{\"cost\":-1}", "{\"cost\":{}}"] {
            let sse = format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"x\"}},\"finish_reason\":\"stop\"}}],\"usage\":{usage}}}\n\ndata: [DONE]\n\n");
            let evs = run(&sse);
            assert!(evs.iter().all(|e| !matches!(e, Ok(ChatEvent::Meter(_)))), "{usage}: {evs:?}");
            assert!(matches!(evs.last(), Some(Ok(ChatEvent::Done { .. }))), "{usage}");
        }
    }
}
