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

use crate::compat::{ChatCompletionsMapper, build_request_body};
use crate::errors;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::{FastKind, ModelCaps, ModelInfo, ProviderId, Speed};
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_BASE: &str = "https://openrouter.ai/api/v1";
/// Longest error body we keep.
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_CHARS: usize = 2000;
const OUT_OF_CREDITS: &str = "OpenRouter: out of credits (openrouter.ai/settings/credits)";
const REJECTED_KEY: &str = "OpenRouter rejected the API key";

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

/// The request body for `req` with the capabilities of the model from the catalog.
pub fn build_body(req: &ChatRequest) -> Value { build_body_with(req, lookup_caps(&req.model).as_ref()) }

/// As [`build_body`], with the model's capabilities given (`None`: unknown model).
pub fn build_body_with(req: &ChatRequest, caps: Option<&ModelCaps>) -> Value {
    let mut body = build_request_body(req, false);
    if let Some(caps) = caps
        && let Some(r) = reasoning_field(caps, req.reasoning_effort.as_deref())
    {
        body["reasoning"] = r;
    }
    if let Some(p) = provider_field(req, caps) {
        body["provider"] = p;
    }
    body["usage"] = json!({"include": true});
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
}

impl OpenRouterMapper {
    fn new() -> Self { Self { inner: ChatCompletionsMapper::new(), done: false } }
}

impl EventMapper for OpenRouterMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.done {
            return;
        }
        let data = ev.data.trim();
        if data == "[DONE]" {
            self.inner.on_event(ev, out);
            return;
        }
        // Comment lines (`: OPENROUTER PROCESSING`) never get here, the parser drops them; anything that is not a
        // JSON object is not ours to interpret.
        if !data.starts_with('{') {
            return;
        }
        let Ok(mut v) = serde_json::from_str::<Value>(data) else { return };
        if let Some(err) = v.get("error").filter(|e| e.is_object()) {
            out.push(Err(stream_error(err)));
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
            self.inner.on_event(&SseEvent { event: ev.event.clone(), data: v.to_string() }, out);
        } else {
            self.inner.on_event(ev, out);
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if !self.done {
            self.inner.on_eof(out);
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
            // A gateway or proxy can echo the key it rejected; the error ends up in the room and its history.
            let text = crate::hosted::scrub(&read_capped(resp).await, &cred.token);
            return Err(http_error(status.as_u16(), retry.as_deref(), &text));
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
    async fn http_errors_map_to_the_documented_errors() {
        let (url, _) = serve(Arc::new(|r: &Seen| {
            let model = serde_json::from_str::<Value>(&r.body).ok().and_then(|b| b["model"].as_str().map(str::to_string)).unwrap_or_default();
            match model.as_str() {
                "e/401" => (401, "", "application/json", r#"{"error":{"code":401,"message":"No auth credentials found"}}"#.to_string()),
                "e/402" => (402, "", "application/json", r#"{"error":{"code":402,"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits"}}"#.to_string()),
                "e/429" => (429, "Retry-After: 7\r\n", "application/json", r#"{"error":{"code":429,"message":"Rate limit exceeded"}}"#.to_string()),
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
        assert!(matches!(err("e/429").await, LlmError::RateLimited { retry_after_ms: Some(7000), .. }));
        assert!(matches!(err("e/400").await, LlmError::ContextOverflow(_)));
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
